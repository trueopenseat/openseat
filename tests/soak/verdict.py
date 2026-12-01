#!/usr/bin/env python3
"""Judges a soak run from its samples, for tests/soak/soak.sh.

    verdict.py --csv samples.csv --load load.json [--warmup SECONDS]
               [--slope-limit KB_PER_HOUR] [--median-limit PERCENT]

Prints the numbers, then each rule with PASS or FAIL, and exits 1 if a
rule failed. It uses the Python standard library only, and can be run
again on the files of an old run.

THE RULES

The Hub's memory is judged over the "measured stretch": the rows of the
load after the last restart of the Hub (one process, one life), without
the first `warmup` seconds. `soak.sh` restarts the Hub only in the first
third of a run, so the stretch is about two thirds of the run. "First" and
"last" below are the first and the last hour of the stretch, or its first
and last quarter where it is shorter than four hours.

  memory slope    the least-squares line through the resident memory over
                  the stretch rises by less than `slope-limit` kB an hour
                  (default 512), or by less than 5 % of the median over
                  the whole stretch, whichever allows more. The 5 % is
                  for short runs and is what was measured, not chosen: a
                  restarted Hub's memory rises for about half an hour
                  before it is level (docs/performance.md, "The long
                  run"), so a run of 30 minutes finds a leak of some
                  10 MB an hour or more and nothing smaller. From about
                  three hours of stretch on, the limit per hour decides.
  memory level    the median of the last is within `median-limit` percent
                  (default 10) above the median of the first.
  descriptors     the median of open file descriptors of the last is at
                  most 8 above that of the first.
  threads         the same for threads, at most 8 above.
  held resources  for each of: units, runtime directories, network
                  namespaces, pasta processes, userdb records, processes
                  of instances: the median of the last is at most 2 above
                  the median of the first. (2: a redeploy in progress
                  holds an old and a new instance.) With the `process`
                  backend only runtime directories and processes of
                  instances exist and are judged.
  back to baseline  after the spaces were deleted and the settle time
                  passed, each held resource is not above what it was
                  before the first deployment, and no unit is failed.
  load            no redeploy, settings change, cold start or restart
                  failed, and of the requests and sessions outside the
                  restarts at most 0.1 % failed.

Events and logs are reported and not judged: the Hub keeps events for
`retention.events` (90 days) and logs for `retention.logs` (14 days) on
purpose, so a day's run only adds to them.
"""

import argparse
import csv
import json
import statistics
import sys
from pathlib import Path

HELD = ["units", "run_dirs", "netns", "pasta", "userdb", "instance_procs"]
HELD_NAMES = {
    "units": "units", "run_dirs": "runtime directories", "netns": "network namespaces",
    "pasta": "pasta processes", "userdb": "userdb records",
    "instance_procs": "processes of instances",
}


def number(row, column):
    value = row.get(column, "")
    return float(value) if value not in ("", None) else None


def series(rows, column):
    return [(float(r["elapsed_s"]), number(r, column)) for r in rows if number(r, column) is not None]


def slope_per_hour(points):
    """Least-squares slope of (seconds, value) points, per hour."""
    n = len(points)
    if n < 3:
        return None
    mean_x = sum(x for x, _ in points) / n
    mean_y = sum(y for _, y in points) / n
    spread = sum((x - mean_x) ** 2 for x, _ in points)
    if spread == 0:
        return None
    return sum((x - mean_x) * (y - mean_y) for x, y in points) / spread * 3600


def windows(rows):
    """The first and the last hour of the rows, or quarter if they span
    less than four hours."""
    if not rows:
        return [], []
    start, end = float(rows[0]["elapsed_s"]), float(rows[-1]["elapsed_s"])
    width = 3600.0 if end - start >= 4 * 3600 else (end - start) / 4
    first = [r for r in rows if float(r["elapsed_s"]) <= start + width]
    last = [r for r in rows if float(r["elapsed_s"]) >= end - width]
    return first, last


def median(rows, column):
    values = [v for _, v in series(rows, column)]
    return statistics.median(values) if values else None


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--csv", required=True)
    parser.add_argument("--load", required=True)
    parser.add_argument("--warmup", type=float, default=600.0)
    parser.add_argument("--slope-limit", type=float, default=512.0)
    parser.add_argument("--median-limit", type=float, default=10.0)
    args = parser.parse_args()

    with open(args.csv, newline="") as source:
        rows = list(csv.DictReader(source))
    # soak.sh writes what it tested beside the samples. With the `process`
    # backend there are no units, network namespaces, pasta processes or
    # userdb records, and those columns are not judged.
    held = list(HELD)
    described = Path(args.csv).with_name("target.json")
    if described.exists() and json.loads(described.read_text())["backend"] == "process":
        held = ["run_dirs", "instance_procs"]
    load = json.loads(Path(args.load).read_text())
    results = []  # (passed, rule, detail)

    def rule(passed, name, detail):
        results.append((passed, name, detail))

    baseline = [r for r in rows if r["phase"] == "baseline"]
    loaded = [r for r in rows if r["phase"] == "load"]
    settled = [r for r in rows if r["phase"] == "settle"]
    if not baseline or len(loaded) < 8 or not settled:
        print(f"verdict: too few samples to judge: {len(baseline)} before the load, "
              f"{len(loaded)} under load, {len(settled)} after it", file=sys.stderr)
        sys.exit(1)

    # The measured stretch: the last life of the Hub under load.
    last_pid = loaded[-1]["hub_pid"]
    stretch = []
    for row in reversed(loaded):
        if row["hub_pid"] != last_pid:
            break
        stretch.append(row)
    stretch.reverse()
    stretch_start = float(stretch[0]["elapsed_s"])
    stretch = [r for r in stretch if float(r["elapsed_s"]) >= stretch_start + args.warmup]
    if len(stretch) < 8:
        print(f"verdict: the measured stretch has {len(stretch)} samples after a warm-up of "
              f"{args.warmup:.0f} s; a run this short cannot be judged", file=sys.stderr)
        sys.exit(1)
    first, last = windows(stretch)
    hours = (float(stretch[-1]["elapsed_s"]) - float(stretch[0]["elapsed_s"])) / 3600

    print(f"Samples: {len(rows)} ({len(baseline)} before the load, {len(loaded)} under load, "
          f"{len(settled)} after it).")
    print(f"Load: ran {load['ran_seconds']} s; the Hub was restarted at {load['restarts_at_s']} s.")
    print(f"Measured stretch: {len(stretch)} samples over {hours * 60:.0f} minutes, Hub process "
          f"{last_pid}, after a warm-up of {args.warmup:.0f} s; first and last window "
          f"{len(first)} and {len(last)} samples.")
    print()
    print(f"{'':24}{'before':>10}{'first':>10}{'last':>10}{'min':>10}{'max':>10}{'after':>10}")
    for column in ["hub_rss_kb", "hub_fds", "hub_threads", "helper_rss_kb"] + held + [
            "units_failed", "events", "log_files", "log_kb", "db_kb"]:
        values = [v for _, v in series(stretch, column)]

        def show(value):
            return f"{value:>10.0f}" if value is not None else f"{'-':>10}"
        print(f"{column:24}{show(number(baseline[-1], column))}{show(median(first, column))}"
              f"{show(median(last, column))}{show(min(values) if values else None)}"
              f"{show(max(values) if values else None)}{show(number(settled[-1], column))}")
    print("(before: the last sample before the first deployment; first, last, min, max: over")
    print(" the measured stretch, first and last as medians; after: the last sample, spaces deleted)")
    print()

    # Memory.
    rss = series(stretch, "hub_rss_kb")
    slope = slope_per_hour(rss)
    rss_median = statistics.median(v for _, v in rss)
    allowed_growth = max(args.slope_limit * hours, 0.05 * rss_median)
    growth = slope * hours
    rule(growth < allowed_growth, "memory slope",
         f"{slope:+.0f} kB/hour, which is {growth:+.0f} kB over the stretch; allowed "
         f"{allowed_growth:.0f} kB (the larger of {args.slope_limit:.0f} kB/hour and 5 % of the "
         f"median {rss_median:.0f} kB)")
    first_rss, last_rss = median(first, "hub_rss_kb"), median(last, "hub_rss_kb")
    change = (last_rss - first_rss) / first_rss * 100
    rule(change <= args.median_limit, "memory level",
         f"median {first_rss:.0f} kB at first, {last_rss:.0f} kB at last: {change:+.1f} %; "
         f"allowed +{args.median_limit:.0f} %")
    for column, name in (("hub_fds", "descriptors"), ("hub_threads", "threads")):
        a, b = median(first, column), median(last, column)
        rule(b <= a + 8, name, f"median {a:.0f} at first, {b:.0f} at last; allowed +8")

    # What the Hub holds on the host.
    grown = []
    for column in held:
        a, b = median(first, column), median(last, column)
        if b > a + 2:
            grown.append(f"{HELD_NAMES[column]} {a:.0f} -> {b:.0f}")
    rule(not grown, "held resources",
         "grew under load: " + ", ".join(grown) if grown else
         "none of " + ", ".join(HELD_NAMES[c] for c in held) + " grew by more than 2")
    left = []
    for column in held:
        before, after = number(baseline[-1], column), number(settled[-1], column)
        if after > before:
            left.append(f"{HELD_NAMES[column]} {before:.0f} -> {after:.0f}")
    if number(settled[-1], "units_failed"):
        left.append(f"{number(settled[-1], 'units_failed'):.0f} failed units")
    rule(not left, "back to baseline",
         "left behind: " + ", ".join(left) if left else
         "after the spaces were deleted nothing is held beyond what was there before")

    # The load itself.
    failed, done = load["failed"], load["done"]
    turns = ("redeploy", "settings", "cold", "restart")
    turn_failures = {k: v for k, v in failed.items() if k in turns}
    stream_failed = sum(v for k, v in failed.items() if k not in turns)
    stream_done = sum(v for k, v in done.items() if k not in turns)
    share = stream_failed / max(1, stream_failed + stream_done) * 100
    rule(not turn_failures and share <= 0.1, "load",
         f"{stream_done} requests and sessions succeeded, {stream_failed} failed ({share:.3f} %; "
         f"allowed 0.1 %); " + ", ".join(f"{done.get(k, 0)} {k}" for k in turns) +
         (f"; FAILED: {turn_failures}" if turn_failures else "; none of these failed") +
         f"; {sum(load['failed_while_the_hub_restarted'].values())} failed while the Hub "
         f"was restarting, which is expected")
    for example in load.get("first_failures", [])[:10]:
        print(f"  a failure: {example}")

    events = series(loaded, "events")
    if len(events) > 1:
        span = (events[-1][0] - events[0][0]) / 3600
        print(f"Not judged: events grew by {events[-1][1] - events[0][1]:.0f} rows in "
              f"{span * 60:.0f} minutes of load ({(events[-1][1] - events[0][1]) / span:.0f} "
              f"an hour); logs: {number(loaded[-1], 'log_files'):.0f} files, "
              f"{number(loaded[-1], 'log_kb'):.0f} kB; database {number(loaded[-1], 'db_kb'):.0f} kB.")
    print()
    for passed, name, detail in results:
        print(f"{'PASS' if passed else 'FAIL'}  {name}: {detail}")
    failures = [name for passed, name, _ in results if not passed]
    print()
    if failures:
        print(f"VERDICT: FAILED ({', '.join(failures)})")
        sys.exit(1)
    print("VERDICT: PASSED")


if __name__ == "__main__":
    main()
