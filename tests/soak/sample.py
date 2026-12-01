#!/usr/bin/env python3
"""Samples what a Hub holds, one CSV row a time, for tests/soak/soak.sh.

    sample.py --target target.json --csv samples.csv --phase-file phase
              [--every 60]

Each row: the Hub's resident memory, open file descriptors and threads,
and what it has on the host: `openseat-*` units, runtime directories,
network namespaces, `pasta` processes, userdb records, processes of
instances, event rows, and the size of the logs and the database.

Run it as root where the Hub is the installed package: it reads
/proc/<pid>/fd of another user's process and the Hub's database. It uses
the Python standard library only.
"""

import argparse
import csv
import json
import os
import sqlite3
import subprocess
import sys
import time
from pathlib import Path

COLUMNS = [
    "time", "elapsed_s", "phase", "hub_pid", "hub_rss_kb", "hub_fds", "hub_threads",
    "helper_rss_kb", "units", "units_failed", "run_dirs", "netns", "pasta",
    "userdb", "instance_procs", "events", "log_files", "log_kb", "db_kb",
]

# The three units of the package itself are not counted: only what the
# Hub starts and must stop again (instances, builds, probes, networks).
PACKAGED_UNITS = {"openseat-hub.service", "openseat-helper.service", "openseat-helper.socket"}


def main_pid(unit):
    done = subprocess.run(["systemctl", "show", "--property=MainPID", "--value", unit],
                          capture_output=True, text=True)
    pid = done.stdout.strip()
    return int(pid) if pid.isdigit() and pid != "0" else None


def hub_pid(target):
    if target["backend"] == "systemd":
        return main_pid(target["hub_unit"])
    try:
        pid = int(Path(target["pid_file"]).read_text().strip())
    except (OSError, ValueError):
        return None
    return pid if Path(f"/proc/{pid}").exists() else None


def status_fields(pid):
    """VmRSS in kB and the thread count, or blanks if the process is gone."""
    rss = threads = ""
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                rss = int(line.split()[1])
            elif line.startswith("Threads:"):
                threads = int(line.split()[1])
    except OSError:
        pass
    return rss, threads


def count_fds(pid):
    try:
        return len(os.listdir(f"/proc/{pid}/fd"))
    except OSError:
        return ""


def units():
    """(loaded, failed) `openseat-*` units that are not the package's own."""
    done = subprocess.run(
        ["systemctl", "list-units", "--all", "--plain", "--no-legend", "--no-pager", "openseat-*"],
        capture_output=True, text=True)
    loaded = failed = 0
    for line in done.stdout.splitlines():
        fields = line.split()
        if len(fields) < 4 or fields[0] in PACKAGED_UNITS:
            continue
        loaded += 1
        if fields[2] == "failed":
            failed += 1
    return loaded, failed


def entries(directory):
    try:
        return len(os.listdir(directory))
    except OSError:
        return 0


def run_dirs(target):
    run = Path(target["run_dir"])
    return sum(entries(run / kind) for kind in ("i", "b", "p"))


def network_namespaces():
    # Everything in the directory but the resolver file instances share.
    try:
        return sum(1 for name in os.listdir("/run/openseat-netns") if name != "resolv.conf")
    except OSError:
        return 0


def userdb_records():
    try:
        return sum(1 for name in os.listdir("/run/userdb")
                   if name.startswith("openseat-u") and name.endswith(".user"))
    except OSError:
        return 0


def processes(target):
    """(pasta processes, processes of instances).

    An instance's process is, with the `systemd` backend, one of a user
    in `isolation.uid_range`; with the `process` backend, one whose
    working directory or command line is inside the scratch directory and
    which is not the Hub."""
    pasta = instances = 0
    hub = hub_pid(target)
    low, high = target["uid_range"]
    marker = target["data_dir"].rstrip("/") + "/"
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            status = Path(f"/proc/{entry}/status").read_text()
            name = status.split("\n", 1)[0].split(":", 1)[1].strip()
            uid = int(next(line for line in status.splitlines()
                           if line.startswith("Uid:")).split()[1])
            if target["backend"] == "systemd":
                # Only the installed Hub has them, one for each instance
                # with network access.
                if name.startswith("pasta"):
                    pasta += 1
                    continue
                instances += low <= uid <= high
            elif int(entry) != hub:
                command = Path(f"/proc/{entry}/cmdline").read_bytes().decode(errors="replace")
                instances += marker in command.replace("\0", " ") + " "
        except (OSError, StopIteration, ValueError, IndexError):
            continue  # the process ended while it was read
    return pasta, instances


def event_rows(target):
    database = Path(target["data_dir"]) / "hub.db"
    try:
        connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True, timeout=5)
        try:
            return connection.execute("SELECT count(*) FROM events").fetchone()[0]
        finally:
            connection.close()
    except sqlite3.Error:
        return ""


def tree_size(directory):
    """(files, kB) under a directory, links not followed."""
    files = size = 0
    for root, _, names in os.walk(directory):
        for name in names:
            try:
                size += os.lstat(os.path.join(root, name)).st_size
                files += 1
            except OSError:
                pass
    return files, size // 1024


def database_kb(target):
    total = 0
    for name in ("hub.db", "hub.db-wal"):
        try:
            total += (Path(target["data_dir"]) / name).stat().st_size
        except OSError:
            pass
    return total // 1024


def sample(target, started, phase):
    pid = hub_pid(target)
    rss, threads = status_fields(pid) if pid else ("", "")
    helper_rss = ""
    loaded = failed = 0
    if target["backend"] == "systemd":
        helper = main_pid("openseat-helper.service")
        helper_rss = status_fields(helper)[0] if helper else ""
        loaded, failed = units()
    pasta, instances = processes(target)
    log_files, log_kb = tree_size(Path(target["data_dir"]) / "logs")
    return {
        "time": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "elapsed_s": round(time.time() - started),
        "phase": phase,
        "hub_pid": pid or "",
        "hub_rss_kb": rss,
        "hub_fds": count_fds(pid) if pid else "",
        "hub_threads": threads,
        "helper_rss_kb": helper_rss,
        "units": loaded,
        "units_failed": failed,
        "run_dirs": run_dirs(target),
        "netns": network_namespaces(),
        "pasta": pasta,
        "userdb": userdb_records(),
        "instance_procs": instances,
        "events": event_rows(target),
        "log_files": log_files,
        "log_kb": log_kb,
        "db_kb": database_kb(target),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--target", required=True)
    parser.add_argument("--csv", required=True)
    parser.add_argument("--phase-file", required=True)
    parser.add_argument("--every", type=float, default=60.0, help="seconds between rows")
    args = parser.parse_args()
    target = json.loads(Path(args.target).read_text())
    started = time.time()
    next_at = time.monotonic()
    with open(args.csv, "w", newline="") as out:
        writer = csv.DictWriter(out, fieldnames=COLUMNS)
        writer.writeheader()
        while True:
            try:
                phase = Path(args.phase_file).read_text().strip()
            except OSError:
                phase = ""
            writer.writerow(sample(target, started, phase))
            out.flush()
            next_at += args.every
            time.sleep(max(0.0, next_at - time.monotonic()))


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(0)
