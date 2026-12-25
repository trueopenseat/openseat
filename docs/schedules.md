# Schedules

A script or a document can run at set times. The schedule is a setting of
the space, in the `[job]` table of the project file, and the Hub starts the
runs itself. See [jobs.md](./jobs.md) for runs, and
[project-file.md](./project-file.md#job) for the table.

```toml
[job]
schedule = "0 7 * * 1-5"
timezone = "Europe/Warsaw"
missed = "skip"
```

This space runs at 07:00 Warsaw time from Monday to Friday.

In the dashboard, a space's **Schedule** part shows the schedule, pauses and
resumes it, and sets or clears it through a review of the Hub's own page
([dashboard.md](./dashboard.md#schedule), [reviews.md](./reviews.md)). A
variant's schedule is shown there and can be paused and resumed; it is set in
the project file only.

## The settings

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `schedule` | five cron fields | none | When the space runs: minute, hour, day of month, month, day of week. |
| `timezone` | IANA zone name | `"UTC"` | The zone the fields are read in, such as `"Europe/Warsaw"` or `"America/New_York"`. |
| `missed` | `"skip"` or `"run_once"` | `"skip"` | What happens to firings the Hub could not deal with in time. See [Missed firings](#missed-firings). |

`timezone` and `missed` without `schedule` are refused with
`schedule.invalid`. A service with a schedule is refused with
`schedule.not_job`.

## The fields

| Field | Values |
| --- | --- |
| minute | `0`–`59` |
| hour | `0`–`23` |
| day of month | `1`–`31` |
| month | `1`–`12`, or `jan`–`dec` |
| day of week | `0`–`7` (`0` and `7` are Sunday), or `sun`–`sat` |

*   A field is `*`, a number, a range `a-b`, a list of those separated by
    commas, or `*` or a range with a step `/n`: `*/15`, `9-17/2`.
*   Names are three English letters in any letter case, and only in their
    own field.
*   There is no seconds field and no year. `@daily` and the other `@`
    words, `?`, `L`, `W` and `#` are refused with `schedule.invalid`.
*   When both the day of month and the day of week are given, the space
    runs on a day that matches either, as in cron. `0 7 */2 * 1` runs at
    07:00 on odd days of the month and on every Monday.
*   A schedule that never fires, such as `0 7 31 2 *`, is refused with
    `schedule.invalid`.

## How often

A schedule may fire at most `limits.schedule_firings_per_day` times on a
day: 288 by default, one every five minutes. The count is the number of
minutes its minute field matches times the number of hours its hour field
matches, which is how often it fires on a day without a clock change. `*
* * * *` (1440) and `*/4 * * * *` (360) are refused with
`schedule.too_frequent`; `*/5 * * * *` (288) and `*/7 * * * *` (216) are
accepted, in every zone. The operator sets the limit in
[`hub.toml`](./configuration.md#limits). A schedule already set is not
checked again when the operator lowers it.

The day the clocks go back has an hour more (two in a few zones). A schedule whose minute or
hour field holds `*` or a step fires in that hour too, so `*/5 * * * *` in
`Europe/Warsaw` fires 300 times on that day. The limit does not count it:
the specification counts every local day of the coming year, which would
refuse `*/5 * * * *` in every zone with clock changes and walk a year of
firings for each check.

## Clocks that change

Firing times are worked out on the local clock of the zone. The zone data is
built into the Hub and is updated with its releases.

| The local time | Hour field is a number or a list | Hour field is `*` or `*/n` |
| --- | --- | --- |
| does not exist that day (clocks went forward) | One firing, at the first instant after the skipped hour | No firing for the skipped times |
| happens twice (clocks went back) | One firing, at the first time | A firing each time |

So `30 2 * * *` in `Europe/Warsaw` runs once on both change days, and
`*/15 * * * *` runs four times in every real hour.

## Missed firings

A firing that is more than 60 seconds old when the Hub looks at it is
missed: the Hub was stopped, stalled, or its clock was set forward.

*   With `missed = "skip"` none of them starts a run.
*   With `missed = "run_once"` the newest of them starts one run.

In both cases the event `schedule.firings_missed` says how many were missed
and why: `late`, or `no_version` when the space had no active version.
A firing is not started twice: not after a restart, and not when the
clock is set back by up to an hour. If the clock is set back by more than
an hour, the Hub records `schedule.clock_reset` and goes on from the new
time, as the specification asks, so that the schedule is not silent until
the wrong time comes round. That is the known exception to "at most
once": a firing between the new time and the wrong one that was already
dealt with comes round again and can start again. The same holds for a
second Hub process on the same database whose clock differs by more than
an hour from the one that wrote the mark.

## Runs of a firing

A firing starts a run with the trigger `schedule`, the firing time in
`scheduled_for`, and the version active at that moment. `[job]
concurrency` applies as to a request:

*   `skip`: while a run of the space is queued or running, the firing
    starts nothing and records `schedule.firing_refused` with the reason
    `run.already_active`.
*   `queue`: the run waits; with `limits.run_queue` runs waiting, the
    firing starts nothing and records the reason `run.queue_full`.
*   `allow`: the run starts, or waits for `limits.runs_per_space`.

Only these refusals, and a space without an active version, deal with a
firing without a run. When the run cannot be started for another reason,
such as a failure of the database, the firing is kept and the next look,
five seconds later, tries again. Once the firing is more than 60 seconds
late it is tried no more: it starts nothing and records the event
`schedule.firing_refused` with the error's code, whatever `missed` says.

A scheduled run that fails is retried as `[job] retries` says. The retry has
the trigger `retry` and no `scheduled_for`.

A space without an active version starts nothing; its schedule shows the
state `waiting`. Each of its firings is still dealt with, and records one
`schedule.firings_missed` event with the reason `no_version`: an hourly
schedule on a space that was never deployed records one event an hour
until it is deployed, paused or cleared.

A schedule keeps firing when its owner's account is disabled. The runs
start as before; what a disabled owner loses is their own external
account: the owner's token is not given to the runs. Pause or clear the
schedule to stop it.

## Changing it between deployments

```bash
openseat schedule "0 7 * * 1-5" --timezone Europe/Warsaw -s sales-report
openseat schedule -s sales-report             # show it
openseat schedule --pause -s sales-report
openseat schedule --resume -s sales-report
openseat schedule --clear -s sales-report
```

A schedule set with the command lasts until the next deployment, which takes
the schedule from the project file, as with every setting. The command says
so. A deployment that changes or removes the schedule writes a line in its
log, and a rollback that does prints one. Both record the event
`schedule.changed` with the old and the new schedule. To keep a schedule,
put it in `openseat.toml`.

Changing the fields or the zone starts the schedule afresh from that moment:
no earlier firing is made up. When the clock was set back, it starts from
the last firing dealt with instead, so changing a schedule and changing it
back does not start a firing again.

`--pause` stops firings until `--resume`. Firings while paused are not made
up afterwards and leave no event. A deployment keeps a pause. Any
collaborator can pause and resume; each records `schedule.paused` or
`schedule.resumed` with who did it, shown by `openseat events`.

`openseat schedule` shows the fields, the zone, `missed`, the state
(`active`, `paused` or `waiting`), the next five firing times with their
offset from UTC, and the last firing that started a run. `openseat status`
shows the schedule in one line, and `openseat runs show` the firing time of
a scheduled run.

## The API

| Request | Scope | Answer |
| --- | --- | --- |
| `GET /api/v1/spaces/{name}/schedule` | `read` | `200` with the schedule, or `404` `schedule.not_set` |
| `PUT /api/v1/spaces/{name}/schedule` | `deploy` | `200` with the schedule; `400` `schedule.invalid` or `schedule.too_frequent`; `409` `schedule.not_job`, or `conflict.revision` when the space changed meanwhile |
| `DELETE /api/v1/spaces/{name}/schedule` | `deploy` | `204`; `404` `schedule.not_set`; `409` `conflict.revision` |
| `POST /api/v1/spaces/{name}/schedule/pause` | `deploy` | `200` with the schedule, or `404` `schedule.not_set` |
| `POST /api/v1/spaces/{name}/schedule/resume` | `deploy` | as `pause` |

`GET`, `pause` and `resume` take `?variant=<name>` for a variant's
schedule, `404` `variants.unknown` for a name the settings do not have;
`PUT` and `DELETE` refuse it (see [Schedules of variants](#schedules-of-variants)).

`PATCH /api/v1/spaces/{name}` (`openseat settings set`) does not change a
schedule: `job.schedule`, `job.timezone` and `job.missed` are refused there,
set or unset, with `settings.invalid`, and any other change of the settings
keeps them, with the mark and the pause. The `PUT` above and a deployment
are the only ways a schedule is set; both check it and record
`schedule.changed` with who changed it.

Each change needs `space.schedule.edit` in the space and reading needs
`space.settings.read`; a collaborator holds both. The body of `PUT` is
`{"schedule": "0 7 * * 1-5", "timezone": "Europe/Warsaw", "missed":
"skip"}`; `timezone` and `missed` may be left out.

## Schedules of variants

Each variant of a document may have a schedule of its own, in its
`[variants.<name>]` table, with the same keys as `[job]` (see
[reports.md](./reports.md#schedules)). It fires by the rules of this page,
with a mark and a pause of its own, and each event it records names the
variant. The default's schedule stays in `[job]`.

```bash
openseat schedule -s sales-report --variant apac           # show it
openseat schedule -s sales-report --variant apac --pause
openseat schedule -s sales-report --variant apac --resume
```

*   A variant's schedule is set in the project file only. `PUT` and
    `DELETE` with `?variant=<name>` are refused with `request.invalid`;
    `openseat schedule --variant` neither sets nor clears one.
*   `GET`, `pause` and `resume` take `?variant=<name>`; without it they
    are the default's.
*   The space's schedules share one budget. When any schedule of the
    space changes, by a deployment, a rollback or a `PUT` of the
    default's, the firings per day of all of them, the default's and the
    variants' together, must be within `limits.schedule_firings_per_day`;
    otherwise the change is refused with `schedule.too_frequent`, though
    each schedule alone would pass. While nothing changes, nothing is
    checked: a space left over a limit the operator lowered keeps firing,
    and its next change of a schedule must bring the total under the
    limit in one step.
*   A deployment that removes a variant deletes its schedule. One that
    brings it back starts it afresh, not paused.
*   Each firing renders that variant. `concurrency` applies to the
    variant alone: a firing that finds a run of the same variant queued
    or running is refused by `skip` and records `schedule.firing_refused`,
    as the default's does. So is a firing that finds the space's queue
    full; it is not made up.
*   Missed firings follow the variant's own `missed`. The events
    `schedule.firing_refused`, `schedule.firings_missed`,
    `schedule.clock_reset`, `schedule.paused`, `schedule.resumed` and
    `schedule.changed` name the variant.

## One Hub

The scheduler runs in the Hub under the lease `scheduler`. It looks every
five seconds at the schedules whose next firing is due; the next firing of
each is kept beside its mark, so a look with nothing due costs one query. A second Hub
process on the same database does not start a firing a second time: dealing
with a firing is one database update that succeeds only once.

## What was tested

The rules on this page are tested in
`crates/openseat-types/src/schedule/tests.rs`,
`crates/openseat-deploy/tests/scheduler.rs` (with a clock the tests move:
a Hub stopped across firings, a clock set forward and back, two schedulers
on one database), the store's conformance tests, and
`crates/openseat-hub/tests/e2e_scheduler.rs` (the API and the CLI against a
Hub whose clock is set to just before a firing). The refusal of `PUT` with
`?variant=` is tested in `crates/openseat-hub/tests/e2e_variants.rs`.
