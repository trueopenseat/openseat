# Command reference

Two programs: `openseat`, the client that publishers and administrators use,
and `openseat-hub`, the server with the operator's commands.

The text here follows the `--help` output of the binaries. Run any command
with `--help` to see it.

## `openseat`

### Options of every command

| Option | Meaning |
| --- | --- |
| `--json` | Print the result as JSON, in the shapes of the API. |
| `--server <URL>` | The server address. Overrides the profile and `OPENSEAT_SERVER`. |
| `--profile <NAME>` | The profile to use. Overrides `OPENSEAT_PROFILE`. |
| `-h`, `--help` | Print help. |
| `-V`, `--version` | Print the version. On `openseat` itself only. |

Most commands about one space take `-s`, `--space <NAME>`. Without it the
space is the one named in `openseat.toml` in the current directory.

### Server, token and profiles

The client keeps a server address and a token for each named profile in
`config.toml` in the user's configuration directory. On Linux that is
`~/.config/openseat/`, or `$XDG_CONFIG_HOME/openseat/`. The file holds
tokens. The client refuses to read it if other users can read it.

| Variable | Meaning |
| --- | --- |
| `OPENSEAT_SERVER` | The server address. |
| `OPENSEAT_TOKEN` | A token. With `OPENSEAT_SERVER` also set, the configuration file is not read. This is the way for CI. |
| `OPENSEAT_PROFILE` | The profile to use. The default profile is `default`. |
| `OPENSEAT_CONFIG_DIR` | The directory of `config.toml`, instead of the platform's place. |

### Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success. |
| 1 | The server refused or the operation failed, for example a failed deployment. |
| 2 | The command line or a local file is wrong. |
| 3 | Not signed in, or not allowed: every `auth.*` error. |
| 4 | The server cannot be reached. |

An error is printed with its code, such as `plan.lockfile_missing`. See
[troubleshooting.md](./troubleshooting.md).

### `openseat login`

Sign in and store a token.

```bash
openseat login --server https://hub.example.com
```

When the server has a sign-in provider, the command prints the address of a
page and a code. Open the page in a browser, sign in there, type the code
and approve. The command waits until you approve or deny, or until the code
expires after 10 minutes. It does not open a browser itself. If you deny,
it fails and names `access_denied`.

Without `--admin` or `--fresh`, the approval page asks you to type your
password again, or accepts a browser session that is at most five minutes
old. With an older session, an account that has a password the Hub can
check is asked for it. Only an account without one is told to sign out and
sign in again, with a button; the page keeps the code in a short cookie of
its own, not in the address, and shows it again after you sign in.

When the server has no provider, or with `--password`, `--password-stdin`
or `--provider`, the command asks for a user name and password instead.

| Option | Meaning |
| --- | --- |
| `-u`, `--username <USERNAME>` | The user name, for sign-in with a password. Asked for when absent. |
| `--password` | Sign in with a user name and password even where the server offers sign-in through the browser. For local accounts, or with `--provider` for host accounts. |
| `--provider <ID>` | The id of the server's provider of type `pam`: the user name and password are those of an account of the Hub's host ([sign-in.md](./sign-in.md#host-accounts)). The password is read from the terminal without echo, or with `--password-stdin` from standard input; never from the command line or the environment. |
| `--password-stdin` | Read the password from the first line of standard input instead of asking. If the account has a one-time password, the second line is the new password. Needs `--username`. |
| `--admin` | Ask for the admin scope as well. For accounts that hold a server permission other than `server.spaces.create`. Needed for `openseat admin`. Through the browser, the page asks you to type your password again or to sign in again at the provider; a recent browser session is not enough. The provider must have `fresh_sign_in = true` set by the operator. |
| `--fresh` | Prove who you are again, for an action that needs a sign-in within the last 15 minutes (`auth.recent_signin_required`). Through the browser, the page asks you to type your password again or to sign in again at the provider (which needs `fresh_sign_in = true` on the provider). A sign-in with a password is always recent. |
| `--label <LABEL>` | What the token is for, shown in the list of tokens and on the approval page. |

An account with a one-time password must set a new one of at least 12
characters at its first sign-in. The stored token expires after 30 days and
has the scopes `read`, `deploy` and `run`.

Approve a code only when you started `openseat login` yourself. See
[sign-in.md](./sign-in.md#the-risk-that-remains).

### `openseat logout`

Delete the stored token and revoke it on the server.

### `openseat whoami`

Show the account and the server in use.

### `openseat init`

Write `openseat.toml` for a project directory.

```bash
openseat init
```

| Argument or option | Meaning |
| --- | --- |
| `[DIR]` | The project directory. Default `.`. |
| `--type <NAME>` | The content type. It is written without asking the server. |
| `--name <NAME>` | The space's name. By default the directory's name, in lower case with other characters as hyphens. |
| `--title <TITLE>` | The space's title. |
| `--force` | Replace an existing `openseat.toml`. |
| `-y`, `--yes` | Answer yes to the offer to produce a lockfile with uv. |

Without `--type`, the client sends the server the list of files and the text
of a few small files, and the server answers which content types fit. This
needs a sign-in. If several types fit equally well the client asks which one.

`init` also reads the files of other tools. See
[from-connect.md](./from-connect.md#what-openseat-init-reads).

If the directory has a `requirements.txt` and no `uv.lock` or `pylock.toml`,
`init` offers to run uv to write `pylock.toml`. Without uv on the machine it
prints the command to run.

A Rust project is recognised by its `Cargo.toml` and those of the members of
its workspace: `rust` is offered where one names a web framework, else
`script-rust`. `init` says which toolchain `rust-toolchain.toml` names, and
warns when there is no `Cargo.lock` or an ignore rule leaves it out.

For the type `elixir` it also prints the lines that let the application listen
on the socket the Hub names, with the names of the project's application and
endpoint if `config/config.exs` shows them. It prints nothing when
`config/runtime.exs` names `"OPENSEAT_SOCKET"` already. In an older project
without that file, `config/releases.exs` takes its place. `init` does not
change these files: add the lines yourself. With `--json` the lines are in the
field `socket_lines`, and what is said of them, such as which names are
examples, in `socket_note`. For a project with SQLite (`ecto_sqlite3` in
`mix.lock`) whose settings read `DATABASE_PATH` and do not name
`OPENSEAT_DATA_DIR`, it prints in the same way the lines that put the
database's file into the space's data directory: `database_lines` and
`database_note`. See
[content-types.md](./content-types.md#elixir).

### `openseat deploy`

Bundle the project, upload it, deploy it, and follow the deployment to its
end.

```bash
openseat deploy
openseat deploy --galaxy analytics
```

| Argument or option | Meaning |
| --- | --- |
| `[DIR]` | The project directory. Default `.`. |
| `--wait` | Queue behind a deployment in progress instead of being refused with `deploy.in_progress`. The Hub waits for about as long as one deployment may take (40 minutes with the default limits, more when the builds' time limits are longer), then refuses with that code. Without any answer the command gives up after two hours, and says how to go on. |
| `--detach` | Start the deployment and return without following it. |
| `--follow <ID>` | Follow a deployment that was started before, by its id. |
| `--cancel <ID>` | Cancel a deployment, by its id, and return. Not with the other options. |
| `-o`, `--output <FILE>` | Write the bundle to a file and stop. Nothing is sent. |
| `--keep-settings` | Keep the space's settings as they are; only the version changes, and the project file's settings are not used. An owner's deployment with it approves the version only, not the settings (see [hub-socket.md](./hub-socket.md)). Not with `--from-source` or `--output`. |
| `--clean-build` | Build without anything that earlier Rust builds of the space compiled. What they left stays for the next deployment without the option; [`openseat cache clear`](#openseat-cache) removes it. Without a cache (see [`[cache]`](./configuration.md#cache)) it changes nothing. |
| `--galaxy <GALAXY>` | Make the space in this [galaxy](./galaxies.md) if it does not exist yet; needs `galaxy.spaces.create` there. A space that exists elsewhere is refused with exit code 2 before anything is uploaded; [`openseat spaces move`](#openseat-spaces) moves it. Not with `--from-source`, `--follow` or `--output`. |
| `--from-source` | Deploy the space's Git source instead of the directory; see `openseat source` below and [deploy-from-git.md](./deploy-from-git.md). With `--space`, `--accept-source`, `--expect-integration`, `--expect-repository`, `--expect-ref`, `--expect-path`. |

The first deployment creates the space. The phases are `upload`, `plan`,
`restore`, `start` and `activate`. If a deployment fails, the version that
was active stays active and the space keeps serving what it served. A
version that has a command to run before it starts, such as an Elixir
project's migration, has the phase `migrate` before `start`, shown as
`migrate   ...     (migrating the database)`.

Ctrl-C stops the following, not the deployment: the message says how to
follow it again and how to cancel it.

`openseat deploy --cancel <ID>` stops a deployment until its new version is
being activated, as the dashboard does on the deployment's own screen. It
needs `space.deploy`, asks nothing, and does not wait: a deployment that the
command calls "being stopped" is `cancelled` when the step under way has
ended. If it is too late, or the deployment has ended already, the command
says so and changes nothing. It ends with exit code 0 in each of these
cases; for a script, `--json` prints the deployment with its `state`. A
migration that was cancelled may have changed the database in part, and the
Hub does not undo that.

A Hub newer than this `openseat` may use a state, a phase or an error code
that this one does not know. It is shown by its name, and the command goes
on. A deployment that ends in a state this `openseat` does not know ends the
command with exit code 1.

For a document the `start` phase is the render: its log is printed, and a
render that fails makes the deployment fail with the run's reason, such as
`run.failed`. A script is not run by its deployment; start it with
`openseat run`.

The bundle holds the files of the directory, except:

*   what `.gitignore` and `.openseatignore` name; `.openseatignore` has the
    syntax of `.gitignore`;
*   the directories `.git`, `.venv`, `__pycache__` and `.Rproj.user`, and
    any Python virtual environment;
*   `renv/library` and `renv/staging`;
*   for the types `rust` and `script-rust`, `target/` at the top beside a
    `Cargo.toml`, whatever `.openseatignore` says;
*   for the type `elixir`, `deps/`, `_build/` and `.elixir_ls/` at the top and
    `erl_crash.dump` in any directory, whatever `.openseatignore` says;
*   files larger than 100 MiB;
*   files whose names say that they hold secrets, such as `.env`, `.netrc` and
    `id_ed25519`.

The program that `[runtime] binary` of a Rust project names is sent even if it
is in `target/`, named by an ignore file or larger than 100 MiB; the server
judges its size. A project that is to be built and has no `Cargo.lock` in its
bundle gets a warning before the upload.

### `openseat run`

Ask for a run of a script or a document. See [jobs.md](./jobs.md).

```bash
openseat run --follow
```

| Argument or option | Meaning |
| --- | --- |
| `[SPACE]` | The space. Default: the one of `openseat.toml` in the current directory. |
| `-f`, `--follow` | Print what the run writes until it ends. |
| `--wait` | Wait until the run ends, without its log. |
| `--param NAME=VALUE` | A value for one of the space's parameters; repeat it for more. The first `=` separates the name from the value. Parameters left out take their defaults. Scripts only. |
| `--variant <NAME>` | Render one of a document's variants, with the values of its `[variants.<name>]`. Not with `--param`. See [reports.md](./reports.md). |

Values are stored with the run and visible to the space's collaborators and owners; a viewer reads the run without them.
Never pass a secret. A value is sent as text and checked by the Hub
against the declarations (`openseat params`). A value that does not fit
is refused with `params.invalid`, which names the parameter, never the
value. On a document, `--param` is refused with `params.use_variant`. On
a space with an integration attached as `owner`, only the owner may give
values (`params.owner_only`). A run with values given by anyone else
than the space's current owner never gets the owner's token, nor do its
retries.

Without an option the command returns as soon as the run is accepted and
prints its id. With `--follow` or `--wait` it exits with 0 when the run
succeeded, with the program's exit code when the run failed with one, and
with 1 for every other end. A connection that breaks is taken up again
where it stopped. Ctrl-C stops the following, not the run.

A request is refused with `run.already_active` or `run.queue_full`
according to the space's `[job] concurrency`, which applies to each
variant on its own. A name the space's settings do not have is refused
with `variants.unknown`. A name that cannot be a variant's is refused
before anything is sent. With `--variant` the command first asks whether
the Hub knows variants: a Hub older than variants would render, publish
and mail the default instead, so against one the command fails and asks
for no run. Should a Hub still answer with a run of the default, the
command fails and names that run.

### `openseat variants`

List the variants of a document: name, schedule, what each shows and
its address. See [reports.md](./reports.md).

```text
$ openseat variants sales-report
NAME  SCHEDULE                    SHOWS                  ADDRESS
amer  -                           no output yet          https://sales-report.apps.example.com/.openseat/variants/amer/
apac  0 6 * * 1 (Asia/Singapore)  version 14, run 0193…  https://sales-report.apps.example.com/.openseat/variants/apac/
```

| Argument or option | Meaning |
| --- | --- |
| `[SPACE]` | The space. Default: the one of `openseat.toml` in the current directory. |
| `--values` | Also print each variant's complete values, given and defaulted. |

Needs `space.open`, which every space role holds. A variant's values are visible to whoever may
read the space's settings.

### `openseat params`

Show the parameters a script or a document declares in `[params]` of the
active version: name, type, default and choices.

```text
$ openseat params sales-report
NAME     TYPE     DEFAULT  CHOICES
region   string   EMEA     EMEA, APAC, AMER
year     integer  2026
```

| Argument or option | Meaning |
| --- | --- |
| `[SPACE]` | The space. Default: the one of `openseat.toml` in the current directory. |

Needs `space.settings.read`, which the seeded role `collaborator` holds.

### `openseat runs`

List the runs of a space, newest first, or act on one run.

| Command | Meaning |
| --- | --- |
| `openseat runs [SPACE]` | List runs, with the variant of each. `-n`, `--limit <N>` sets how many. |
| `openseat runs show <ID>` | One run: state, version, trigger, attempt, its parameters' values (shown to who holds `space.outputs.read`), exit code, reason, times, and the firing time of a run its schedule started. |
| `openseat runs log <ID>` | What the run wrote. With `-f`, `--follow`: until it ends, and exit as `run --follow` does. |
| `openseat runs cancel <ID>` | End a queued or running run. A run that has ended stays as it is. It needs `space.runs.start`; the run of a deployment or a rollback needs `space.deploy`. A migration (trigger `database migration`) is a step of its deployment, which does not go on without it, and may have changed the database in part. |
| `openseat runs outputs [SPACE]` | The outputs a document space keeps, of the default and of each variant, and which one each serves. `--variant <NAME>`: one variant's only. |

### `openseat schedule`

Show, set, clear, pause or resume the schedule of a script or a document.
See [schedules.md](./schedules.md).

```bash
openseat schedule "0 7 * * 1-5" --timezone Europe/Warsaw
```

| Argument or option | Meaning |
| --- | --- |
| `[FIELDS]` | Five cron fields. Without them and without the options below, the schedule is shown. |
| `-s`, `--space <NAME>` | The space. |
| `--timezone <ZONE>` | The IANA zone of the fields. Default: `UTC`. |
| `--missed <skip\|run_once>` | What happens to missed firings. Default: `skip`. |
| `--clear` | Remove the schedule. |
| `--pause` | Stop firing until `--resume`. Firings while paused are not made up. |
| `--resume` | Fire again from the next firing time. |
| `--variant <NAME>` | A variant's schedule: shown, paused or resumed. It is set in the project file only, so not with fields or `--clear`. |

It shows the fields, the zone, `missed`, the state (`active`, `paused` or
`waiting`), the next five firing times and the last firing that started a
run. A schedule set or cleared with the command lasts until the next
deployment, which takes it from the project file; the command says so.
Against a Hub older than this CLI it says that the Hub does not know
schedules.

### `openseat mail`

Show or set whom the runs of a script or a document are mailed to. Setting
them needs `space.notifications.manage`, which the space's owner holds. See [mail.md](./mail.md).

```bash
openseat mail sales-report --on-success viewers,finance@example.com --on-failure owner
```

| Argument or option | Meaning |
| --- | --- |
| `[SPACE]` | The space; by default the one of `openseat.toml` in this directory. |
| `--on-success <LIST>` | Whom a run that succeeded is mailed to: entries separated by commas, each `owner`, `collaborators`, `viewers` or an address. An empty list mails nobody. |
| `--on-failure <LIST>` | Whom a run that failed, timed out or was lost is mailed to. |
| `--clear` | Mail nobody about the space's runs. |
| `--variant <NAME>` | A variant's own settings. The command says whether the variant has settings of its own. Without them it mails its failures to the space's `on_failure` list and its successes to nobody; with them only its own lists count. |

Without options it shows both lists and who set them. A list not given
keeps what it was.

### `openseat notify`

Show, set, rotate the secret of, test or clear the notification of a space:
a call to an address of the owner's when a run or a deployment ends. Changing
it needs `space.notifications.manage`, which the space's owner holds. See [notifications.md](./notifications.md).

```bash
openseat notify -s nightly-load --url https://alerts.example.com/hooks/abc --on failure
```

| Option | Meaning |
| --- | --- |
| `-s`, `--space <NAME>` | The space; by default the one of `openseat.toml` in this directory. |
| `--url <URL>` | The address to call: `https`, a host name. A new address makes a new signing secret, printed once. |
| `--on <failure\|always>` | When to call. Default `failure`. Goes with `--url`. |
| `--rotate-secret` | Make a new signing secret and print it once. |
| `--test` | Queue one call of the kind `test`. |
| `--clear` | Remove the notification and what waits to be sent. |

Without options it shows the host (never the address), `on`, who set it, the
last outcome and the counts of calls given up and dropped. With `--json` the
secret is a field of the output.

### `openseat account`

| Command | Meaning |
| --- | --- |
| `account mail off` | The Hub sends you no mail at all. |
| `account mail on` | The Hub mails you again about the runs whose lists name you. |

### `openseat status`

Show a space and its instances. For a job it shows the state (`not
deployed`, `no output`, `ready` or `running`), the output that is served,
its schedule with the next firing, and the last run instead. A space made
for another program's client shows its external name and number, and a
space without a type says so.

| Option | Meaning |
| --- | --- |
| `-s`, `--space <NAME>` | The space. |
| `--all` | List every space you may see. |

It also shows the backend the space is on, on a Hub of stage 4, and says
so when that backend is no longer in the server's configuration.

For a version without an interpreter it shows where the program came from,
to who may list the versions: `program:  built, Rust 1.97.0` when the Hub
built it, or `program:  uploaded, sha256 0123456789ab…, 6.2 MiB` when its
publisher brought it. For an Elixir release it shows both versions it was
built with, `program:  built, Elixir 1.18.4, Erlang/OTP 27.3.4`; that of
Erlang/OTP is missing for a version deployed before the Hub kept it. With `--json` it is in `program`, with the whole hash.
That key is always there. `null` means none, or not known: the version runs
with an interpreter, nothing is deployed, you may not list the versions,
they could not be read (a warning on standard error says so), no Hub checked
the uploaded program, or the Hub is older than this field.

### `openseat logs`

Print what a space's instances wrote.

| Option | Meaning |
| --- | --- |
| `-s`, `--space <NAME>` | The space. |
| `-f`, `--follow` | Keep printing new lines until interrupted. |
| `--instance <ID>` | Only this instance. |
| `--since <TIME>` | Only lines written at or after this time, like `2026-01-31T12:00:00Z`. |
| `-n`, `--limit <LIMIT>` | The newest lines, at most this many. Default 50, at most 200. |

### `openseat events`

Print what happened to a space: deployments, instance starts and crashes
with their reason codes, and changes.

| Option | Meaning |
| --- | --- |
| `-s`, `--space <NAME>` | The space. |
| `-f`, `--follow` | Keep printing new events until interrupted. |
| `--since <TIME>` | Only events at or after this time. |
| `-n`, `--limit <LIMIT>` | At most this many. By default all of them. |

### `openseat versions`

List the versions of a space: for each, the commit it was fetched from, if
any, and `BY`, `request` for a deployment a person asked for or `follow`
for one that following a branch made. `BACKEND` is the backend the
version was built on. A version built on another backend than the
space's is marked with `*`: it cannot be activated (`backend.mismatch`),
so deploy the space again instead. A version whose migration has not
succeeded is not listed: no one can roll back to it
([`deploy.migration_failed`](./troubleshooting.md#deploymigration_failed)).

`PROGRAM` says where the program of a version without an interpreter came
from, as in [`openseat status`](#openseat-status); the column is there when
a version of the list has one. With `--json` a version without one has no
key `program`, while `openseat status --json` always has the key.

### `openseat rollback`

Activate an earlier version.

```bash
openseat rollback 3
```

| Argument or option | Meaning |
| --- | --- |
| `<VERSION>` | The number of the version to activate. |
| `-s`, `--space <NAME>` | The space. |
| `--keep-settings` | Keep the space's current settings instead of bringing back those the version was deployed with. |
| `--no-wait` | Return at once instead of waiting until the change has ended. |

A rollback that changes or removes the space's schedule prints a line
saying so. A rollback of a space that follows its Git source turns
following off (`superseded`) and prints a line saying so.

### `openseat settings`

Show or change a space's settings without deploying.

| Command | Meaning |
| --- | --- |
| `settings get` | Show what is set for the space. What is not shown has its default. |
| `settings set <KEY=VALUE>...` | Set settings, as `<table>.<key>=<value>`. |
| `settings unset <KEY>...` | Return settings to their default, by `<table>.<key>`. |

```bash
openseat settings set capacity.max_instances=5 resources.memory=2GiB launch.env.LOG_LEVEL=debug
```

`title=...` sets the title. `set` and `unset` take `-s`, `--space` and
`--no-wait`. The keys are those of
[project-file.md](./project-file.md).

`openseat settings -s <SPACE> --self-access on|off` lets the space read its
own state and start its own runs on its Hub socket
([hub-socket.md](./hub-socket.md)), or stops it. Only the owner can, with a
sign-in with `openseat login` within the last 15 minutes. It is off by
default.

### `openseat secrets`

A secret is a variable of the instances whose value the Hub stores sealed
and never shows again.

| Command | Meaning |
| --- | --- |
| `secrets list` | List the names. Values are never shown. A value the Hub makes for the space itself is no secret of the list and is named after it: `` `SECRET_KEY_BASE` is provided by the Hub ``. With `--json` its name is in `provided_by_hub`. |
| `secrets set <NAME>...` | Set a secret. The value is read from standard input, or asked for without echo. It is never an argument. With several names, all are set in one change: at a terminal each value is asked for in turn; from standard input, one line holds each value, in the order of the names. |
| `secrets unset <NAME>` | Remove a secret. |

```bash
openseat secrets set API_KEY
```

`set` and `unset` take `-s`, `--space`, `--no-wait`, and `--force`. Setting a
secret replaces the instances; the Hub first waits for an instance with the
new value to become ready. `--force` replaces the instances at once, for a
space that cannot start as it is.

### `openseat access`

| Command | Meaning |
| --- | --- |
| `access show` | Show the visibility and the rules. For a [galaxy's](./galaxies.md) space, the rules that count only while whom they name is a member of the galaxy are shown apart; with `--json` they are in `galaxy_bound`. |
| `access visibility <VISIBILITY>` | Set who may open the space: `private`, `all_users` or `public`. |
| `access grant --role <ROLE> (--user <NAME> \| --group <NAME>)` | Give a user or a group a role on the space: `viewer`, `collaborator`, `owner` or the name of a space role an administrator made. You can give only a role that holds nothing you do not hold in the space. |
| `access revoke (--user <NAME> \| --group <NAME>)` | Remove the rule of a user or a group, also one that is bound to the galaxy. No other command ends a bound rule, except that `access grant` for the same user or group puts an ordinary rule in its place. |

```bash
openseat access grant --user bob --role viewer
```

A role is shown by the name it has now. `unknown` stands for a role that the
Hub does not have, such as one a newer release made. It cannot be set: the
Hub refuses `access grant` and `access revoke` with `role.not_found` on a
space that holds a rule with such a role, unless the command replaces or
removes that rule.

`public` is refused with `isolation.protection_missing` on a Hub that uses
the `process` backend.

### `openseat addresses`

The addresses of a space: the one made from its name, its aliases, and its
custom domains. The changes need `space.addresses.manage`, which the owner
holds; under `content.custom_domains = "admin"`, attaching a domain needs
`server.domains.attach` too. See [addresses.md](./addresses.md) and
[custom-domains.md](./custom-domains.md).

| Command | Meaning |
| --- | --- |
| `addresses list [SPACE]` | List the addresses, with their kind, which one is primary, the URL, and for a custom domain its certificate state (`yes` or `no certificate`). Without `SPACE`: the space of `openseat.toml` in this directory. |
| `addresses add <SPACE> <ALIAS>` | Give the space a further address. It serves at once. |
| `addresses add <SPACE> <NAME> --domain` | Attach a custom domain, such as `sales.apps.example.com`. It prints `no certificate` when the Hub has no certificate for the name. In `host` mode, before the first domain of a space, it says that the space will answer `404` on the content host and that the domain becomes its primary address. |
| `addresses remove <SPACE> <ADDRESS>` | Take an alias or a custom domain away. It stops serving at once. The address made from the name and the primary address cannot be removed. |
| `addresses set-primary <SPACE> <ADDRESS>` | Choose the address the space is shown under and its application is told as `OPENSEAT_URL`. `<ADDRESS>` is an alias, a custom domain, or the space's name to return to the address made from it. The instances are replaced; `--no-wait` returns before that is done. |

```bash
openseat addresses add sales shop
openseat addresses set-primary sales shop
openseat addresses add sales sales.apps.example.com --domain
```

### `openseat restart`

Replace a space's instances. Takes `-s`, `--space` and `--no-wait`.

### `openseat cache`

`openseat cache clear` removes what the Rust builds of a space compiled and the
Hub kept for later ones, of everybody who deploys there. The next build compiles
everything again. Takes `-s`, `--space`, and asks nothing. It needs
`space.deploy`.

It stops no build and no instance, so what was built with the cache can still
serve. The command says what applies:

*   **The version that serves** may have been built with the cache. A new
    deployment builds it anew. The Hub knows only that it *may* have been, so it
    says this of every Rust version on a backend that can have a cache, also when
    the cache is off now.
*   **A deployment that is under way** may have taken something from the cache
    already. It keeps nothing for later builds, but it goes live when it succeeds.
    Deploy again after it, or stop it with `openseat deploy --cancel <ID>`.
*   **Rolling back** to an earlier version brings back what was built with the
    cache.

With `--json` the first two are `serving_from_cache` and `deploying_from_cache`.
Both are true when the Hub could not find out.

```bash
openseat cache clear --space sales
openseat deploy --clean-build
```

The downloaded crates stay, because they belong to no space and are compared with
the lockfile's checksums. A server of a release before this one has no such
route, and refuses `--clean-build` as a field that it does not know.

### `openseat delete`

Delete a space with its versions, settings and secrets.

| Option | Meaning |
| --- | --- |
| `-s`, `--space <NAME>` | The space. |
| `-y`, `--yes` | Do not ask for the space's name to confirm. |

The space's records are gone when the command answers. Its data on the
backends, its private environments and its files with the Hub are removed
after that, each on its own, for up to ten seconds in all. The command
waits up to ten minutes for the answer: before the deletion removes the
space's records, it waits for a move's step under way (up to a minute)
and for the space's runs and deployments to end. When some things cannot
be removed yet, the command still succeeds, and prints after `Deleted …`
what waits. An administrator is told what waits and why:

```text
space `sales` was deleted, but 1 thing(s) of it could not be removed yet: its data on `b`: busy: … The Hub tries again in its housekeeping until they are gone; `openseat admin status` names them
```

An owner who is not an administrator is told less:

```text
space `sales` was deleted. Some of its files are still being removed: its data on the backend `b`. The Hub removes them by itself; its administrator sees the details
```

With `--json` the answer is `{"deleted": <name>}`; when things wait it
also has `remains`, their number, and `message`. The API answers such a
deletion `200` with `remains` and `message`, and any other `204`. The Hub removes them later; see
[Troubleshooting](troubleshooting.md#what-a-deleted-space-or-a-move-left).
A deletion refused by a check changes nothing. One whose last step fails
has already ended the space's runs and cancelled its deployments; its
answer says how many, and those stay ended. See
[Troubleshooting](troubleshooting.md#a-space-stays-stopped-after-a-move).

### `openseat content-types list`

List the installed content types with the settings each reads from
`[runtime]`. The column `ORIGIN` says `builtin` or `operator`. Below the
table are the unstable parts of the interface a type uses, and the files of
the operator's directory that were not loaded, with the reason.

### `openseat content-types check <FILE>`

Check a definition before installing it. Needs `server.content_types.manage`. The server
evaluates the file's text in a separate process and installs nothing.

| Option | Meaning |
| --- | --- |
| `--project <DIR>` | Also run `detect` and `plan` on this project directory and print the plan. |

Errors are printed as `<file>:<line>: <message>`, and the command ends with
status 1. Without errors it prints the declaration and the unstable parts
the definition uses. See
[content-type-authoring.md](./content-type-authoring.md).

### `openseat content-types reload`

Read the operator's directory of content types again, without restarting
the Hub. Needs `server.content_types.manage`. Prints one line per file: `loaded`,
`unchanged`, `skipped` with the reason, or `removed`. A skipped file leaves
the definition loaded from it before in use. Ends with status 1 when a file
was skipped. Running spaces are not touched.

With several nodes the definition files are the same on every node, and a
reload is refused with `node.mismatch` where no other active node has the
same files. `--first` is for the first node of a rolling change (see
[cluster.md](./cluster.md#nodes-must-be-alike)): it goes on although no other
node has these files yet, and the Hub records the event
`content_types.reload_first`.

| Option | Meaning |
| --- | --- |
| `--first` | Reload on the first node of a rolling change of the definitions in a cluster. |

### `openseat tokens`

Your own tokens.

| Command | Meaning |
| --- | --- |
| `tokens list` | List your tokens. |
| `tokens create --label <LABEL> --scope <ENTRY>` | Create a token. Its value is printed once. |
| `tokens create --connect --label <LABEL> [--expires <TIME>] [--space <NAME>]` | Create a token for Posit Connect's clients ([from-connect.md](./from-connect.md#publishing-with-connects-clients)). Its value is printed once. |
| `tokens show <ID>` | Show one token and what each entry of its scope gives now: the permissions the account holds, those it does not (`not held:`), and the spaces where they count. `--json` prints the answer of the API. |
| `tokens revoke <ID>` | Revoke a token by its id. |

`--scope` is one entry of the token's scope, and may be repeated:

| Entry | What it gives |
| --- | --- |
| `read`, `deploy[:<space>]`, `run[:<space>]`, `admin` | The four words. |
| `<space permission>[:<space>]`, such as `space.logs.read:sales` | That permission and `space.open`, in one space or in every space. |
| `<server permission>`, such as `server.users.read` | That permission. `server.spaces.create:<space>` creates that space only. |
| `<account permission>`, such as `account.tokens` | That permission. |
| `space-role:<role>[:<space>]` | What the space role holds, in one space or in every space. |
| `server-role:<role>` | What the server role holds: its server permissions, and its every-space permissions in every space. |

`openseat admin roles permissions` lists the permissions, and
`openseat admin roles list` the roles. A token never gives more than its
account holds at the time of use. A token that names a role follows the
role's edits, and is revoked when the role is deleted. An entry can name
only what the account holds when the token is made; a space permission for
a space that does not exist yet can be named only by an account that holds
the permission in every space. `tokens list` and `tokens show` print every
entry, a role by its name.

A token with `run` reads what its user may read, in the spaces the scope
names, and does not deploy. A token whose scopes are only `run` or
`run:<space>` cannot list, create or revoke tokens; for that a token needs
`read`, `deploy` for every space, `admin`, or the entry `account.tokens`.

For a token of a CI job that deploys one space, give
`space.deploy:<space>`, `space.logs.read:<space>` and
`space.deployments.read:<space>`, for example:

```sh
openseat tokens create --label ci \
  --scope space.deploy:sales \
  --scope space.logs.read:sales \
  --scope space.deployments.read:sales
```

`openseat deploy` starts the deployment and then follows its log: without
the second entry the deployment is started and goes on on the server, and
the command ends with an error. The third entry is for a log that ends
early, when the command reads the deployment to learn how it ended.
`openseat deploy --from-source` without all four `--expect-` options also
reads the space's source, which takes `space.settings.read:<space>`, and
asks who you are, which takes `account.read`.

For a space that does not exist yet, an account that does not hold
`space.deploy` in every space cannot name it in that entry: give the word
`deploy:<space>`. An administrator can instead give
`server.spaces.create:<space>` with the three entries above.

`--expires <TIME>` sets when the token expires: a time like
`2027-01-31T00:00:00Z`, or a duration from now like `90d`; by default in
30 days. No token may live longer than the operator's
`auth.token_max_lifetime`, a year by default. A duration is counted on
this computer's clock: an expiry up to five minutes beyond the maximum is
cut to the maximum, and one further ahead is refused.

`--connect` makes a token of Posit Connect's form: 32 letters and digits,
which Connect's clients take as an API key. It works only under the Hub's
`/__api__` path, and only while the operator has the extension on. It
needs a sign-in with `openseat login` within the last 15 minutes. Without
`--space` its scope is `deploy`; with `--space <NAME>` it is `read` and
`deploy:<NAME>`. `--scope` may also give `read` with one `deploy:<space>`,
or `deploy`; nothing else. It expires in 90 days unless `--expires` says
otherwise. `tokens list` shows each token's form, `hub` or `connect`.

```bash
openseat tokens create --label ci --scope deploy:sales-dashboard
openseat tokens create --label logs --scope space.logs.read:sales-dashboard
openseat tokens create --label ci --scope space.deploy:sales-dashboard \
    --scope space.logs.read:sales-dashboard \
    --scope space.deployments.read:sales-dashboard
```

You can also make, list and revoke your tokens in a browser, on the
account page (see [account-pages.md](./account-pages.md)). Making one there
asks for your password again.

### `openseat galaxy`

A galaxy owns spaces for a team. Its members are accounts and groups, each
with one galaxy role: `owner`, `admin`, `publisher`, `member` or one an
administrator made (`openseat admin roles list --kind galaxy`). On a server
with [galaxies turned off](./galaxies.md#turning-galaxies-off) these commands,
`openseat spaces` and `openseat deploy --galaxy` stop with
`galaxy.turned_off`.

| Command | Meaning |
| --- | --- |
| `galaxy create <GALAXY> [--title <TEXT>] [--description <TEXT>] [--owner <USER>]` | Make a galaxy. Needs `server.galaxies.create`, which `admin` holds, and a token that covers it: one from `openseat login --admin`, or one whose scope has the entry `server.galaxies.create`. The token of an ordinary `openseat login` does not. The name has 3 to 40 lower-case letters, digits and single hyphens, starts with a letter, and never changes. `--owner` names the account that owns it first; without it you do. Who makes a galaxy for another account is not a member of it. |
| `galaxy list` | List the galaxies you may open, with how many spaces and volumes each has. |
| `galaxy show <GALAXY>` | Show one galaxy: its title and description, how much it has and may have at most, your permissions in it, its members and its volumes. With `--json`: `{"galaxy": ..., "members": [...], "volumes": [...]}`. |
| `galaxy edit <GALAXY> [--title <TEXT>] [--description <TEXT>]` | Change the title or the description; one of them at least. An empty description clears it. |
| `galaxy delete <GALAXY> [-y]` | Delete a galaxy that has no spaces and no volumes (`galaxy.not_empty` otherwise). Its list of members goes with it. It asks first unless `-y`; without a yes nothing is deleted, and the exit code is 2. A galaxy that was changed since it was read is refused with `conflict.revision`. |
| `galaxy members list <GALAXY>` | List the members, with their kind and their galaxy role. |
| `galaxy members add <GALAXY> (--user <NAME> \| --group <NAME>) --role <ROLE>` | Make an account or a group a member. One that is a member already is refused with exit code 2, and keeps its role. |
| `galaxy members role <GALAXY> (--user <NAME> \| --group <NAME>) --role <ROLE>` | Give a member another galaxy role. Who is not a member is refused with exit code 2. |
| `galaxy members remove <GALAXY> (--user <NAME> \| --group <NAME>)` | Remove a member. Who is not a member is refused with exit code 2. With `--json`: `{"removed": {"kind": ..., "name": ..., "role": ..., "revision": ...}}`, the member as it was. |

```bash
openseat galaxy create analytics --title "Analytics" --owner alice
openseat galaxy members add analytics --group analytics-team --role publisher
```

To give, change or take away a galaxy role you must hold, in that galaxy,
every galaxy permission of the role and every permission of its space role
(`role.not_held` otherwise). For the space role count what your galaxy
roles there give you in the galaxy's spaces, and what you hold in every
space; a role in one space does not count. So only an owner or a Hub
administrator makes owners. The last account that is an owner itself, not
through a group, keeps the role (`galaxy.last_owner`).

A change of a member that meets another change of the same member is refused
with `conflict.revision`, and nothing is changed. The command does not try
again by itself: look at the members, and run it again if you still want it.

A Hub older than galaxies answers every one of these commands with
`request.not_found`; the command then says that this Hub has no galaxies.

#### `openseat galaxy volume`

A volume is a directory that spaces of one galaxy share. A space sees it at a
path below `/mnt`, to read and write or only to read. `list` and `show` need
`galaxy.open`; `restore` needs `server.galaxies.manage`; everything else needs
`galaxy.volumes.manage`, and `mount` and `unmount` also need
`space.settings.edit` in the space.

| Command | Meaning |
| --- | --- |
| `galaxy volume list <GALAXY>` | List the volumes: kind, quota, what each holds, state, and how many spaces mount it. |
| `galaxy volume show <GALAXY> <VOLUME> [--measure]` | Show one volume and the spaces that mount it. What it holds is that of the last measurement, with its time; `--measure` measures now, which can take long and needs `galaxy.volumes.manage`. `unshared` counts the files that other spaces cannot use, because their mode does not let the volume's group. |
| `galaxy volume create <GALAXY> <VOLUME> --size <SIZE> --kind <KIND> [--backend <BACKEND>] [--shared-writers on\|off] [--no-wait]` | Make a volume, and wait until its storage is there. The kind is that of the backend whose spaces mount it: `systemd`, `podman` or `process`; `--backend` names the entry of a `podman` volume. Neither changes later. With `--no-wait` the command ends while the state may still be `creating`. |
| `galaxy volume resize <GALAXY> <VOLUME> [--size <SIZE>] [--shared-writers on\|off]` | Change the quota, or whether several spaces may mount the volume to write; one of them at least. A quota may be lower than what the volume holds: the volume is then over its quota. While it is, a still lower quota is refused with `volume.over_quota`. |
| `galaxy volume delete <GALAXY> <VOLUME> [-y]` | Delete a volume. One that a space mounts is refused with exit code 2, and the command names the spaces. It says how long the volume can be restored and asks first unless `-y`; without a yes nothing is deleted, and the exit code is 2. |
| `galaxy volume restore <GALAXY> <VOLUME>` | Bring back a deleted volume. Possible for 24 hours, or as long as the operator has set in `galaxies.volume_hold`; then its data is removed for good. |
| `galaxy volume mount <GALAXY> <VOLUME> <SPACE> [<PATH>] [--read-only] [--no-wait]` | Mount a volume in a space of the galaxy; without a path at `/mnt/<VOLUME>`. A space that mounts the volume already gets the new path and mode in place of the old ones. |
| `galaxy volume unmount <GALAXY> <VOLUME> <SPACE> [--no-wait]` | Take a volume from a space. What is in it stays. |

```bash
openseat galaxy volume create analytics shared --size 50GiB --kind systemd
openseat galaxy volume mount analytics shared ingest
openseat galaxy volume mount analytics shared board /mnt/shared --read-only
```

A size is a whole number with `B`, `KiB`, `MiB`, `GiB` or `TiB`, and more than
nothing. A quota that is `not enforced` is only measured now and then: a
program can write more. A volume that holds more than its quota, or cannot be
measured, has the state `OVER QUOTA` (`over_quota` with `--json`); a new mount
that writes and a lower quota are then refused.

`mount` and `unmount` replace the instances of the space, say so on standard
error, and wait until that has ended; `--no-wait` returns at once. A run that
is going keeps the mounts it has. What the Hub warns of, such as several
programs that write at the same time, goes to standard error as `warning:`.

With `--json`, `list` prints a list of volumes and the others print the volume;
`mount` and `unmount` print the change when instances are replaced.

When the answer to a change is lost, the Hub may have made it all the same.
The command does not send it again. It reads the volume and says after `next:`
what it is now; with `--json` that text is in `next` of the error.

### `openseat spaces`

Move a space into a [galaxy](./galaxies.md#the-spaces-of-a-galaxy), or out of
one to an account. `openseat status --all` lists the spaces you may open.

| Command | Meaning |
| --- | --- |
| `spaces move <SPACE> --to-galaxy <GALAXY> [-y]` | Move a space into a galaxy, which owns it from then on. For the account that owns the space, or an administrator, with `galaxy.spaces.create` in the galaxy. |
| `spaces offer <SPACE> --to <USER>` | Offer a galaxy's space to an account, which may accept it within seven days. Needs `galaxy.spaces.transfer` in the galaxy and every permission in the space. A space has one offer at a time. |
| `spaces withdraw <SPACE>` | Withdraw the offer of a galaxy's space, whoever made it. Needs `galaxy.spaces.transfer`. With `--json`: `{"withdrawn": "<SPACE>"}`. |
| `spaces offers [--galaxy <GALAXY>]` | List the spaces that are offered to you: the galaxy, who offers, until when, how many secrets, integrations and access rules come with each, and whether there is a Git source. With `--galaxy`, list the offers of the spaces of that galaxy that still stand instead: to whom, by whom and until when. That needs `galaxy.spaces.transfer`, and those of spaces that you may not open are left out. |
| `spaces accept <SPACE> [-y]` | Accept a space that is offered to you, and own it. Needs `server.spaces.create`. |
| `spaces decline <SPACE>` | Decline a space that is offered to you. Needs `server.spaces.create` too. With `--json`: `{"declined": "<SPACE>"}`. |

```bash
openseat spaces move sales-report --to-galaxy analytics
openseat spaces offer sales-report --to bob
```

`move` and `accept` say on standard error what changes and what stays, and
ask first unless `-y`; without a yes nothing is done, and the exit code is 2.
`accept` shows how much comes with the space before it asks, and names it
afterwards. With `--json`, `move` prints the space, `offer` the offer,
`offers` a list of offers, and `accept` `{"space": ..., "stays": ...}`. In
`stays`, and in `space`, a part that could not be read is absent.

When the answer to `move` or `accept` is lost, or is an error of the Hub, the
space may have moved all the same. The command then reads the space again and
says after `next:` whether it has moved, or that this is not known. With
`--json` that text is in `next` of the error. Look at the owner with
`openseat status --space <SPACE>` before you run the command again.

### `openseat integrations`

| Command | Meaning |
| --- | --- |
| `integrations list` | The integrations you can connect to, and your connections with their state. |
| `integrations connect <NAME>` | Print the address of the account page, where you connect in a browser. |
| `integrations disconnect <NAME>` | Remove your connection; the service is asked to revoke its tokens. |
| `integrations grants [--withdraw <ID>]` | The spaces you agreed may use your accounts at a service, or end one such grant. Tokens already handed out stay valid at the service until they expire. |
| `integrations attach <SPACE> <NAME> --as viewer\|service\|owner [--yes]` | Attach an integration to a space, so that the space can ask for tokens on its Hub socket ([hub-socket.md](./hub-socket.md)). `viewer` and `owner` are for the space's owner, `service` for administrators. With `owner`, shows the space's state and what differs from what you approved, and who changed it, and asks first unless `--yes`; it approves that state only if nothing was ever approved for the space. Needs a sign-in with `openseat login` within the last 15 minutes. |
| `integrations detach <SPACE> <NAME>` | Detach it; viewers' grants for it end. Needs a recent sign-in. |
| `integrations attached <SPACE>` | The integrations attached to a space. |
| `integrations approve <SPACE> [--yes]` | Approve the space's current state, so that its runs get your token again after someone else changed the space. Shows the backend the space runs on and whether it is unprotected, which parts (version, settings, secrets, backend) differ from what you approved and who changed each, and asks first unless `--yes`. It is the only way to approve a backend the space was moved to (see [hub-socket.md](./hub-socket.md#the-owners-approval)). Refused with `conflict.revision` if the state changed again meanwhile. Owner only; needs a recent sign-in. |

### `openseat source`

A space's Git source ([deploy-from-git.md](./deploy-from-git.md)).

| Command | Meaning |
| --- | --- |
| `source show [-s <SPACE>]` | Show it. |
| `source set [-s <SPACE>] --integration <NAME> --repository <REPO> --ref <REF> [--path <DIR>] [--follow]` | Set it. Needs a sign-in with `openseat login` within the last 15 minutes and your connection to the integration. With `--follow`, the space deploys each new commit of the ref with your account; without it, following is off. |
| `source unfollow [-s <SPACE>]` | Turn following off. Needs `space.deploy`, which a collaborator holds. |
| `source clear [-s <SPACE>]` | Remove it. |

`source show` also says whether the space follows the source, why
following stopped, and the commit last tried with its tries. Whoever can
push to a followed ref can deploy the space; see
[deploy-from-git.md](./deploy-from-git.md#following-a-branch).

`openseat deploy --from-source [--space <SPACE>]` deploys the source. The
CLI shows it, and asks first only if someone else set it since you last
deployed from it with this profile; it remembers, per profile and space, the
source you last deployed from, in `deployed-sources.toml` in its
configuration directory. Without a terminal, such a deployment needs
`--accept-source`, which deploys without asking. For CI and scripts,
`--expect-integration`, `--expect-repository`, `--expect-ref` and
`--expect-path` (all four) deploy only if the source is that one, and ask
nothing; the Hub answers `source.changed` otherwise. The CLI waits up to 45
minutes for the Hub to fetch the repository.

Against a Hub older than this CLI, `source show`, `set` and `clear` say that
the Hub does not know Git sources; upgrade the Hub.

### `openseat admin`

Administration. Each command needs a server permission, which the role
`admin` holds and a server role that an administrator made may hold; a
refusal names the one that is missing. Use a token from `openseat login
--admin`, or one whose scope has the entry for that permission. `roles list`,
`roles show` and `roles permissions` need no server permission.

`unknown` in place of a role stands for one that the Hub does not have, such
as one a newer release made. It cannot be set (`role.not_found`).

| Command | Meaning |
| --- | --- |
| `admin users list [-q <TEXT>]` | List the accounts, or those whose name contains the text. |
| `admin users show <NAME>` | Show one account. |
| `admin users create <NAME> --role <ROLE> [--email <EMAIL>]` | Create an account. The role is the name of a server role: `viewer`, `publisher`, `admin` or one an administrator made. The one-time password is printed once. |
| `admin users update <NAME>` | Change an account. Your own account cannot be disabled or demoted (`user.self_lockout`; another administrator does it). Options: `--role <ROLE>`, `--email <EMAIL>`, `--no-email`, `--disable` (this ends its sessions; when the account was the last owner of a galaxy, a line says which, and how many more you may not open), `--enable`, `--reset-password` (prints a new one-time password). |
| `admin users delete <NAME> [-y]` | Delete an account. When it was the last owner of a galaxy, a line says which, and how many more you may not open; with `--json` they are in `ownerless`. Refused with `user.self_lockout` for your own account. Refused while a space it owns, or a deployment, a change or a run it asked for, refers to it; disable the account instead. |
| `admin users link <NAME> --provider <ID> --subject <SUBJECT> [--remove-password]` | Link an identity at a sign-in provider to an account: the person the provider reports under the subject signs in as it. The subject is the provider's unchanging identifier, not the email address. `--remove-password` removes the account's local password as well. |
| `admin users unlink <NAME> --provider <ID> --subject <SUBJECT>` | Remove such a link. |
| `admin users identities <NAME>` | List the identities linked to an account. |
| `admin groups list` | List the groups. |
| `admin groups show <NAME>` | Show one group. |
| `admin groups create <NAME> [--member <USER>]...` | Create a group. |
| `admin groups add <NAME> <USER>...` | Add users to a group. Not for a group that belongs to a sign-in provider; nor is `remove`. |
| `admin groups remove <NAME> <USER>...` | Remove users from a group. |
| `admin groups role <NAME> <ROLE>`, `admin groups role <NAME> --none` | Give a group a server role by name, or take its role away. `admin` counts only while `auth.groups_may_hold_admin` is on. |
| `admin groups delete <NAME>` | Delete a group. |
| `admin galaxies bounds <GALAXY> [--max-spaces <N>] [--max-volumes <N>] [--volume-quota <SIZE>]` | Set how much a galaxy may have; one of the options at least, and a bound that is not named is kept. The quota is a size such as `200GiB`, `0B` for none. A bound below what the galaxy has takes nothing away: it refuses what would be new (`galaxy.at_limit`). Prints the galaxy. Needs `server.galaxies.manage`, which `admin` holds. |
| `admin roles list [--kind server\|space\|galaxy]` | List the roles with their kind, how many permissions each holds (`all` for the locked ones) and who holds each: accounts, groups, rules and tokens (`-` for who does not hold `server.users.read`). |
| `admin roles show <NAME> [--kind server\|space\|galaxy]` | Show one role: its permissions with their descriptions, its reach and every-space role (server roles) or its space role (galaxy roles), its holders (for who holds `server.users.read`), and the tokens that name it (listed for who holds `server.tokens.manage`). A name that several kinds have, such as `viewer`, needs `--kind`; without it the command names the kinds and ends with exit code 2, having read the list of roles only. |
| `admin roles create <NAME> --kind server\|space\|galaxy [--permission <PERMISSION>]... [--from <ROLE>] [--reach <ROLE>] [--every-space <ROLE>] [--space-role <ROLE>] [--description <TEXT>]` | Make a role. `--reach` and `--every-space` are for a server role. `--space-role` is for a galaxy role: the space role that its holders have in every space of the galaxy. A galaxy role that gives more than `galaxy.open`, or has a space role, is made only by a holder of the server role `admin`; `server.roles.manage` alone is not enough. `--from` starts from the permissions of a role of the same kind, but not of `admin` or `owner`, which hold every permission. |
| `admin roles edit <NAME> [--kind ...] [--add <PERMISSION>]... [--remove <PERMISSION>]... [--rename <NAME>] [--reach <ROLE>] [--every-space <ROLE> \| --no-every-space] [--space-role <ROLE> \| --no-space-role] [--description <TEXT>] [-y]` | Change a role. It shows each permission added or removed, who the role reaches and the tokens that follow it, then asks `Change the role? [y/N]`. The change is sent with the revision that was read, so a role changed by someone else meanwhile is refused with `conflict.revision`. Widening a galaxy role, a wider space role included, needs the server role `admin`; to narrow one, `server.roles.manage` is enough. |
| `admin roles delete <NAME> [--kind ...] [--replace-with <ROLE>] [-y]` | Delete a role. It lists the holders and the tokens that name the role, which the delete revokes, and asks first. A role that is held is refused unless `--replace-with` names a role of the same kind that takes them. A role that another role names as its reach, its every-space role or, for a galaxy role, its space role is refused either way. |
| `admin roles permissions` | The permissions a role may hold, server permissions first, with their class and description. |
| `admin tokens list [--user <NAME>]` | List tokens: your own, or another user's. |
| `admin tokens show <ID>` | As `tokens show`, for any user's token. |
| `admin tokens create --label <LABEL> --scope <ENTRY> [--user <NAME>] [--expires <TIME>]` | Create a token, for yourself or another user. `--scope` is an entry as in [`openseat tokens`](#openseat-tokens), and may be repeated; for another user it is checked against that user's account. `--expires` is a time or a duration from now. The value is printed once. A token for Posit Connect's clients is made only by its user, with `openseat tokens create --connect`. |
| `admin tokens revoke <ID>` | Revoke a token by its id. |
| `admin status` | The node, backend, protections, database, versions and host budget, and each environment held because it could not be put right (`held:`). A part the Hub did not read (the gate of `hub.lock` is shut, or a read of the database or the data directory did not answer in 2 s) is shown `UNKNOWN`, and a `warning:` line says why. A `programs:` line names the spaces that serve an uploaded program while [`rust.allow_binary`](./configuration.md#rust) is off, of those you may open. A `galaxies:` line names the galaxies that have no enabled account as their owner, of those the token may open: a token for monitoring that has only `server.status.read` opens none and is shown none, so look with a token of an administrator with the scope `admin`. |
| `admin binaries` | The spaces that serve a program their publisher uploaded, whatever `rust.allow_binary` says now, of those you may open. Columns: `SPACE VERSION PROGRAM ARCH LINKING GLIBC DEPLOYED BY DEPLOYED`. `GLIBC` is the lowest version the program asks for, `-` for a static one. `DEPLOYED BY` is `-` when the account or the record of the deployment is gone. `PROGRAM` has the first 12 characters of the SHA-256; `--json` has all of it. Needs `server.status.read`. |
| `admin backends` | The backends: kind, state, how many spaces and instances, and who may deploy to each. A backend the database records and the configuration no longer has is shown as `missing`. It answers also when the database or the data directory does not: a part that was not read within 2 seconds, or while the gate of `hub.lock` is shut, is shown as unknown and named as `NOT READ` with the reason, never as absent; when the database was not read, the list may lack `missing` entries, and says so. |
| `admin backends open\|close\|stop <NAME>` | Change a backend's state. `close`: it takes no new space, and its spaces go on; the default backend cannot be closed (`backend.is_default`). `stop`: its instances and runs under way are stopped, and its spaces are unavailable (`backend.stopped`). `open`: it takes new spaces again and its spaces start again. See [configuration.md](./configuration.md#backend-states). |
| `admin mail test <ADDRESS>` | Send one mail to the address now, without the outbox, and print the server's answer or the error. Ends with exit code 1 when the mail was not sent. See [mail.md](./mail.md). |
| `admin integrations list` | The integrations, with how many users are connected. |
| `admin integrations show <NAME>` | One integration and the redirect address to register at the service. |
| `admin integrations create <NAME> --template <github\|gitlab\|oauth2> --client-id <ID> --client-secret-file <FILE> [--scope <SCOPE>]...` | Register an integration; prints the redirect address. Also `--kind service` (oauth2 only), `--display-name`, `--base-url` (gitlab), `--discover <URL>` (oauth2: the issuer or the address of the service's metadata; the Hub reads it and the answer fills every address and field flag you did not give; nothing of it is stored; the addresses found are shown, with a warning for any on another host than the issuer's, and you are asked to confirm, or give `--yes`, which is needed when standard input is not a terminal or holds the secret), `--authorize-url`, `--token-url`, `--userinfo-url`, `--revoke-url`, `--account-id-field`, `--account-name-field` (oauth2). `-` as the file reads standard input. See [integrations.md](./integrations.md). |
| `admin integrations update <NAME> [--display-name <TEXT>] [--client-secret-file <FILE>] [--scope <SCOPE>]... [--no-scopes]` | Change what may be changed. New scopes make every user connect again. |
| `admin integrations delete <NAME> [--yes]` | Remove an integration with its connections and sources; the service is asked to revoke each token. |
| `admin integrations disconnect <USER> <INTEGRATION>` | Remove a user's connection. |
| `admin images` | The images of the backends that run content in images (`podman`): for each configured image, the id its reference resolves to now and its state, and each older id while a stored version or an environment refers to it. Columns: `IMAGE WHICH ID STATE PLATFORM SPACES VERSIONS ENVIRONMENTS`. `SPACES` counts the spaces whose active version runs on the id; `VERSIONS` the retained versions on it, apart from the active ones; `ENVIRONMENTS` the environments built on it. An id under a name no longer configured is listed as `older, not configured`. It never starts a container: an image not self-tested yet shows `not examined`. See [podman.md](./podman.md#living-with-images). |
| `admin rebuild <SPACE>... \| --all \| --image <NAME> [--include-owner-integrations] [--to-backend <BACKEND> [--allow-weaker]] [--no-wait]` | Rebuild spaces against the platform the server has now, such as after an upgrade of its host or of an image, or move them to another backend. Below. |
| `admin nodes` | The nodes of the installation: each start of a node's Hub (a *member*) that is not ended, and those that ended within a day. Columns: `NODE STATE ID PID HEARTBEAT STORAGE RELEASE PLATFORM STARTED`. `*` after a name marks the node that answered. `STATE` is `joining`, `active`, `draining` (`draining (empty)` when it has no instance, run or build), `gone` or `left`, with why an ended one ended (`silent`, `succeeded`, `stopped`, `stopped_running`). `HEARTBEAT` is the age of the last heartbeat by the database's clock, `-` on SQLite. `STORAGE` is `answers` or `stuck`: whether the node's data directory answers, `-` on SQLite; a `warning:` line follows the table for each warning a node has about its data directory. An installation with one node lists that node. See [cluster.md](./cluster.md). |
| `admin nodes drain <node> [--deadline 30s] [--yes]` | Starts the drain of an active node: it answers `404` on `/.openseat-hub/ready`, starts nothing, gives up its leases and stops its idle instances once the others have replaced them; at the deadline, what is left is stopped. One way; needs `server.nodes.manage`; not on SQLite. See [Draining a node](./cluster.md#draining-a-node). |
| `admin rebuilds <ID> [--cancel]` | Show a rebuild, or cancel it after the deployment under way. |

```bash
openseat admin users create alice --role publisher
```

**Rebuilding.** `openseat admin rebuild` deploys the active version of
each named space again, or with `--all` of every space that has one, one
space after another. Each is an ordinary deployment of the active
version's bundle that keeps the space's settings: its environment is
built again where the platform changed, the new version starts, becomes
ready and takes over, and the old one drains. Requests are served
throughout. The deployment is by you, with the trigger `rebuild`.

*   A space whose deployment fails keeps the version it ran, and the
    rebuild goes on with the next. The command prints each space as it
    ends, and ends with exit code 1 when one failed or the rebuild was
    cancelled.
*   A space that follows a branch goes on following it: the rebuild
    deploys the commit that was active, and the next push deploys as
    before. A push during the rebuild is deployed after it.
*   A space with an integration attached as `owner` is skipped and listed
    first with the reason, unless `--include-owner-integrations` is given.
    A rebuilt space needs its owner's approval again (`openseat
    integrations approve`) before the owner's account is used, as after
    any deployment by someone else.
*   A space with no active version is skipped. A space with a deployment
    in progress is rebuilt after that deployment, from what it made
    active.
*   One rebuild runs at a time (`rebuild.in_progress`). It is stored: a
    Hub that stops during it goes on with the next space when it starts
    again, and the space whose deployment was cut off is reported
    `failed`. `--no-wait` starts it and returns; `openseat admin rebuilds
    <id>` shows it, and `--cancel` stops it once the deployment under way
    has ended. The spaces still waiting are skipped. A new rebuild may be
    started at once; its first deployment begins when the one under way
    has ended.
*   An integration attached as `owner` while a space is rebuilt, without
    `--include-owner-integrations`, keeps the space as it was: that space
    is `failed` with the reason.
*   If your account is disabled or deleted, or no role of it gives the
    permission to rebuild any more, the spaces not yet begun are skipped
    with the reason.
*   If the Hub cannot record the rebuild (its database fails), it tries
    again after a pause. After about a minute and a half of failures in a
    row it ends the rebuild, and the spaces not yet begun are `failed`
    with the reason. A failure after a space was recorded counts from the
    start again. A space whose deployment ended while its end could not
    be recorded gets that deployment's outcome, also after a restart of
    the Hub.
*   A rebuild sends no mail, and like any deployment adds a version; the
    oldest versions beyond those kept go as after any deployment.

```bash
openseat admin rebuild --all
openseat admin rebuild sales-report forecasts --no-wait
```

**Rebuilding the spaces of an image.** `openseat admin rebuild --image
<NAME>` rebuilds the spaces whose active version runs on an older id of
the configured image `<NAME>`: after its reference was built again and
now resolves to a new id, each such space is deployed again, as above,
and its new version is built on the new id. The spaces are those `admin
images` counts under `SPACES` for the image's older ids, and each is
looked at again before its turn: one already on the current id is
skipped, with the reason. Only the protections of the backends that
hold those spaces are compared. It is refused with `400`
`backend.image_unknown` when no backend has an image of that name, and
with `409` `backend.image_unusable` or `503` `backend.image_missing` when the
image's current id cannot be used. It does not go with space names,
`--all` or `--to-backend`. See [podman.md](./podman.md#living-with-images)
for the steps of updating an image.

```bash
openseat admin images
openseat admin rebuild --image python
```

**Moving.** `openseat admin rebuild <SPACE>... --to-backend <BACKEND>`
moves spaces to another backend. The `systemd` and `podman` kinds move
spaces, between each other (piece 4.3-K); with a `process` backend on
either side the request is refused with `400` `request.invalid` ("moves
need a kind that supports them"). How the data crosses between the two
kinds, and what a move cannot carry, is in
[podman.md](./podman.md#moving-between-the-two-kinds).

*   A move is a rebuild: each space's active version is deployed again on
    the target, with the space's settings, one space after another. With
    `--all`, the spaces on the target already are left out.
*   It is refused before anything stops when the target is the space's
    own backend, is not configured (`backend.unknown`), is stopped
    (`backend.stopped`) or closed (`backend.closed`), or does not admit the
    space's owner in its `publishers` (`backend.not_allowed`). It is
    refused with `409` `backend.weaker` when the target lacks a protection
    the space's backend has, for instances or for builds; `--allow-weaker`
    accepts that. A protection that was not checked yet on the space's
    backend counts as present there.
*   The safeguards apply to a move. While the target is unprotected and
    `[safeguards] allow_unprotected` is not set, a space that holds
    secrets or integrations, or is public, does not move there: the
    request is refused with `409` `safeguards.backend_unprotected`.
    `--allow-weaker` does not change this. A
    [value the Hub made](troubleshooting.md#safeguardsbackend_unprotected)
    for the space is no secret in this sense and does not hold it back.
*   The environment is built on the target while the space still serves,
    and its runs go on as before. Then the checks are made again, and
    the free space is checked: the backend the space leaves counts its
    data, and each of the two backends must have room for the copies a
    move of that much data makes, about twice the data, in either
    direction (an undo moves it back). Without room the move ends with
    the words of `storage.no_space`, before anything stops. A `podman`
    backend counts; a `systemd` backend cannot (its helper renames the
    data and does not count it), and then the check is skipped, the
    deployment's log says so, and a `podman` target checks its own room
    when it takes the data; a take without room gives the space back to
    `systemd`. This departs, for moves from `systemd`, from checking
    before anything stops (K-15), until the helper counts. The count is
    an estimate: the bytes of the files and about 5 KiB for each entry.
    A file of 8 GiB or more, an extended attribute of the `user` or
    `trusted` namespace and a POSIX ACL are refused by name by a
    `podman` count, before anything stops. Then the space stops. The command prints a notice before that. Its
    instances drain, and a run that is going is waited for. Requests
    wait meanwhile, and no instance or run of the space starts on either
    backend. A deployment of the space waits until the move has ended.
*   After the instances have ended, the Hub asks whether the space's data
    directory is empty. If it is, nothing is handed over. Otherwise the
    old backend hands the data over and the new backend takes it. Then the
    new version starts on the target and becomes active. The space's
    backend changes in the same step.
*   The command prints each phase of the move: `stopping`, `draining`,
    `handed_over`, `taken` and `deploying`, and, when a move is undone,
    `giving_back` and `given_back`. Each phase is stored before it begins.
*   A move that fails is undone: the data goes back to the old backend,
    and the space starts there again. A Hub that stops during a move does
    the same after its next start, unless the new version was already
    active; then the move is finished. The Hub holds such a space at once
    when it starts, and does the work in the background: it does not
    wait for it before it serves the other spaces.
*   A step on the data that failed and removed what it made (no room,
    its time limit, a refusal of the archive) says so, and the move goes
    back at once. A step that failed in a way that may have changed
    something is asked again before the move goes back; the same request
    finishes what the step left. Only a step refused before it changed
    anything is passed over. If a step cannot be done at once, the space
    stays stopped, and the Hub tries again without end: after 1, 5, 15
    and 60 seconds, then every minute. Meanwhile the rebuild goes on with
    its other spaces, and a later rebuild may start. The rebuild's row of
    the space says how often the step was tried, when last, and its
    error, and `openseat admin status` names the space. See
    [Troubleshooting](troubleshooting.md#a-space-stays-stopped-after-a-move).
*   Deleting the space ends the attempts and removes its data on both
    backends. A step under way ends first; if it takes more than a
    minute, the deletion is refused with `deploy.in_progress`, the move
    goes on as before, and the space can be deleted again. Data that
    cannot be removed yet is named by the deletion and by
    `openseat admin status`, and the Hub removes it later.
*   Data a move cannot remove on the backend it leaves (the old one when
    it ends, the new one when it is undone) is named by
    `openseat admin status`, and the Hub removes it later, while no move
    or version of the space is on that backend.
*   A backend that answers `busy` on the way forward is asked again for up
    to five minutes, each answer noted in the rebuild's row of the space;
    then, or on a final answer, the move is undone.
*   A cancel of the rebuild lets the move under way end as it would have.
    A cancel of the move's deployment undoes the move; an operation on
    the data that has begun ends first.
*   Outputs, schedules and mail settings stay as they are. Runs follow the
    move: a run queued before or during the move, a firing of the
    schedule included, starts after the move on the new backend, with the
    version that is active there, which its record then names. No run is
    cancelled by a move, and none fails because of one.
*   After a move, a project file whose `[backend] name` names the old
    backend is not refused: the deployment's log says in one line that
    the name is not used, and the space deploys on its new backend.
    Change the project file to name the new backend.
*   A move is your deployment, so it approves nothing for the owner. The
    owner approves the new backend with `openseat integrations approve`
    before the owner's account is used again. After a move, a rollback to
    a version from before it fails with `backend.mismatch`.
*   The event `space.moved` records the move, with the two backends and
    whether data was handed over.

```bash
openseat admin rebuild sales-report --to-backend gpu
```

## `openseat-hub`

The commands that read the configuration take `--config <FILE>`. The default
is `/etc/openseat/hub.toml`.

### `openseat-hub serve`

Run the server.

```bash
openseat-hub serve --config /etc/openseat/hub.toml
```

At start the Hub reads the configuration, checks the layout version of the
data directory, applies database migrations, loads or creates the keys,
loads the content types, cleans up what a stopped Hub left, and adopts the
instances that are still running. Then it listens.

On SIGINT or SIGTERM it first lets go of the runs: from then on it stops,
records and removes no run, and the runs go on until the next Hub takes
them up. Then it finishes open requests and exits. It does not stop the
instances.

Only one Hub may use a data directory at a time.

### `openseat-hub check`

Validate the configuration and test the host, without starting the server.

Run it as the Hub's user (`openseat` in the package), for example
`runuser -u openseat -- openseat-hub check --config /etc/openseat/hub.toml`.
The helper authorises its callers by user id and answers only the Hub's
user, so a probe made as root cannot be made. With a `systemd` backend,
`check` run as root prints that and the command to use, and exits 1 without
probing. A helper's refusal of any caller is reported with the helper's own
reason, not as a fault of protocol versions.

It prints the warnings, the addresses of the Hub and of spaces, the
listener (with any listed certificate of `content.certificates` that cannot
be used, and the names custom domains are served for), each interpreter and uv as found or not, each tool of
`[[tools.installed]]` with the version it reports, and each of the six
protections with how it is established. It ends with a result line. The exit
status is 0 when the Hub would serve deployments, and 1 otherwise.

For each `[[interpreters.elixir]]` entry it runs `elixir --version` and
prints the versions and places of Elixir, Erlang/OTP, Hex and Rebar; a
release that is not the listed one is a problem. It then asks that Elixir's
Mix which Hex and Rebar it finds, and compiles a small project of the Hub's
own, offline, in a new directory `openseat-check-<id>` of the temporary
directory (`TMPDIR`, else `/tmp`). Each of these commands may take 60 seconds.
A toolchain that fails is printed as `NOT USABLE` or `DOES NOT WORK` with the
reason, and is a problem, as is a missing C compiler, or a missing
`/usr/lib/openseat/openseat-mix`, which fetches the packages. Without `git`
in `/usr/bin` or `/bin` it prints a warning: projects with Git dependencies,
as Phoenix generates them, do not build. On a `systemd` backend it asks the
running helper whether it can build Elixir; one of an earlier release is a
problem, and `openseat-helper` must be restarted after an update. For each
`[[elixir.tools]]` entry it runs the program and compares the version it
reports. The directory is removed at the end; `check` stopped with Ctrl-C can
leave it behind, and it may then be deleted.

Under `node:` it prints the node's name, the directory of the lock
`member.lock` (the runtime directory, or what `node.runtime_dir` names),
and which process last took the lock. Such a directory outside the data
directory that is on a disk or a network file system is a problem. A unit
`openseat-hub.service` that would remove the runtime directory at a stop
(any `RuntimeDirectoryPreserve` but `yes`, when `node.runtime_dir` is not
set), and a host that was suspended since it booted, are warnings. On
PostgreSQL it also prints each member that is not ended, how far this host's
clock is from the database's, and whether a Hub started here now could join.
`check` reads the lock file and takes no lock: it does not disturb a serving
Hub. See [cluster.md](./cluster.md).

Under `filesystem:` it prints the mount of the data directory and what the
checks of a member's data directory find: the mount's options, where the
instances' sockets would be, a lock's directory inside a shared data
directory, whether a file can be written and synced, and on PostgreSQL the
files of the active members. On PostgreSQL a finding that would refuse a
start is a problem; on SQLite it is a warning. A SQLite database on a
network file system is a problem. `check` writes a small file in the data
directory and removes it. With a backend of the kind `systemd` it asks the
helper for the trial as root on the data directory and prints `root is root:
passed`, or the problem; without such a backend, or when the helper cannot
be asked or is of an earlier release, it prints `root is root: not tried`
and why. See
[cluster.md](./cluster.md#the-data-directory-of-a-member).

On the `systemd` backend the helper attempts each forbidden action in probe
units. Attempts that succeeded or could not be judged are listed under
"attempts that were not refused". Attempts that were not made, on a machine
too busy for the probe or without `pasta`, are listed apart under "not
attempted": nothing is known about them, none is counted as refused, and
the exit status is 1, because the check is incomplete. Run it again.

On a `podman` backend it runs the checks of the host and of Podman, and
then takes the record of the last establishment when nothing changed (the
same Hub version, Podman version, set-up version and inputs digest): no
probe container is started. `--again` ignores the record and runs every
probe; it stores nothing, so the record stays the one the Hub made. It reads
the stored container-side ids from the SQLite database without making any
file in the data directory; where it cannot (PostgreSQL, or a database
with only one of its side files), it says that the ids were not checked.
See [podman.md](./podman.md#the-backend-at-work).

A `kubernetes` backend is examined from inside its cluster: run `check`
in the Hub's pod. The Hub itself, with dry runs and with probe pods it
removes, tries each admission rule and each forbidden action, and `check`
prints a section for the Hub's account, the admission rules, the
namespace, the AppArmor profile, the shared volume, the user ids and the
network rules, each under ``backend `<name>`: <section>``. In them a line
`PROBLEM:` counts as a problem like any other; a line `not probed:` names
what this command cannot examine (the rule on ephemeral containers, the
NFS preconditions, traffic from nodes and host-network pods, the control
run with the network rules removed) and counts nothing. It stores nothing,
and for this kind it probes every time, with or without `--again`: no
record of the Hub is taken, so it makes probe pods beside a running Hub.
What the cluster did not answer is a problem, and so is whatever the kind
would refuse a start of content with. Outside a cluster, or before the Hub's first
start, the backend is `NOT EXAMINED`, which is a problem: the exit status
is 1. See [kubernetes.md](./kubernetes.md#what-check-examines).

| Option | Meaning |
| --- | --- |
| `--again` | Probe every protection again instead of taking the record; store nothing. |

Under "sign-in" it prints who may use a local password and, for each
provider, the redirect address to register and whether the provider is
usable: the secret file is read, the configuration is compared with the
database, and the provider's configuration is fetched. A provider that is
misconfigured counts as a problem. A provider that only cannot be reached
just now does not.

### `openseat-hub init-admin`

Create the first administrator and print its one-time password.

| Option | Meaning |
| --- | --- |
| `--username <USERNAME>` | The administrator's user name. Default `admin`. |
| `--email <EMAIL>` | The email address. |

The password is printed on standard output, the explanation on standard
error. Run it while the Hub is stopped.

### `openseat-hub backend open <NAME>` and `openseat-hub backend assign <NAME>`

Change what the database records of a backend. Run them while the Hub is
stopped: they open the database themselves, and fail while a Hub holds
it. Both are recorded as events.

*   `backend open <NAME>` opens a backend the database records as
    `closed` or `stopped`. It is the way out when `default = true` was
    moved onto a closed backend and the Hub refuses to start.
*   `backend assign <NAME>` puts every space deployed before the upgrade
    to stage 4, with its versions and environments, on the backend
    `<NAME>` of the configuration. It is needed only when the default
    backend is not of kind `systemd`, the kind earlier stages ran on: the
    Hub then refuses its first start after the upgrade and names this
    command. It also gives versions and environments of before the
    upgrade their backend. It works until a start has recorded the
    backends, also after a first start that failed; afterwards it assigns
    nothing.

```bash
openseat-hub backend open gpu --config /etc/openseat/hub.toml
```

### `openseat-hub backend sweep <NAME> --list|--stop-unknown|--leave-unknown`

For a backend of kind `kubernetes`. A Hub deletes a pod that carries its
installation's labels and has no row in the database: such a pod is left
over from a start that failed half way. After a database was restored,
moved or copied by hand, rows are missing for pods that still run, and
those pods are somebody's instances. So after every start the Hub deletes
no pod for having no row until two things hold: the database carries the
mark that the Hub wrote at its last orderly stop (the same mark is in the
file `clean_stop.<NAME>` of the data directory), and the first complete
list of the backend's pods finds a row for each. Where a pod has no row,
nothing is deleted, and the Hub's log and `openseat admin status` say that
the sweep is shut, why, which pods were found without a row, and what to
run.

The command says what those pods are. It lists the backend's pods, and
for each one without a row:

*   `--list` prints it, with its UID, its age and its labels, and changes
    nothing. Run this first: the labels say which space and version a pod
    was made for.
*   `--stop-unknown` deletes it, with its UID as the condition, and
    prints each pod it deleted;
*   `--leave-unknown` leaves it running and records its UID, and the Hub
    never deletes it for having no row. Delete it with the cluster's own
    tools when it is no longer wanted.

One of the three must be given. `--stop-unknown` and `--leave-unknown`
print each pod and what was done with it, and give the operator's word
for the next start of the Hub. The word stands in for the mark of an
orderly stop, and for nothing else: it is one value, written to the
database and to the file `sweep_allowed.<NAME>` of the data directory,
and the next start compares the two and removes both. A database that is
restored later from a backup taken after the command carries a word that
no file matches, so the word is not heard; and a start that finds a pod
without a row at its first complete list keeps the sweep shut whatever
the word says. Nothing is changed when the list of pods was not complete
or a pod could not be deleted: run the command again.

Run it while the Hub is stopped, where the Hub runs: in a pod with the
Hub's service account, its configuration and its data directory. It opens
the database itself and fails while a Hub holds it.

```bash
openseat-hub backend sweep k8s --list --config /etc/openseat/hub.toml
openseat-hub backend sweep k8s --leave-unknown --config /etc/openseat/hub.toml
```

### `openseat-hub containers setup --print` and `openseat-hub containers recover --print`

Print the scripts that prepare a host for the `podman` backend. The Hub
never runs them and never changes the host: root reads them and runs
them. Without `--print` each command refuses and says so. See
[podman.md](./podman.md).

*   `containers setup --print` prints the set-up. Print it again and run
    it after a release changed it, or after a change of
    `storage.volumes_dir`: it changes only what is not yet so, and apps
    that run go on.
*   `containers setup --print --undo` prints its undo. It leaves the
    volumes of galaxies and names their directory.
*   `containers setup --print --network-rules` prints only the address
    rules, for this host's addresses of the moment. Run it again when an
    address of the host changes.
*   `containers recover --print` prints the command that repairs Podman's
    state after the runtime user's manager restarted.
*   `--backend <name>` names the `podman` entry of the configuration the
    script is for. It is needed when the configuration has more than one:
    without it the command says which entries there are and prints
    nothing.

```bash
openseat-hub containers setup --print --config /etc/openseat/hub.toml > podman-setup.sh
```

### `openseat-hub detect-interpreters`

Find installed Python, R, Rust and Elixir and print them as
`[[interpreters.*]]` entries for the configuration. Elixir is looked for in
`/usr`, `/usr/local` and up to two levels below `/opt`, with an Erlang and a
`MIX_HOME` from the same places. One that works with none of them is named in
a comment, with the reason for each pair of Erlang and `MIX_HOME` tried. The
search for Elixir begins nothing more after 60 seconds, and says what it left
out. Without `--image` it reads no configuration (`--config` is not used).

`openseat-hub detect-interpreters --image <NAME> [--config <FILE>]`
looks inside the image of the `[[images]]` entry `<NAME>` of the `podman`
backend instead, and prints that entry's `python` and `tools` lines for
what ran in it. An R it finds is said in a comment and not listed: the
Hub does not run R on a `podman` backend in this release. Run it as the
Hub's user. It stores nothing and pulls nothing. Its container is
waited for, and its answer read, within bounds that every program it
tries fits in; a container that meets one is `backend.image_unusable`,
and the message names the bound. See [podman.md](./podman.md#images).

### `openseat-hub rotate-keys`

```bash
openseat-hub rotate-keys --config /etc/openseat/hub.toml
```

Run while the Hub is stopped. Adds a secret-encryption key and encrypts every
stored secret value again under it: space secrets, the values the Hub made for
spaces, integrations' client secrets, connections' tokens, the secrets of push
hooks, and the addresses and secrets of notifications. Older keys stay in
`keys_dir`, so that a backup made before can still be opened.

A value that does not decrypt is left as it is, and the rest is encrypted
again. The command then ends with an error that names each such value by its
kind and its place, such as "the secret `DB_PASSWORD` of the space sales (key
2)", never the value itself. The number is that of the key it was sealed under,
in the file `secret-2.key`. This happens when the database was copied without
its keys.

If you still have such a key file, and `keys_dir` holds no file of that name,
put it there and run the command again. The command never gives a new key the
number of a missing one. Never replace a key file that is there: the Hub has
sealed other values with it. Without its key a value cannot be recovered. Set a
secret, a client secret, a hook or a notification again, or delete it; the user
of a connection connects again.

Run again while only such values are left, the command adds no further key, and
says so. It adds one again once they open, are set again or are deleted.

A value the Hub made cannot be set again. Without its key it stays, sealed and
unreadable, until its space is deleted. The application gets out without it: the space's publisher sets a secret of the
same name (`openseat secrets set SECRET_KEY_BASE`), which is used in place of
the Hub's value from then on. On a Hub that refuses secrets a plain variable of
that name in `[launch] env` does the same. See
[storage.database_unavailable](./troubleshooting.md#storagedatabase_unavailable).

```bash
openseat-hub rotate-keys --config /etc/openseat/hub.toml --agent-authority 1
openseat-hub rotate-keys --config /etc/openseat/hub.toml --agent-authority 2 [--replace]
openseat-hub rotate-keys --config /etc/openseat/hub.toml --agent-authority 3 [--replace] [--now]
openseat-hub rotate-keys --config /etc/openseat/hub.toml --compromised
```

With `--agent-authority STEP` the command rotates the authority of the
agents instead: the certificate authority among the Hub's keys
(`agent-authorities.json` in `keys_dir`, mode 0600) that issues the
certificate the Hub shows to the agent of a content pod. No secret key is
added. The rotation has three steps, and the pods keep running through
them. Run each with the Hub stopped, and start the Hub between them: a
step changes the keys, and the Hub that starts brings every agent to
them.

| Step | What it does | Refused |
| --- | --- | --- |
| 1 | Makes the new authority and keeps it beside the old one. The Hub that starts sends its certificate to every agent that answers. Repeating it changes nothing. | When the new authority already signs. |
| 2 | The Hub signs with the new authority and keeps the old one trusted. The Hub that starts opens a connection under the new one to every instance. | While an open instance has not confirmed the new authority; they are named. |
| 3 | Drops the old authority from the keys. The Hub that starts drops it from every agent, over a connection under the new one, and the agent closes the connections the old one issued. Run it again afterwards: until every agent has confirmed that it trusts the new authority alone, it names the instances that have not and exits with an error. | While an open instance has no connection under the new authority; they are named. |

"Open instance" is every row of `remote_instances` that is not closed,
whichever member holds it. `--replace` restarts the instances that have
not confirmed, as a redeployment does, which ends their sessions; `--now`
ends the exchanges that connections of the dropped authority still carry.

An agent that keeps an authority the Hub has dropped still accepts
whoever holds that authority's key, so step 3 is finished only when no
instance is named. An agent names the authorities it trusts in every
answer to a connection and to a change of them; one that names an
authority the Hub did not give it has its pod deleted
(`backend.pod_mutated`).

`--compromised` is for an authority whose key was stolen. It always makes
a new authority and drops every earlier one, also the newer one of a
rotation that was under way, since that key may have been taken with the
old one. With the Hub stopped no agent can be shown to trust the new
authority alone, so every open instance is recorded as ending with the
reason `backend.authority_rotated` and named; the Hub that starts deletes
their pods, which ends their sessions, and they start again when they are
next used. This is done before the keys change: when an instance cannot
be recorded, the keys stay as they were and the command is run again.
Until the Hub has started and deleted the pods, the stolen key can still
open connections to their agents: start the Hub at once, or delete the
pods yourself.

In this release the Hub has no kind that makes content pods, so no
instance is open and `--replace` has nothing to restart: with an open
instance that has not confirmed, the command names it and says that it
cannot restart it.

### `openseat-hub backup`

```bash
openseat-hub backup --config /etc/openseat/hub.toml /var/backups/openseat/2026-12-01
```

Write a consistent copy of the database and a copy of the keys into `<DIR>`,
which must be empty or absent. It works while the Hub runs. Every file it
writes has mode 0600. See [upgrade.md](./upgrade.md).

On PostgreSQL it writes the keys, `layout_version` and `database.toml`
(the `[database]` table, without a secret), and prints the `pg_dump`
command that copies the database, without a password. That command
writes the dump with mode 0600 and leaves out the rows of `leases`;
restoring is in
[postgres.md](./postgres.md#backup-and-restore). With a configuration
whose data directory holds `database_moved` it refuses with
`storage.database_moved`, as `rotate-keys` does.

### `openseat-hub db copy`

```bash
openseat-hub db copy --config /etc/openseat/hub.toml --to /etc/openseat/hub-postgres.toml
```

Run while the Hub is stopped. Copies the installation's SQLite database
(that of `--config`) into the PostgreSQL database of `--to`, a
configuration with `[database] kind = "postgres"`, in one transaction that
commits only when every table's count and digest are equal on both
sides. It writes `<data_dir>/database_moved`, which bars the old
configuration, as `pending` before the commit and `final` after it, and
holds the SQLite file and the target's lease until then. When the answer
to the commit is lost, it says that the copy may have committed, or not,
and the marker stays pending; run the same command again, which reads
the target and settles it. It refuses with `storage.database_in_use` while a Hub uses
either database, and refuses a target with rows or at another schema
version, and a value PostgreSQL does not store, naming its table, column
and row. Nothing secret is on the command line. See
[postgres.md](./postgres.md#moving-from-sqlite) and
[upgrade.md](./upgrade.md#moving-to-postgresql).

With `--config` on PostgreSQL and `--to` on SQLite, with the same data
directory, it copies the installation back into a new SQLite file at
`<data_dir>/hub.db`, which must not exist: move the old file aside first.
It reads PostgreSQL in one `REPEATABLE READ` transaction under the
schema's `hub` lease, makes the new file beside its place (mode 0600, the
data directory owner's), compares every table's count and digest, marks
the PostgreSQL database as left under its lease, then renames the file
into place without replacing anything. The mark names the copy by a
random id and by the SHA-256 of its file. From then on a Hub, `backup` and `rotate-keys` with
a configuration that names that database are refused with
`storage.database_moved`, from any data directory. Run again after it
stopped half way, it settles what it left and says so; when it then makes
a new copy, it first removes whatever is at `hub.db.copying`; `init-admin` and
the other commands refuse what it left rather than settle it, and name
what settles it. It settles only by the mark of its own copy: when
another copy back, from another data directory, left the database
meanwhile, it refuses with `storage.database_moved`, changes nothing, and
prints what that mark says. See
[postgres.md](./postgres.md#back-to-sqlite).
