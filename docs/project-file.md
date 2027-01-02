# The project file: `openseat.toml`

The project file is at the root of a project directory, and so at the root
of every bundle. It names the space, states the content type, and holds
settings. `openseat init` writes it; see [cli.md](./cli.md#openseat-init).

## Rules for the whole file

*   The format is TOML. The file may be at most 64 KiB.
*   It must set `schema_version = 1`. A file with another version is refused
    with a message about the version.
*   An unknown key or table is an error, so that a misspelt setting is not
    silently ignored.
*   A file that breaks a rule fails the deployment in the `plan` phase with
    `plan.invalid_project_file`. A value that is well formed but not allowed
    fails with `settings.invalid`, `settings.reserved_name` or
    `plan.limit_exceeded`.

Durations and sizes are written as in
[configuration.md](./configuration.md#rules-for-the-whole-file): `"10m"`,
`"4GiB"`.

## The smallest file

```toml
schema_version = 1

[space]
name = "api"
type = "fastapi"
```

## A longer example

```toml
schema_version = 1

[space]
name = "sales-dashboard"
type = "shiny-python"
title = "Sales dashboard"

[runtime]
python = "3.13"
entrypoint = "app:app"

[capacity]
min_instances = 0
max_instances = 5
slots_per_instance = 10
spare_slots = 2
idle_timeout = "10m"
startup_timeout = "2m"

[session]
session_idle_timeout = "15m"

[launch]
env = { LOG_LEVEL = "INFO" }

[resources]
cpu = 2.0
memory = "4GiB"
network = "deny"

[access]
visibility = "all_users"
```

## Where a setting's value comes from

For each setting of `[capacity]`, `[session]`, `[launch]`, `[resources]` and
`[retention]`, the first source that sets it wins:

1.  The space: the project file at the last deployment, or a later change
    with `openseat settings set`.
2.  The content type's defaults. The built-in types set only
    `slots_per_instance`, and `elixir` also sets `max_instances` to 1.
3.  The server's defaults, shown in the tables below.

Variables in `[launch] env` are joined across the sources. Where two sources
name the same variable, the higher one wins.

## `[space]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | text | none, required | The space's name. It is also its address: `<name>.<content domain>`. A DNS label. The names `www`, `api`, `admin`, `hub` and `s` are reserved. |
| `type` | text | none, required | The content type, for example `fastapi`. It is always explicit; a deployment never guesses it. A space keeps its type: deploying another type to it fails with `deploy.type_mismatch`. A space made through the API without a type takes the type of its first deployment. |
| `title` | text | unset | A title for people. |

## `[runtime]`

The type settings. The content type declares which keys exist, and every
value is text. See [content-types.md](./content-types.md) for the keys of
each type. Write a version in quotes: `python = "3.13"`, not `python = 3.13`.
The R types take `r = "4.3"` in the same way.

The types `rust` and `script-rust` build the program from source: a project
with one program needs no setting. With `binary = "dist/hello"` the bundle
brings the finished program instead, where the operator allows it: see
[content-types.md](./content-types.md#rust).

The type `elixir` takes the version of Elixir, the release, the task for the
assets, the function that changes the database and a health path: see [content-types.md](./content-types.md#elixir).
`assets = ""` builds no assets; no other setting of a built-in type may be
empty. [phoenix.md](./phoenix.md) leads through a first project.

## `[capacity]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `min_instances` | integer | `0` | Instances kept running with no traffic. `0` lets the space scale to zero. |
| `max_instances` | integer | `3`; `1` for `elixir` | The most instances. At least 1, and not below `min_instances`. |
| `slots_per_instance` | integer | from the content type | How many sessions or requests one instance serves at once. At least 1. |
| `spare_slots` | integer | `0` | Free slots the Hub keeps ready by starting instances ahead of demand. |
| `startup_timeout` | duration | `"2m"` | An instance that is not ready within this time is stopped, with `instance.readiness_timeout`. |
| `idle_timeout` | duration | `"5m"` | An instance with no work for this long is stopped, down to `min_instances`. |
| `drain_timeout` | duration | `"30m"` | How long an instance of a replaced version may finish its sessions before it is stopped. |
| `wait_limit` | integer | `100` | How many requests may wait for a free slot. |
| `wait_timeout` | duration | `"30s"` | How long a request waits for a free slot before the Hub answers `space.at_capacity`. |
| `request_timeout` | duration | `"5m"` | The longest one request may take. |
| `health_failures` | integer | `3` | This many failed health checks in a row mark an instance as failed. At least 1. |
| `stop_grace` | duration | `"10s"` | The time between asking an instance to stop and killing it. |
| `nodes` | `"any"` or `"one"` | `"any"` | With several nodes on one PostgreSQL database: `"any"` lets every node run instances and runs of the space; `"one"` keeps them on one node, the holder. Set it on a space that cannot share its data between nodes. Accepted, and doing nothing, with one node. A change to `"one"` is made within about two minutes. See [cluster.md](./cluster.md#a-space-on-one-node). May also be set under `[defaults]`. |
| `max_lifetime` | duration | unset | An instance older than this is drained and replaced. Unset means no limit. |
| `assignment` | `"pack"` or `"spread"` | `"pack"` | How a new session picks an instance. `pack` fills the busiest instance that has a free slot. `spread` uses the emptiest. |

## `[session]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `session_idle_timeout` | duration | `"15m"` | A session with no request for this long ends and frees its slot. |
| `session_confirm_timeout` | duration | `"60s"` | How long a new session may take to be confirmed before its slot is freed. |
| `max_sessions_per_user` | integer | `10` | The most sessions one user may hold on the space. At least 1. |
| `identity` | `"header"` or `"start"` | `"header"` | How the application learns who the viewer is. `header` sends `X-Openseat-User` and `X-Openseat-Groups` with each request. `start` runs one instance for each user and tells it the user in `OPENSEAT_USER` and `OPENSEAT_GROUPS` when it starts; it sends neither header. Both send the identity token `X-OpenSeat-Identity` with each request, for the [Hub socket](./hub-socket.md); then `max_instances` is the number of users served at once and `slots_per_instance` counts one user's sessions or requests. It is refused on a public space, on a script or document, and with `min_instances` or `spare_slots` above 0. See [addresses.md](./addresses.md#one-instance-per-user). |
| `pass_authorization` | boolean | `false` | Whether a client's `Authorization` header reaches the application. Off, the Hub removes one that holds a Hub token or 32 letters and digits (the shape of a token for Posit Connect's clients), and a caller who needs both its own `Authorization` and a Hub token sends the token in `X-OpenSeat-Auth`. On, the header reaches the application unless a piece of it begins with `ost_` or `osc_`, or is a token for Posit Connect's clients that the Hub issued, also one revoked or expired; a header that cannot be checked, or that holds more than four such pieces, is removed. The setting applies as soon as it is saved, before the owner approves a collaborator's change. Meant for a public space whose callers have no Hub token. It changes nothing about who may open the space. See [content-types.md](./content-types.md#calling-a-space-with-a-token). |

## `[launch]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `command` | list of text | unset | Replaces the launch command of the content type's plan. Not an empty list. Refused with `plan.limit_exceeded` where the operator set `limits.allow_launch_override = false`. For a version that [brings a finished program](./content-types.md#rust), the first word must be the checked copy, `{env}/bin/<name>`; arguments may follow it. In a project file another command fails the deployment with `plan.invalid_project_file`; in a change of the settings, or a rollback that keeps them, it is refused with `settings.invalid`. |
| `env` | table of text | empty | Variables for every instance. |

A variable name is made of letters, digits and `_`, and does not begin with a
digit. These names are reserved and are refused with
`settings.reserved_name`:

*   every name that begins with `OPENSEAT_` or `CONNECT_`;
*   `PATH`, `HOME`, `TMPDIR`, `VIRTUAL_ENV`, `R_LIBS`, `R_LIBS_USER`,
    `R_LIBS_SITE`.

The Hub sets these variables for every instance: `OPENSEAT_SPACE`,
`OPENSEAT_SPACE_ID`, `OPENSEAT_CONTENT_TYPE`, `OPENSEAT_VERSION`,
`OPENSEAT_INSTANCE`, `OPENSEAT_URL`, `OPENSEAT_BASE_PATH`,
`OPENSEAT_DATA_DIR`, `OPENSEAT_HUB_SOCKET` and `HOME`. `OPENSEAT_DATA_DIR`
and `HOME` are the space's writable data directory, which is kept across
versions. `OPENSEAT_HUB_SOCKET` is the path of the instance's Hub socket
([hub-socket.md](./hub-socket.md)).

A type can have more, which the space may set itself:
[content-types.md](./content-types.md) lists them, such as the
`SECRET_KEY_BASE` that the Hub makes for an `elixir` space.

A space that a galaxy owns has two more, `OPENSEAT_GALAXY`, the name of the
galaxy, and `OPENSEAT_GALAXY_ID`. When a space moves into a galaxy or out of
one, its instances are replaced, each new one ready first, so that they have
the variables of the new owner. An instance that does not become ready is
tried again, and the old one serves until then: the event
`space.units_not_replaced` says so when the first tries have failed, and
`space.units_replaced` when a later one succeeded. The event of the move is
`space.owner_changed`. The runs of a job or a document have the same
variables from their next start.

Do not put a secret in `[launch] env`: the project file is part of the
bundle. Use `openseat secrets set`. A secret reaches the instance as a
variable too.

## `[resources]`

Limits for each instance. The defaults are the operator's
`[defaults.resources]`; the values below are that table's own defaults.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `cpu` | number | `1` | CPUs. Greater than zero. |
| `memory` | size | `"2GiB"` | Memory. |
| `pids` | integer | `256` | Processes and threads. |
| `network` | `"allow"` or `"deny"` | `"allow"` | Whether the instance may open outbound connections. |

The testing-only `process` backend records these values and enforces none of
them.

## `[retention]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `versions_kept` | integer | `5` | How many versions of the space are kept for `openseat rollback`. At least 1. |
| `runs_kept` | integer | `50` | How many run records, with their logs, are kept: the runs of a job, or the migrations of a service. From 1 to 1000. |
| `outputs_kept` | integer | `5` | For a document: how many published outputs are kept. From 1 to 100. The output that is served and the one before it are always kept. |

## `[job]`

For scripts and documents only; see [jobs.md](./jobs.md). A service with a
`[job]` table is refused with `settings.invalid`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `run_timeout` | duration | `"1h"` | The longest a run may take. Greater than zero, and not more than the operator's `limits.run_timeout`. |
| `concurrency` | `"skip"`, `"queue"` or `"allow"` | `"skip"` | What happens to a request for a run while one is queued or running: refuse it, let it wait, or run both. |
| `retries` | integer | `0` | How often a run that failed or was lost is tried again. At most 10. |
| `schedule` | five cron fields | none | When the Hub starts a run by itself, such as `"0 7 * * 1-5"`. See [schedules.md](./schedules.md). |
| `timezone` | IANA zone name | `"UTC"` | The zone `schedule` is read in. Only with `schedule`. |
| `missed` | `"skip"` or `"run_once"` | `"skip"` | Whether the newest of the firings the Hub missed starts a run. Only with `schedule`. |

A service with `schedule`, `timezone` or `missed` is refused with
`schedule.not_job`. A schedule set with `openseat schedule` lasts until the
next deployment, which takes it from this table.

A job does not use `[capacity]` or `[session]`. `[launch] command` is
refused for a job. `[launch] env` and `[resources]` apply to its runs.

## `[params]`

Parameters of a job: values a run gets, each with a type and a default.
Each parameter is a table of its own under `[params]`:

```toml
[params.region]
type = "string"
default = "north"
choices = ["north", "south"]

[params.day]
type = "date"
default = 2026-11-28
```

| Key | Meaning |
| --- | --- |
| `type` | Required. `string`, `integer` (from -2147483647 to 2147483647), `number` (finite), `boolean` or `date`. |
| `default` | Required. Of the declared type. A `date` is a TOML local date or a string `YYYY-MM-DD`, of a year from 0001 to 9999. A `number` may be written as a TOML integer. |
| `choices` | Optional, for `string` and `integer` only: the only values allowed, from 1 to 100, with no value twice. The default must be one of them. |

*   A name is a letter, then letters, digits and `_`, at most 40
    characters. It is not a keyword of Python or a reserved word of R.
    Nor is it `n`, `y`, `yes`, `no`, `on`, `off`, `true` or `false`, in
    any letter case: R's YAML reader turns these into booleans, so a
    document would not get the name. Two names must differ in more than
    letter case.
*   At most 32 parameters. A string is at most 1024 bytes and holds no
    control character.
*   Every run gets the defaults. How the values reach it depends on the
    type; see [jobs.md](./jobs.md#parameters).
*   A service, or a job type that takes no parameters (`static`), with
    `[params]` fails in the `plan` phase with `params.invalid`. So does a
    table that breaks a rule above. The message names the parameter and
    never repeats the value. An unknown key in a parameter's table fails
    with `plan.invalid_project_file`.
*   The declarations belong to the version. A deployment whose project
    file has no `[params]` clears them. A bundle published through
    Connect's clients keeps those of the active version; see
    [jobs.md](./jobs.md#parameters).

## `[variants.<name>]`

Variants of a document: named sets of values of its parameters, each
rendered and published by itself at an address of its own.

```toml
[variants.apac]
params = { region = "APAC" }
schedule = "0 6 * * 1"
timezone = "Asia/Singapore"
```

| Key | Meaning | Default |
| --- | --- | --- |
| `params` | Values for some or all of the parameters of `[params]`. The others take their defaults. | none |
| `schedule`, `timezone`, `missed` | The variant's own schedule, as in `[job]`. | no schedule |

*   A name is a lower-case letter, then lower-case letters, digits and
    `-`, at most 40 characters, with no `--` and no `-` at the end.
*   Only a type that publishes output and takes parameters has variants.
    Any other type, a value that fails its parameter's check, or a
    parameter the version does not declare fails the `plan` phase with
    `variants.invalid`. The message never repeats a value.
*   A space has at most `limits.run_queue` − 1 variants, and never more
    than 32.
*   Variants are settings: they are stored with each version and kept by
    `keep_settings`, and only a deployment or a rollback changes them.
    Whoever may read the space's settings sees their values. Never put a
    secret in a variant.

See [reports.md](./reports.md) for how variants are rendered, served at
`<address>/.openseat/variants/<name>/`, scheduled and mailed.

## `[backend]`

Where the space runs, on a Hub with several backends (stage 4). Read at
the space's first deployment only.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | text | the default backend | A backend of the Hub's `[[backends]]`. `openseat admin backends` lists them. |
| `image` | text | the first image that fits | An image of the backend, by its `[[images]]` name. It has no effect on a backend without images; the deployment log says so. |

The first deployment records the backend; it stays the space's backend.
A later deployment that names another backend fails with `409`
`backend.mismatch` in its plan phase. Leave `name` out, or name the
space's backend, to deploy again. A first deployment fails with `400`
`backend.unknown` when the name is not configured, `409` `backend.closed`
when the backend takes no new space, and `403` `backend.not_allowed` when
its `publishers` do not admit you. The space is deployed nowhere else.

On a backend with images (the `podman` kind), every deployment chooses
an image. With `image`, it is that one. Without it, it is the first
usable image, in the order of the Hub's `[[images]]`, with an interpreter
for your lockfile's Python (or R) version; `[runtime] python` wins over
the lockfile. The deployment fails in its plan phase with `400`
`backend.image_unknown` when no image has the name, `409`
`backend.image_unusable` when the image failed its self-test, `503`
`backend.image_missing` when the image is not on the host, and
`restore.interpreter_unavailable` when no image has the interpreter. The
version shows the image's name and id.

If the space follows a branch and someone moves it to another backend,
a project file that still names the old backend fails each push with
`backend.mismatch`. Change `[backend] name` in the branch, or remove it.

## `[compat]`

For content moved from another program (stage 3b), stored with the
space's settings.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `connect_identity` | boolean | `false` | Each request of a signed-in viewer carries `RStudio-Connect-Credentials: {"user": "<name>", "groups": [...]}`, and the same value in `Shiny-Server-Credentials` (Shiny for R's `session$user`), as Posit Connect sends them, besides the Hub's own identity headers and only where those are sent (`identity = "header"`); an anonymous viewer's carries none. A client's own headers of those names are always removed. A bundle published through Connect's clients has it on. |

## `[access]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `visibility` | `"private"`, `"all_users"` or `"public"` | unset | Who may open the space. Applied only when the deployment creates the space. A space created without it is private. |

Opening a private space, or closing an open one, needs what the same change
needs under Access: the account that deploys must hold everything the
`viewer` role holds in the space. Otherwise the deployment goes on, the space
keeps its visibility, and the deployment's log says so.

Later changes are made with `openseat access visibility`, not by deploying
again. `public` is refused on a Hub that uses the `process` backend.
Whether the project file's `visibility = "public"` is refused the same way
at the first deployment was not tried.

## Changing settings without deploying

`openseat settings set` and `openseat settings unset` change the settings of
`[capacity]`, `[session]`, `[launch]`, `[resources]`, `[retention]` and
`[job]`, and the title, on a deployed space. The key is written
`<table>.<key>`. `job.schedule`, `job.timezone` and `job.missed` are not
among them: they are refused with `settings.invalid`, and kept as they are
by any other change. Set a schedule with `openseat schedule` (see
[schedules.md](./schedules.md)).

```bash
openseat settings set capacity.max_instances=5 resources.memory=2GiB
```

If the change affects how an instance is started, the Hub starts an instance
with the new settings first. If that instance does not become ready, the
change fails with `settings.new_spec_not_ready` and the old instances keep
serving.

The next `openseat deploy` applies the project file again.
`openseat deploy --keep-settings` deploys the new version with the space's
settings as they are, and leaves out the project file's tables of space
settings. On a space without an active version there is nothing to keep,
and the project file's settings are taken. `[compat]` is kept too, except
at a deployment from a foreign bundle (a Connect client's publish), which
takes `[compat]` from the project file it generates.
