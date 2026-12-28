# Reports with variants

A document with parameters can be rendered once for each of several sets
of values. Each set is a **variant**: a name, values, and its own
address, schedule and mail. A sales report with a `region` parameter is
one space with one variant per region.

Variants need parameters; see [project-file.md](./project-file.md#params)
for `[params]` and [jobs.md](./jobs.md#parameters) for how a run gets the
values.

## Declaring variants

Variants are declared in the project file, and only there:

```toml
[params.region]
type = "string"
default = "EMEA"
choices = ["EMEA", "APAC", "AMER"]

[params.year]
type = "integer"
default = 2026

[variants.apac]
params = { region = "APAC" }
schedule = "0 6 * * 1"
timezone = "Asia/Singapore"

[variants.amer]
params = { region = "AMER", year = 2025 }
```

| Key of `[variants.<name>]` | Meaning | Default |
| --- | --- | --- |
| The name | A lower-case letter, then lower-case letters, digits and `-`; at most 40 characters; no `--` and no `-` at the end. It becomes part of an address. | |
| `params` | Values for some or all of the parameters. The others take their defaults. | none |
| `schedule`, `timezone`, `missed` | The variant's own schedule, as in `[job]`; see [schedules.md](./schedules.md). | no schedule |

*   Only a type that publishes output and takes parameters has variants:
    `quarto` and `rmarkdown` among the built-in types. Any other type with
    `[variants]` fails in the `plan` phase with `variants.invalid`.
*   A value is checked like a run's value against its parameter. A value
    that does not fit, or a parameter the version does not declare, fails
    the deployment with `variants.invalid`. The message names the variant
    and the parameter, never the value. So a deployment that renames a
    parameter and forgets a variant that sets it fails, and changes
    nothing.
*   A space has at most `limits.run_queue` − 1 variants, and never more
    than 32: nine with the default queue of 10, none with a queue of 0 or
    1. If the operator lowers the limit, a space with more variants keeps
    them and they are still rendered, but a deployment or rollback that
    adds one fails with `variants.invalid`.
*   Variants are settings of the space. They are stored with each
    version, restored by a rollback and kept by `keep_settings`. A
    rollback that keeps the settings is refused with `variants.invalid`
    when the kept variants do not fit the version's parameters.
    `openseat settings set` and `PATCH /spaces/{name}` cannot change them
    (`settings.invalid`).
*   A deployment or rollback that adds, changes or removes a variant
    prints it in its log and records the event `variants.changed` with
    the names added, changed and removed. A variant is changed when its
    own settings or its complete values change, so a new default of a
    parameter changes every variant that does not set it.

**Values are not secret.** A variant's values are settings: whoever may
read the space's settings sees them, its viewers too. Never put a secret
in a variant.

## The default rendering

The space's own rendering, with every parameter at its default, is the
**default**. It is rendered by each deployment, as before, and keeps
`[job]`'s schedule and the space's mail settings. Variants do not change
it.

## Rendering a variant

A variant is rendered by:

*   a run asked for by name: `openseat run sales-report --variant apac`,
    or `POST /api/v1/spaces/{name}/runs` with `{"variant": "apac"}`;
*   a firing of the variant's schedule;
*   the refresh at each activation (below).

The run records the variant and its complete values, given and
defaulted (`openseat runs show`). It gets `OPENSEAT_VARIANT` with the
variant's name, and the values as every run of the type gets them.
Asking for a run of a variant needs what any run needs: the
`collaborator` role and a token with the `run` scope. `variant` and
`params` in one request are refused with `params.invalid`; a name the
settings do not have with `variants.unknown`.

`[job] concurrency` applies to each variant on its own, the default
counting as one: with `skip`, a request is refused only while a run of
the same variant is queued or running. `limits.runs_per_space` and
`limits.run_queue` apply to the space, across its variants. Since a space
has fewer variants than its queue has places, one run of each variant and
of the default always has a place, unless retries or `queue` runs fill it.

### The refresh at activation

When a deployment, a rollback or a followed deployment makes a version
active, the Hub queues one run of each variant, with the trigger
`refresh`, in the same step. A run of an earlier version can never
publish, so without it a variant would show an old rendering for good.

*   Refresh runs wait for `limits.runs_per_space` and the server's slots
    like other runs, but `concurrency` and a full queue do not refuse
    them.
*   They send no mail. A failure is in the run's record and its event.
*   They are not retried. A failed refresh leaves the variant's earlier
    output, if it still fits its values, until the next run.
*   The same step cancels the refresh runs of earlier versions that have
    not started.

A space with many variants starts that many renderings at each
deployment.

## What a variant shows

A variant shows only output rendered with its present complete values.
Its output is published when a run of it succeeds, and only if the run's
version is still the active one, no later run of the variant has
published, the run was not cancelled, and the variant is in the settings
with the values the run used.

When a deployment or rollback changes a variant's complete values (its
own, or a default it takes), the variant shows the "no output yet" page
until a run with the new values publishes. A name never shows a
rendering of other values. The refresh at that activation renders it.

A variant keeps its two newest outputs. The default keeps its
`outputs_kept` newest. Each is counted apart, and each is at most
`limits.output_size`. What a space's outputs may use on disk is more than
`(outputs_kept + 2 × variants) × limits.output_size`:

*   The output served and the one before it are always kept, also when
    newer outputs were stored but not published.
*   An output beyond the kept count goes only once it has been out of
    service for ten minutes, for requests that still read it. An output
    that was stored but never published stays until the next pruning,
    which follows each run and the Hub's periodic sweep.
*   A removed variant's outputs are kept as a variant's are, for seven
    days: its two newest, and the one it served and the one before. A space
    keeps those of at most 32 removed variants; when more are removed,
    those removed longest ago are purged first. These outputs are not
    listed: `openseat runs outputs` and the API show none of them.

So, between runs, a space with `variants` variants uses at most
`(outputs_kept + 2 + 4 × (variants + 32)) × limits.output_size`, plus
what its runs of the last ten minutes stored.

### A variant that is removed

A deployment whose project file no longer has a variant removes it. Its
address answers `404` at once, and its schedule's row is deleted. Its
outputs and its mail settings are kept for seven days, in case the
deployment was from a stale checkout or is rolled back:

*   If a deployment or rollback within the seven days brings back a
    variant of that name with the same complete values, it gets its kept
    output and mail settings back. Its schedule starts afresh, not paused.
*   If it comes back with other values, both are deleted when it
    returns, and it starts with no output and no mail settings of its own.
*   After seven days both are deleted.

Each deletion records the event `variants.purged`.

## Addresses

A variant is served at

```text
<the space's address>/.openseat/variants/<name>/
```

under each of the space's addresses: its generated address, an alias, a
custom domain, and in `same-origin` and `host` mode under the space's path
prefix. `openseat variants` and the API show it under the primary address.

*   The same access rules as the space apply, checked first: public
    spaces, viewers, tokens in `Authorization` or `X-OpenSeat-Auth`, and
    the browser's sign-in. Whoever may not open the space gets the same
    refusal at a variant's address as at the space's, and learns nothing
    about its variants.
*   The address without its final `/` redirects to it.
*   A variant without output yet, or whose values changed since its
    output, shows the "no output yet" page (`404`).
*   A name that is not a variant of the space, a variant that was
    removed, and every name on a service, are `404`. A path under
    `/.openseat/` is never passed to an application. Nor is one whose
    first segment means `.openseat` once decoded once or twice, cut at
    `;`, or with an overlong UTF-8 form undone, such as `/%2Eopenseat/`,
    `/%252eopenseat/` or `/.openseat;x/`.
*   In every mode, a path with a dot segment (`.` or `..`, also
    percent-encoded once or twice) or a backslash (also `%5C`) is refused
    with `400` before anything else, so `/x/../.openseat/` never reaches
    an application either. An encoded `/` (`%2F`) is refused only in
    `host` mode.
*   Files are served from the variant's own output only, as for the
    default: no directory listing, no link followed, no path outside the
    output. Each answer has the headers of the default's files, and an
    `ETag` of its own output, so one variant's page is never taken for
    another's.

### Links in a page

A page that refers to its files with relative addresses, such as
`site_libs/quarto.js`, finds them in the variant's output. Quarto and R
Markdown write relative addresses by default.

A page that refers to its files with addresses that begin with `/` loads
them from the root of the space's address: the default rendering's files,
not the variant's. Under a path prefix it loads them from the host's root,
where they are not. The Hub does not rewrite pages. Keep addresses
relative.

## Schedules

A variant's schedule is a schedule like the space's (see
[schedules.md](./schedules.md)), with its own mark and its own pause,
the same rule for missed firings, and events that carry the variant's
name.

```bash
openseat schedule -s sales-report --variant apac           # show it
openseat schedule -s sales-report --variant apac --pause
openseat schedule -s sales-report --variant apac --resume
```

It is set in the project file only. `PUT` or `DELETE
/spaces/{name}/schedule` with `?variant=` are refused with
`request.invalid`; `GET`, `pause` and `resume` take `?variant=<name>`.
A firing that finds a run of the same variant going, with
`concurrency = "skip"`, or the space's queue full, is refused with
`schedule.firing_refused` and not made up.

When any schedule of the space changes, the firings per day of all its
schedules, the default's and the variants' together, must be within
`limits.schedule_firings_per_day`; otherwise the change fails with
`schedule.too_frequent`. A space left over a lowered limit gets under it
in one step.

## Mail

Each variant has mail settings of its own, set by the space's owner (in a
[galaxy's space](./mail.md#a-space-of-a-galaxy), by an `owner` or `admin` of
the galaxy):

A variant's own settings replace the default's for both lists. Name the
failure mail too, or the variant's failures go to nobody:

```bash
openseat mail sales-report --variant apac --on-success apac-sales@example.com --on-failure owner
```

*   A variant without settings of its own mails its failures to the
    default's `on_failure` list, and sends nothing when a run succeeds.
    Readers of the default report are not sent other regions' reports.
*   A variant with settings of its own mails those lists only: with an
    empty `on_failure`, its failures go to nobody. `openseat mail
    --variant` says whether a variant has settings of its own.
*   Through the API, a change of a variant's settings sends `If-Match`
    with the variant's name and revision, `apac:1`.
*   A mail about a variant's run names the space and the variant in its
    subject (`sales-report, variant apac: run succeeded`) and body, and
    links to the variant's address. It never holds a value.
*   The limits of mail are the space's, shared by the default and its
    variants. A space with many variants that fail at once can reach
    them.

See [mail.md](./mail.md).

## The owner's approval

Variants are part of the settings the owner's approval covers (see
[hub-socket.md](./hub-socket.md)). On a space with an integration
attached as `owner`:

*   A deployment by a collaborator that adds or changes a variant leaves
    the settings unapproved: the next run's request for the owner's token
    is refused with `integration.owner_approval_needed` until the owner
    approves.
*   So does an owner's deployment that keeps the settings
    (`keep_settings`) after a collaborator added a variant: it approves
    the version alone.
*   A run of a variant gives no values of its own: its values are in the
    approved settings, so it is not marked like a run with values.

A space that a [galaxy](./galaxies.md) owns has no owner's approval, because no
integration is attached to it as `owner`. Whoever may deploy there changes its
variants, and there is nothing to approve.

## Listing

```text
$ openseat variants sales-report
NAME  SCHEDULE                    SHOWS                  ADDRESS
amer  -                           no output yet          https://sales-report.apps.example.com/.openseat/variants/amer/
apac  0 6 * * 1 (Asia/Singapore)  version 14, run 0193…  https://sales-report.apps.example.com/.openseat/variants/apac/
```

`--values` also prints each variant's complete values. `openseat runs`
shows the variant of each run, and `openseat runs outputs --variant apac`
the outputs of one variant.

| Request | Role and scope | Answer |
| --- | --- | --- |
| `GET /api/v1/spaces/{name}/variants` | `viewer`, `read` | `200` with a list, `[]` for none |
| `POST /api/v1/spaces/{name}/runs` with `{"variant": "<name>"}` | `collaborator`, `run` | `202` with the run; `400` `params.invalid`; `404` `variants.unknown` |
| `GET /api/v1/spaces/{name}/outputs?variant=<name>` | `collaborator`, `read` | `200` with the outputs of that variant (`variant=` alone: the default's); `404` `variants.unknown` |
| `GET /api/v1/spaces/{name}/schedule?variant=<name>` | `collaborator`, `read` | `200` with the variant's schedule; `404` `schedule.not_set` or `variants.unknown` |
| `POST .../schedule/pause?variant=<name>`, `.../resume?variant=<name>` | `collaborator`, `deploy` | as `GET` |
| `PUT`, `DELETE .../schedule?variant=<name>` | | `400` `request.invalid` |
| `GET /api/v1/spaces/{name}/mail?variant=<name>` | `collaborator`, `read` | `200` with the variant's own settings, empty with revision `0` when it has none; `404` `variants.unknown` |
| `PUT /api/v1/spaces/{name}/mail?variant=<name>` | owner, `deploy` | as `PUT .../mail`, with the revision of the variant's own settings |

Without `?variant=`, `GET .../outputs` lists the outputs of the default
and of every variant in the settings, each with its `variant` (`null`
for the default), and `current` says whether the default or its variant
serves it. The outputs kept for a variant that was removed are not
listed, and `?variant=` with its name is `404` `variants.unknown`, until
the variant comes back.

```json
{ "name": "apac", "params": { "region": "APAC", "year": 2026 },
  "schedule": { "schedule": "0 6 * * 1", "timezone": "Asia/Singapore", "state": "active" },
  "address": "https://sales-report.apps.example.com/.openseat/variants/apac/",
  "output": { "run_id": "0193...", "version": 14, "published_at": "2026-11-30T22:00:04.000Z" } }
```

`params` holds the complete values for the active version. `schedule` is
`null` without one; `output` is `null` until a run with the variant's
present values has published, and says which version rendered what is
shown. A run in the API has `variant`, `null` for the default, and the
trigger `refresh` for the runs of an activation.

`openseat status` and `GET /spaces/{name}` describe the default
rendering: its state, its output and its last run. A run of a variant
does not show there; it shows in `openseat runs` and `openseat variants`.

## Documents published from Connect

A bundle published with Connect's clients has no `[params]` or
`[variants]`. It keeps the declarations of the active version and, with
the kept settings, the variants. Declare both with the Hub's CLI. See
[from-connect.md](./from-connect.md).

## What was tested

*   `crates/openseat-proxy/tests/variants.rs`: the address, the redirect,
    the "no output yet" page, names that are not variants, paths that
    would leave the output, access first with the space's rules, public
    spaces, a service with a running instance, a path prefix and `host`
    mode.
*   `crates/openseat-deploy/tests/variants.rs`: the checks, the
    publishing rule and `concurrency` per variant.
*   `crates/openseat-deploy/tests/variants_status.rs`: the space's status
    of the default only, and a Connect republish that keeps a variant.
*   `crates/openseat-hub/tests/e2e_variants.rs`: a variant rendered with
    the CLI and served beside the default by the `openseat-hub` binary,
    in `subdomain` and in `host` mode; the refresh at activation; the
    "no output yet" page after a change of values whose refresh failed;
    the same refusal at both addresses for a user without access; hostile
    values given as a variant's values; a variant removed by a
    deployment; the schedule and mail of a variant with the roles, scopes
    and `If-Match` of the default's.
*   `crates/openseat-hub/tests/integrations.rs`: the owner's token after
    a collaborator's variant.
