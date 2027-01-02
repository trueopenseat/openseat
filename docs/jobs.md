# Jobs: scripts and documents

A job is content that runs to completion. A service keeps instances running
and answers requests; a job is started, does its work, and ends. This
release has three kinds of job:

*   a **script** (Python, R, bash or Rust) that runs when someone asks for a run;
*   a **document** (Quarto or R Markdown) that is rendered when it is
    deployed and whenever someone asks for a run. The rendered files are
    served at the space's address, to whoever may open the space;
*   **finished files** (`static`), such as HTML a publisher rendered
    elsewhere, which a deployment copies into its output, to be served the
    same way.

A run is asked for with `openseat run`, through the API, by a deployment,
or by the space's schedule ([schedules.md](./schedules.md)). A scheduler
outside the Hub, such as cron or a CI system, can also ask with a token
that has only the `run` scope.

At the end of this page is a list of what was tested and what was not.

## The seven job types

| Type | Detected by | What a run does | Output served |
| --- | --- | --- | --- |
| `script-python` | a Python lockfile and `main.py` | runs the script in its uv environment | no |
| `script-r` | `renv.lock` and `main.R` | runs the script with its renv library | no |
| `script-bash` | `main.sh` and no lockfile | runs the script with `/bin/bash` | no |
| `script-rust` | a `Cargo.toml` that names no web framework | runs the program Cargo built | no |
| `quarto` | `_quarto.yml`, or a `.qmd` file | `quarto render` to HTML | yes |
| `rmarkdown` | `renv.lock` and a `.Rmd` file | `rmarkdown::render` to HTML | yes |
| `static` | `index.html` and neither a lockfile nor code, below every other type | copies `directory` into the output | yes |

[content-types.md](./content-types.md#job-types) says what each needs.
`quarto` and `rmarkdown` need tools the operator installs; see
[Tools](#tools-the-operator-installs) below.

## A first script

```bash
mkdir nightly && cd nightly
printf 'echo "hello from $OPENSEAT_SPACE"\n' > main.sh
openseat init      # detects script-bash, writes openseat.toml
openseat deploy    # builds the environment, if the type has one; runs nothing
openseat run --follow
```

`openseat deploy` of a script does not run it. `openseat run --follow`
prints what the script writes and exits with the script's exit code.

## A first document

```bash
openseat init      # in a directory with report.qmd: detects quarto
openseat deploy    # renders the document; the start phase is the render
```

The address printed at the end serves the page. `openseat run` renders it
again, for example when the data it reads has changed.

A document space serves files only. Nothing of the publisher's runs when a
viewer opens the page.

## Runs

A run is one execution. It has an id, a state, and a log.

| State | Meaning |
| --- | --- |
| `queued` | It waits for its turn. |
| `running` | Its program runs. |
| `succeeded` | The program exited with code 0, and its output, if the type has one, was accepted. |
| `failed` | The program exited with another code, was ended by a signal that no stop explains, or its output was refused. `reason` says which. |
| `timed_out` | It ran longer than `run_timeout` and was ended. |
| `cancelled` | Someone cancelled it. |
| `lost` | The Hub found neither a result nor a running program, its unit was stopped by a signal the Hub did not send, the Hub gave the run up because the helper could not say how it was doing, or the node that ran it was declared gone and did not come back in time. |

A run that did not succeed has a `reason`, one of the `run.*` codes of
[troubleshooting.md](./troubleshooting.md#runs).

A run has a trigger: `api` (someone asked, with the CLI or the API),
`deploy` (the render of a deployment), `rollback` (the render of a rollback
to a version without kept output) or `retry`. A space that serves a program
has runs of one trigger only, `migrate`: the command a deployment runs once
before the first instance of its version starts. Nobody can ask for one, and
it is never tried again.

A run uses the version that was active when it was asked for. A deployment
that finishes while a run waits does not change what that run runs.

### Commands

```bash
openseat run [SPACE]              # ask for a run and return
openseat run [SPACE] --follow     # print its log, exit with its exit code
openseat run [SPACE] --wait       # wait without the log, exit with its exit code
openseat runs [SPACE]             # list the runs of a space
openseat runs show <ID>           # one run
openseat runs log <ID> [--follow] # what it wrote
openseat runs cancel <ID>         # end a queued or running run
openseat runs outputs [SPACE]     # the outputs a document space keeps
```

Without `SPACE` the commands use the space of `openseat.toml` in the current
directory. [cli.md](./cli.md#openseat-run) has the details.

`--follow` and `--wait` exit with the program's exit code when the run
failed with one, with 0 when it succeeded, and with 1 for every other end.
Both report the run they started. A retry is another run; `openseat runs`
shows it.

Pressing Ctrl-C while following stops the following, not the run.

Starting and cancelling a run are for the space's collaborators and owners.
The space's viewers may read its runs and their logs (`openseat runs`,
`openseat runs show`, `openseat runs log`, followed too, and the dashboard's
Runs part), but not the values a run was given, the words about the backend
or the node a run failed on (they get a neutral sentence), or the runs of
deployments and rollbacks, which belong to the deployments. "Viewers" are
whoever may open the space: for a space whose visibility is `all_users`, every
signed-in account, and for a `public` space, everyone. A script that prints
secrets to its log shows them to all of them: keep secrets out of what a
script prints.

The run that a deployment or a rollback makes (the render of a document) is
a step of that deployment. To cancel it takes what a deployment takes: the
`deploy` scope and the right to deploy to the space. A token with only the
`run` scope is refused with `auth.forbidden`. Runs asked for with
`openseat run`, and their retries, are cancelled with the `run` scope.

### The log of a run

A run's log holds at most 64 MiB. This is fixed; it is not a setting. The
Hub looks at the size about twice a second. A run whose log is over the
limit is stopped and ends as `failed` with `run.failed` and a message that
says so; its output is not published. The log is then cut at 64 MiB and
ends with a line that says that it was cut. Between two looks a run can
write more than the limit to the disk; that part is removed with the cut.
A program that writes much should write to a file in the data directory.

A known limit: only the Hub enforces this. The unit itself has no limit on
its log. While the Hub is stopped, a run on the `systemd` backend goes on
and can write to its log until its time limit (`run_timeout`, at most the
operator's `limits.run_timeout`) ends it or the disk is full. When the Hub
is back it stops such a run if it still goes, and cuts the log. A limit in
the unit was looked at and not built: systemd's file size limit
(`LimitFSIZE`) would also limit every file of the output and of the data
directory, and a program between the run and its log would be one more
process to keep alive for every run.

### What a run sees

A run has the sandbox of an instance, with these differences:

*   It has no socket and receives no requests.
*   `HOME` is `/tmp/home`, a private temporary directory that is removed
    with the run. The space's data directory is at `OPENSEAT_DATA_DIR` and
    is kept across runs and versions. Every run of every version, and
    whoever can deploy to the space, can write to it; the owner's approval
    of a space's state does not cover it (see
    [hub-socket.md](./hub-socket.md#the-owners-approval)).
*   A type that writes beside its sources (`quarto`, `rmarkdown`) gets a
    writable copy of the bundle. Other types see the bundle read-only.
*   A document type gets an output directory, named by
    `OPENSEAT_OUTPUT_DIR`.
*   `OPENSEAT_RUN` holds the run's id. `OPENSEAT_INSTANCE` is not set.
*   `OPENSEAT_VARIANT` holds the name of the variant the run renders,
    and is empty for the default rendering. See [reports.md](./reports.md).
*   `network` of `[resources]` applies as for instances. Quarto with
    Python chunks also gets a loopback interface of its own, which Jupyter
    needs.

`[launch] env` and secrets reach a run as variables, as they reach an
instance. `[launch] command` is refused for a job: the type decides what a
run runs.

### Parameters

A job declares parameters in `[params]` of its project file; see
[project-file.md](./project-file.md#params). Each run gets the default
values, or the values given for it (below). No value is ever in a run's
command line.

| Type | How a run gets the values |
| --- | --- |
| `script-python`, `script-r`, `script-bash`, `script-rust` | One variable per parameter, `OPENSEAT_PARAM_<name>`, the name as declared. A boolean is `true` or `false`, an integer is in decimal, a number is in its shortest form (`2`, `0.1`, `1e300`), and a date is `YYYY-MM-DD`. |
| `quarto` | A JSON file, `.openseat-params.json`, at the top of the run's copy of the bundle, passed with `--execute-params`. |
| `rmarkdown` | The same file, passed to `rmarkdown::render` as `params`. |
| `static` | None: `[params]` is refused with `params.invalid`. |

The file is written new for each run, after the copy, and a link of that
name in the bundle is never followed. A bundle with a file or directory
named `.openseat-params.json` at its top is refused with `params.invalid`.

With parameters declared, these are refused with `params.invalid`, because
a stored result would show old values:

*   `quarto`: a `_freeze` directory, or a directory whose name ends in
    `_cache`, or `.jupyter_cache`, anywhere in the bundle.
*   `rmarkdown`: a directory whose name ends in `_cache`.

`quarto` with Python chunks needs the package `papermill` in the lockfile
to take parameters; without it the deployment fails with
`plan.missing_package`.

A version without `[params]` has the plan it had before parameters
existed. A run of it gets no `OPENSEAT_PARAM_` variable and no file.

A bundle published through Connect's clients has no `[params]` of its own:
it keeps the declarations of the space's active version. If its type takes
no parameters and the active version declares some, every such publish
fails with `params.invalid`. A deployment with the CLI whose project file
has no `[params]` clears the declarations; the publish then succeeds.

#### Values for one run

A script's run can be given values:

```bash
openseat run nightly-load --param day=2026-11-28 --follow
```

or with the API, `POST /api/v1/spaces/{name}/runs` with the body
`{"params": {"day": "2026-11-28"}}`. A value is of its parameter's JSON
type, or text in the type's form (`"7"` for an integer, `"true"` for a
boolean); the CLI sends text. Parameters left out take their defaults.
`openseat params <space>` lists the declarations.

*   It needs what starting a run needs: `space.runs.start`, which a
    collaborator holds, and a token whose scope covers it (`run` does). A request from the space itself on its
    Hub socket takes no values.
*   A value that does not fit its declaration, an unknown name, or values
    for a space that declares no parameters is refused with
    `params.invalid`. The message names the parameter, never the value.
*   A document's runs publish its output, so a document takes no values
    for one run: `params.use_variant`.
*   On a space with an integration attached as `owner`, only the owner
    gives values: anyone else is refused with `params.owner_only`.
*   The complete values, given and defaulted, are stored with the run and
    shown with it (`openseat runs show`, `GET /runs/{id}`) to the space's
    collaborators and owners; a viewer reads the run without them. Events, the Hub's log, mail and addresses carry the
    names of given parameters, never their values. Values are not
    secret: never pass a secret as a value.
*   A retry of a run uses the same values, the same version and the same
    requester.

**The owner's token.** A run with values given by anyone other than the
space's current owner never gets the owner's token. While it runs, every
request of the space for the owner's token is refused with
`integration.owner_approval_needed`, even if the integration was
attached and approved after the run was asked for, and the same holds
for its retries. The owner's approval covers the version, the settings
and the secrets, never a run's values. A run that took only its defaults
is not affected. "Current" is judged at each request: when the space
gets another owner, a run with the earlier owner's values loses the
token too.

Such a run withholds the owner's token from every unit of the space,
not only from itself: units of a space share a user and can reach each
other's sockets. While it runs, and while a retry of it runs, other runs
and instances of the space are refused the owner's token as well. The owner
ends this by cancelling the run (`openseat runs cancel <run id>`); a
cancelled run is not retried.

**What the document or script does with a value is its own.** A string
value printed by a page reaches the page as it is: Quarto and R Markdown
do not escape it, and HTML in it becomes part of the page. A collaborator
can already deploy any page, so this gives nobody a new right, but a
document that shows values should escape them. Through Quarto a `number`
whose value is whole, such as `2.0`, may arrive as an integer.

### The settings: `[job]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `run_timeout` | duration | `"1h"` | The longest a run may take. Not more than the operator's `limits.run_timeout`. |
| `concurrency` | `"skip"`, `"queue"` or `"allow"` | `"skip"` | What happens to a request while a run of the space is queued or running. |
| `retries` | integer | `0` | How often a run that failed or was lost is tried again. At most 10. |
| `schedule` | five cron fields | none | When the Hub starts a run by itself. See [schedules.md](./schedules.md). |
| `timezone` | IANA zone name | `"UTC"` | The zone of `schedule`. |
| `missed` | `"skip"` or `"run_once"` | `"skip"` | What happens to firings the Hub missed. |

`concurrency`:

*   `skip`: the request is refused with `run.already_active`.
*   `queue`: the run waits and starts when the one before it has ended. At
    most `limits.run_queue` runs of a space wait; beyond that the request is
    refused with `run.queue_full`.
*   `allow`: runs overlap, up to `limits.runs_per_space`; further ones wait.

A run can also wait because its backend refuses its runtime
([podman.md](./podman.md)). It is then shown as `queued` with the reason
`backend.runtime_refused`, uses no attempt, and starts when the refusal
has ended. The reason is shown only while the backend refuses, and only
for a run the scheduler reached: a run behind another waiting run of its
variant is a plain `queued` run. The bounds above hold meanwhile: with
`queue` or `allow`, requests beyond `limits.run_queue` are refused with
`run.queue_full` until then. While the refusal stands, the Hub starts
one waiting run from time to time as a test. When the test is not seen,
the run is stopped after a few seconds and waits again with its attempt
unused, but the beginning of its script has run. The event `run.started`
is written at each such start.

The render of a deployment or of a rollback does not follow `concurrency`:
it is not refused and does not wait behind the space's other runs. It does
wait for one of the server's `limits.concurrent_runs` places.

When the server is at `limits.concurrent_runs`, waiting runs of different
spaces take turns: the space whose run started longest ago goes first.

`retries`: a run that ended as `failed` or `lost` is tried again after 30
seconds, then 60, then 120, doubling each time. The new run has `retry_of`
and a higher `attempt`. A run that timed out, was cancelled, was killed for
its memory, or whose output was refused or too large is never tried again:
the same would happen. Nor is a run whose output found the disk full
(`storage.no_space`): a retry at once would find it full too. Nor is a run the Hub gave up without seeing it end
([below](#the-time-limit-and-the-hub)): it may still be running. The render of a deployment is not tried again; the
deployment fails.

A script with `retries` must be safe to run again. A run that failed or was
lost may have done part of its work, such as sending mail or writing to a
database, before it ended, and the retry does it again from the start.
Check first whether the work is already done, or leave `retries` at `0`.

These settings can be changed without a deployment, with
`openseat settings set`; the schedule with `openseat schedule`. No render
follows a change of settings.

### The time limit and the Hub

On the `systemd` backend a run is a unit of systemd, and the time limit is a
property of that unit. A run goes on while the Hub is stopped or restarted.
It is ended at its limit whether the Hub runs or not, and its exit code is
written to a file that the Hub reads when it is back. The limit is the
`run_timeout` the space had when the run started, and it is stored with the
run: a change of `run_timeout` applies to the next run, and the Hub keeps
using the started run's own limit, also after a restart.

A run is recorded as `running` just before the Hub starts its unit. If the
Hub stops in that moment, no unit is started, and the run ends as `lost`
when the Hub is back.

A Hub that is asked to stop first lets go of its runs. From then on it
stops no run, records no end and removes nothing of a run, also when the
answer to a start it asked for arrives while it stops, and also when a
request cancels a run then: the row says cancelled, and the next Hub stops
the unit. A run whose start was answered goes on, and its own time limit
ends it. Once the backend has answered that a run started, the Hub never
stops it because it could not read something from its database, such as
the backend's state: the run goes on, and the Hub looks again.

The same holds for a run that a Hub takes up at its start, for a run
that waits, and for the instances and builds of a backend. A run taken up
whose space or version cannot be read from the database is kept: it is
not stopped or ended, and the Hub reads it again at each look until the
database answers. A run that waits stays waiting. Only an answer of the
database ends a run: its space is gone, or its version is no longer kept.
An instance that started, and a build that ended, are not stopped or
thrown away because the backend's state cannot be read afterwards.

A helper of another release may answer a run's end with a word this Hub
does not know. The Hub reads the answer, records the run as `lost`, and
its message names the word. Install the helper and the Hub of one release
together.

A run's unit that is ended by a stop request, by `systemctl stop` or by
anything else that asks systemd to stop it, ends cleanly for systemd, with
the signal of the stop. That is not the program's failure. The Hub reads it
as stopped. When the Hub asked for the stop, the run ends as the Hub asked:
`cancelled` for a cancel, `failed` for a log over its limit. When nobody in
the Hub asked, the run ends as `lost`, and its message says that it was
stopped by a signal. The message does not say who sent the signal: a stop
request on the host and a program in the unit that sends SIGTERM, SIGINT,
SIGHUP or SIGPIPE to its own main process look the same to systemd. A program that catches SIGTERM and exits
with a status of its own looks to systemd like its own exit, and is read
as one.

The result the run's unit writes when it ends and the record that systemd
keeps of a unit give one answer. A run that the time limit ended is
`timed_out` whichever of the two the helper reads: systemd's word for that
end is `timeout`, and the program exited at or after the limit. A program
that exits by itself just after the limit, before systemd's timer fires,
keeps its own exit. An exit status from 200 to 243 is a unit that systemd
could not set up, in both.

A start that the helper answers as busy (another request holds the space,
its account or the run) made nothing. The Hub asks again, after half a
second and then after twice as long each time, up to 30 seconds between two
tries and 10 minutes in all. Only then does the run end as `lost`, and
`retries` applies.

A Hub that starts and finds a run going on a backend that is `stopped`
cancels the run. One on a backend whose state it cannot tell is watched
and not cancelled: its end is its own. `admin status` names it, and the Hub
cancels it only if it later finds the backend stopped.

After a restart of the host there are no units and no results. A run that
was going then ends as `lost` when the Hub is back, and its working copy
and unfinished output are removed. The helper can do that because it wrote
the run's id and its instance id into the run's directory on the disk
before it started the run (the file `started`, which belongs to root). The
file is written whole or not at all. One that says nothing about the run,
because it is empty, cut off or another run's, counts as no file: the run
ends as `lost`, and what the Hub's user owns of it is removed. What was
given to the space's user stays then, because nothing says which unit it
was given to; the hourly pass reports that directory each time, and an
administrator removes it (`rm -rf <data>/runs/<run id>` as root, when no
unit `openseat-r-*` runs).

If the helper answers 30 times in a row, about a quarter of a minute, that
it knows no run under the run's ids, the Hub gives the run up as `lost`, so
that its space can run again. Any other trouble of the helper's (systemd
does not answer, a file cannot be read, too many open files) is no answer
about the run: the Hub asks again, for as long as it takes, and the run goes
on meanwhile. Only when the helper cannot say how the run ended 30 times
in a row, a minute or more after the run's time limit and the 10 seconds of
a stop, when its unit has surely been ended by that limit, does the Hub
give it up as `lost`. A single look that fails then, such as the first one
of a Hub that was down past that time, gives nothing up.
A helper that cannot be reached at all is asked until it answers, also
after that: the result waits on the disk.

A run that was given up is **not** tried again, whatever `retries` says:
nobody knows how far it got, and its unit may still be running. The Hub
asks the helper to stop the unit. If that is refused too, the unit runs on
until its time limit with nobody watching it, and its output is never
published. The operator sees the run as `lost` with `run.lost`, and its
message says "given up and is not tried again" and either "it was stopped"
or "it could not be stopped either, so it may still be running until its
time limit; its output is not published". `systemctl list-units
'openseat-r-*'` on the host shows such a unit while it runs; it can be
stopped with `systemctl stop`. Until the Hub has stopped it (it keeps
trying) or its time limit has surely ended it, such a unit counts as a
unit of its space whose state the Hub does not know, so the space gets no
owner's token from an integration ([hub-socket.md](./hub-socket.md#the-owners-approval));
this holds across a restart of the Hub. Its directory is removed by the hourly pass
once the unit has ended (see below).

A start that the helper reports as failed may have made the unit all the
same, for instance when its answer did not arrive in time, and the unit
may appear only after that. Unless the error shows that nothing was made
(`run.failed`, a program that could not be started at all), the Hub stops
the unit, and stops it again from time to time; the unit counts for its
space in the same way until its time limit has surely ended it, also when
a stop finds nothing, and the run, `lost`, is not tried again; its
message says so. A start refused with `run.failed` is tried again as
`retries` says.

### What stops a run

A run ends in one of these ways, and its record says which.

*   **It ends by itself.** Its own exit code is kept. A run that ends
    between the moment a stop is decided and the moment the stop
    arrives keeps its own end; it is not recorded as stopped.
*   **Its time limit.** `run_timeout`, kept with the run (see above).
*   **A cancel.** A cancelled run is recorded `cancelled`, whatever else
    happened to it at the same time, and is not started again.
*   **Its moving deadline.** On a cluster (PostgreSQL) and on a backend
    that can arm one (`systemd` with the current helper, `podman`, and
    `kubernetes`, whose agent in the run's pod holds it on the node's own
    boot clock; see [kubernetes.md](./kubernetes.md#runs)),
    the Hub gives each run a deadline: the time of its last good
    heartbeat plus `cluster.run_grace`, on the boot clock of the host.
    The Hub moves it on one sixth of the grace after the last move
    (at a grace of 2 minutes: every 20 seconds), and tries a refused
    round again after 5 seconds. A Hub that is stopped, killed or cut
    off from the database moves nothing, and the host stops the run at
    its deadline, not the Hub: on `systemd` a timer of the helper stops
    the unit, on `podman` the run's supervisor reads a file the Hub
    writes, on `kubernetes` the agent stops it once no confirmation came
    and leaves a mark `deadline`. A run that ignores the stop signal is
    killed later: 10 seconds after on `systemd`, 5 seconds after on
    `podman` and `kubernetes`. The run's result says `deadline`, and its
    record says `lost` with the detail `deadline`; **such a run is
    started again by `retries`**, because it is known to be stopped. On
    `kubernetes` only a run ended by the stop's signal is a `deadline`
    end: one that exits 0 on it, or succeeds as its deadline comes,
    keeps its own end.
*   **No deadline.** A run that has none (the `process` backend, a
    helper that cannot arm one, SQLite) goes on while the Hub is away.
    On a cluster a run like that on a node that is gone is recorded
    `lost` with the detail `may_still_run` and is not started again. On
    SQLite the one Hub records the end of the run when it is back, and
    the run's unit has no timer.

The Hub arms deadlines for runs only. A build or an instance has none
from the Hub, although the helper would arm one for the unit of a build
or an instance if it were asked. A run is recorded as having a deadline
only once the backend has answered that a timer or a file holds it: an
answer that the unit or the run's directory is not there (not started
yet, or over) records nothing. A Hub that dies before the first answer
leaves a run that is recorded as having none, which is not started again
by itself. A run whose backend can no longer arm one, for instance
after the helper was replaced by an older one, is recorded as having none
again at the next round. A run with no timer or file that the Hub knows
of is never retried; a timer that the helper armed and the Hub did not
hear of leaves a run that is stopped and not retried, which is the safe
side.

After a helper is replaced by an older one, the timers it armed before
are still there. A timer fires at its deadline whatever the Hub says
afterwards, so a healthy run that the Hub can no longer extend is stopped
within the grace, and is recorded without a deadline and not retried. A
Podman run that was started by an earlier release has a shim that does
not read the deadline file. The Hub gives it none, its row says so, and
it is not retried when its node is lost. A shim that finds its deadline
already passed when it starts does not start the command. Where the Hub
can read the shim's record, the run ends as stopped at its deadline and
is retried. Where it cannot, the run ends as failed with status 143 and
is not retried.

### Directories of runs that are left behind

Each run has a directory `runs/<run id>` in the data directory, which is
removed when the run is over. If the removal fails, the Hub tries again six
times, first after 2 seconds and then after twice as long each time. A Hub
also looks through `runs/` when it starts and once an hour, and removes the
directory of every run that is over or that the database does not know, at
most 100 in one pass. A pass also stops when 100 removals have failed, and
the next pass goes on where it stopped, so directories that cannot be
removed do not keep the others from being reached. It logs what it removed
and what it could not remove.
Entries of `runs/` that are not named by a run's id are left alone and
logged.

A Hub that is stopped at the moment it starts a run can leave a run that is
recorded as `running` and has no unit. When the Hub is back, that run ends
as `lost` (`run.lost`); with `retries` it is tried again. This was seen in
a host test that stopped the Hub right after it asked for a run. The
message says what the backend's own record says, and no more. With a
record that the backend was asked to start the run (the helper's, or the
`process` backend's, which it writes before it starts the program), it
says "the backend was asked to start the run": asked, not started.
Without one, it says that "no record of its start was found": the Hub may
have stopped before it asked, or the host restarted. The `process`
backend keeps its record in the runtime directory, which a restart of the
host empties.

The Hub stores a run's end before it asks the backend to remove what the
run left. A Hub that is stopped between the two leaves a run that is over,
with its real end; the next Hub's pass through `runs/` removes what is
left.

On the `systemd` backend a run's unit has ten seconds to stop. systemd
uses that time once for each stage of a stop: SIGTERM to the run's
processes and a wait; SIGKILL to what is left and a wait; the step that
writes the run's result; and, for what is still left after that step,
SIGTERM and SIGKILL again, each with a wait. Each stage ends as soon as
nothing is left to wait for, so a stop takes at most 50 seconds, and
normally far less. The helper waits that long and 5 seconds more for a
unit to be gone; the Hub waits for the helper's answer the grace of the
stop, that wait, and 30 seconds besides. An instance's or a build's unit
has two seconds and no step after the stop, so at most 8 seconds.

A unit that ended with a failure keeps systemd's record of how its program
ended until the helper resets it. The helper resets a run's unit only once
it has written the run's result, or when the run is removed: a stop does
not reset it.

The render of a deployment is different. A deployment does not survive a
restart of the Hub, so a Hub that starts stops such a render and records it
as cancelled. It asks for the stops of all such renders at once, and waits
for them 20 seconds at most in all. A unit not stopped by then counts as a
unit of its space whose state the Hub does not know, and the Hub stops it
again from time to time.

## Published output

A run of a document type, or of `static`, writes into its output directory. When the program
has exited with code 0 the output is checked, and if it passes it is
published: it becomes what the space serves.

### The check

An output may hold only regular files and directories. It is refused with
`run.output_refused` if it holds a symbolic link, a device, a socket, a
named pipe, a file with a set-user-id or set-group-id bit, a file with more
than one hard link, or directories more than 128 deep. It is refused with
`run.output_too_large` beyond the operator's `limits.output_size` or
`limits.output_files`; directories count as files for that limit.

An output must have an index file: the one its type names (`static` names
its `index` setting), else `index.html`, or exactly one HTML file at its
top. Without one it is refused.

A refused output is removed. The space keeps serving what it served.

When the disk, or a quota of the Hub's user, is full while the output is
copied, stored or published, the run ends `failed` with `storage.no_space`
and is not tried again. Its output and the part already copied are removed,
and the space keeps serving what it served. The operator frees space; the
publisher then runs the job again with `openseat run`.

On the `systemd` backend the root helper makes the check after the run's
unit has ended, and hands the output over as a copy:

*   The helper reads every file and directory of the run's output without
    following a link, checks each again as it opens it, and writes a new
    tree. The new tree is made by root in a directory the space's user
    cannot enter, and is given to the Hub's user, read-only.
*   The limits count the bytes and files that are copied. A file that grows
    while it is read stops the copy at `limits.output_size`.
*   The run's own files are then removed. They are never served.

The reason for the copy: every run of a space has the same user. A second
run of the space that is still going can hold the first run's files and
directories open. With a copy, nothing it holds is part of what is served.

The copy needs disk space: for a short time an output is on the disk twice,
so up to twice `limits.output_size` for each run that is being finished.

### Disk use while a run goes

The output's limits are checked when the output is taken, after the run.
While a run goes, its working copy and its output are not bounded: on the
`systemd` backend nothing measures them before the output is taken, and
on `podman` the shim measures them every 5 seconds and ends a run past
its limits (`run.output_too_large`), which is a watch, not a bound (see
"A run's trees" in [podman.md](podman.md)). A run can fill the disk that
holds the runs' directories. Give that directory a filesystem of its own,
or a quota. `openseat-hub check` says this in a line of information.

### Which output is served

*   A deployment's render is published together with the new version. If
    the render fails, the deployment fails in the `start` phase with the
    run's reason, the earlier version stays active, and the space serves
    what it served.
*   A later run publishes its output if it is a run of the active version
    and no newer run has published since. A run of an older version, or one
    that ends after a newer run, keeps its output in the list and changes
    nothing that is served.
*   A cancelled run publishes nothing. A cancellation that is recorded
    before the run's output is published keeps it from being published,
    also when the run had already ended by itself or its start had failed:
    the run ends `cancelled` and is not tried again. A cancellation that
    arrives once the output is published comes too late; the run keeps its
    end, `succeeded`.
*   `openseat rollback` to a version that has kept output serves that
    output again, without a run. A version without kept output is rendered
    first.

### How it is served

Rendered files are served by the Hub itself, at the space's address, under
the same access rules as an application: access is decided first, for every
request, also for a conditional one.

*   Only `GET` and `HEAD`. Other methods get `405`.
*   `/` serves the index file. A path that names a directory serves the
    `index.html` in it; without the final `/` the answer is a redirect to
    the path with it.
*   A path with a `.` or `..` segment, also percent-encoded, is refused
    with `400`. The Hub opens files in a way that never follows a link and
    never leaves the output directory.
*   Every response has `X-Content-Type-Options: nosniff` and an `ETag`.
    `Cache-Control` is `private, no-cache`, or `no-cache` for a space
    anyone may open. A browser asks again each time and gets `304` when
    nothing changed. A new output has new `ETag` values.
*   The content type comes from the file name. Byte ranges are not
    supported.
*   A space without published output answers `404` with a page that says
    so.

In `subdomain` mode rendered files are never served on the Hub's own host.
In the development mode `same-origin` they are served under `/s/<space>/`
on that host, as applications are.

### What is kept: `[retention]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `runs_kept` | integer | `50` | Run records, with their logs, kept for the space. From 1 to 1000. |
| `outputs_kept` | integer | `5` | Published outputs kept for the space. From 1 to 100. |

A value outside the range is refused with `settings.invalid`. The disk a
space can use for outputs is `outputs_kept` times `limits.output_size`, and
for run logs `runs_kept` times 64 MiB.

The output that is served and the one before it are never removed. An
output that was replaced stays for at least ten minutes, for requests that
still read it. Run logs are also removed after the server's
`retention.logs`.

`openseat-hub backup` does not include outputs. After a restore, a document
space has no output until it is rendered again with `openseat run`.

## Tools the operator installs

Quarto and pandoc are not part of the Hub's package. The operator installs
them and lists each in `hub.toml`:

```toml
[[tools.installed]]
name = "quarto"
version = "1.11.9"
path = "/opt/quarto/bin"

[[tools.installed]]
name = "pandoc"
version = "3.9"
path = "/opt/pandoc/bin"
```

`path` is the directory that holds the program. A run sees the directory
above `bin` read-only. `openseat-hub check` runs `<path>/<name> --version`
for each tool and reports a problem if the program does not run or its
version is not the one listed.

A deployment of a type whose tool is not listed fails in the `plan` phase
with `plan.tool_unavailable`.

On the `systemd` backend the helper reads the same file. It lets a run see
only the tools listed there, so restart the helper after a change.

The `quarto` type was written for Quarto 1.11.9 and the `rmarkdown` type for
pandoc 3.9, with R 4.3.3 and Python 3.13.

## The operator's limits

In `[limits]` of `hub.toml`; see
[configuration.md](./configuration.md#limits).

| Key | Default | Meaning |
| --- | --- | --- |
| `concurrent_runs` | `4` | Runs across the server at once. |
| `runs_per_space` | `2` | Runs of one space at once. |
| `run_queue` | `10` | Runs of one space that may wait. |
| `run_timeout` | `"6h"` | The longest `run_timeout` a space may set. |
| `output_size` | `"1GiB"` | The largest output accepted. |
| `output_files` | `50000` | The most files and directories in an output. |

With several nodes on one database (stage 5.2),
`concurrency`, `runs_per_space` and `run_queue` hold for the space
across all nodes: the database decides each request and each start, so
thirty requests that reach three nodes at once give the same answers as
thirty requests to one. `concurrent_runs` counts for each node: three
nodes run up to three times as many runs at once. A waiting run is
started by any one node, and that node alone ends it, stores its output
and publishes it.

When that node is declared gone and does not come back within the wait
of [cluster.md](./cluster.md#the-runs-of-a-member-that-is-gone), the
run is recorded `lost`, and its event `run.lost` has
`"detail": "may_still_run"`. Such a run is never tried again by itself,
whatever `retries` says: it may still be going on its node. Look at
what it changed, then start it again with `openseat run <space>`. A
node that comes back in time takes the run back, and the run ends as
if nothing had happened.

A run counts against the host budget (`host_instances`, `host_memory`) like
an instance.

## Tokens for a scheduler

The Hub has a scheduler of its own: see [schedules.md](./schedules.md). An
outside scheduler can start runs with a token instead. A token with the scope `run:<space>` may start and cancel runs of that
space and read them. It may not deploy and may not change settings. It may
not cancel the run of a deployment or a rollback; see above.

```bash
openseat tokens create --label nightly --scope run:nightly
OPENSEAT_SERVER=https://hub.example.com OPENSEAT_TOKEN=... openseat run nightly --wait
```

## What was tested, and what was not

Tested, by the tests named in `crates/openseat-hub/tests/e2e_jobs.rs`,
`crates/openseat-deploy/tests/jobs.rs`, `crates/openseat-proxy/tests/static_output.rs`
and the host tests:

*   every rule on this page about states, concurrency, turns, retries,
    cancelling, publishing, rollback and retention;
*   the three script types and the three kinds of document (Quarto with R,
    Quarto with Python, R Markdown) end to end on the `process` backend;
*   `static` on the `process` backend, in the Hub's own process
    (`crates/openseat-hub/tests/static_type.rs`): the copy, a `directory`
    and an `index`, the headers, access, and a link refused as output;
*   on a real systemd: a run to its end, its exit code read after the Hub
    was stopped, the time limit while the Hub was stopped, a Quarto
    document without code rendered in the sandbox, and hostile output
    refused;
*   on a real systemd, with `network = "deny"`: a Quarto document with
    Python, a Quarto document with R and an R Markdown document rendered
    in the run's unit and served. Each document tries to reach an address
    outside and is refused; the Python one also listens and connects on
    its own loopback interface, which Jupyter needs. Each ran as a user of
    the helper's range;
*   on a real systemd: the limits of `[resources]` (`memory`, `pids`,
    `cpu`) are properties of the run's unit, without swap;
*   on a real systemd: a process of the run's user that holds the output
    directory and a file of it open, for writing, changes nothing in what
    was handed over, neither after the hand-over nor while it goes on;
*   the removal of a tree by the Hub does not follow a directory that is
    swapped for a link while the removal runs.

Not tested, or not seen:

*   **A run killed for its memory, and the limits of processes and
    processor time of a run**, are tested by a host test
    (`a_run_that_uses_more_memory_than_its_limit_is_killed_for_it_and_its_processes_and_processor_time_are_limited`
    in `e2e_systemd.rs`): a script that allocates past 64 MiB must end as
    `failed` with `run.oom_killed`, read from the unit's result, publish
    nothing, and leave the space able to run again; 64 processes asked for
    under a limit of 32 must not all start; two busy processes under a
    quarter of a CPU must get less than 1 s of processor time in 2 s. The
    development machine has no memory, pids or cpu controller for units,
    so there the test reads only the unit's properties and prints that the
    rest was NOT VERIFIED HERE. It holds the run to the limits only on the
    hosted CI machine (the `host` job); until that job has passed with it,
    a run killed for its memory has still not been observed.
*   The sandbox tests of documents with code ran on the development
    machine, whose own network does not reach arbitrary addresses
    directly; that the outside is refused means more on the hosted CI
    machine, which does.
*   Tools other than Quarto 1.11.9 and pandoc 3.9 were not tried.
*   The removal of an output after its ten minutes is tested with a clock
    the test moves, not in real time.
*   Large outputs near the default limits were not served or measured.
