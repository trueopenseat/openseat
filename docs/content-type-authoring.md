# Operator content types

An operator can add content types to a server beside the built-in ones. A
type is one Starlark file in a directory of the server. This page says where
the files go, how to check and load one, which rules a file must keep, and
what the interface promises.

The example throughout is `tests/fixtures/flask/flask.star` of the source
tree: a type for Flask applications, served by gunicorn.

## What a definition can and cannot do

A definition describes content. It names the command that starts an
instance or a run, the environment variables, the lockfile, the readiness
check and the settings a publisher may set.

It is not a way to gain rights. The command runs in the space's sandbox, as
the space's user, exactly like the command of a built-in type. A definition
cannot choose another sandbox, add paths, raise limits or name another user.
While it is loaded or evaluated it runs nothing and reads nothing but the
bundle: Starlark scripts have no access to files, the network or the clock.

The operator is trusted all the same: a definition decides which program of
the environment or of the host the space's user runs. Install only files you
have read.

## Where the files go

`content_types.dir` in `hub.toml` names the directory. The default is
`/etc/openseat/content-types`, which the package creates for root.

*   One type per file. A file is named `<something>.star`: letters of the
    English alphabet, digits, `.`, `_` and `-`, starting with a letter or a
    digit, at most 100 characters. Other files and hidden files are ignored.
*   The directory, every directory above it up to `/`, and each file must
    belong to root or to the Hub's user, and nobody else may be able to
    write them (no write permission for the group or for others). So the
    directory cannot be below `/tmp` or in the home directory of another
    user: whoever can write a directory on the way can put other
    definitions in its place. A directory that fails this is not used at
    all, and what was loaded before stays in use. A file that fails this
    is skipped.
*   The Hub's user is trusted here beside root, because a process of that
    user can already do everything the Hub can: it reads the Hub's keys
    and database and speaks to the helper. The package makes the directory
    root's, which also keeps a fault in the Hub from changing a
    definition.
*   No symbolic link is followed: not for a file, not for the directory,
    and not for a directory on the way to it. Name the real path in
    `content_types.dir`, and copy files into the directory.
*   At most 200 files, each at most 256 KiB. Further files, in the order of
    their names, are reported and not read.
*   A directory that does not exist means no operator types.

## Check, install, reload

Check a file before installing it. The check needs `server.content_types.manage` and
installs nothing:

```bash
openseat content-types check flask.star
openseat content-types check flask.star --project ./my-flask-app
```

Without `--project` the check reports errors, with the line where one is
known, and the declaration. With `--project` it also runs `detect` and
`plan` on that directory, as a deployment would, and prints the plan. The
command ends with status 1 when there are errors.

The server evaluates the text in a separate short-lived process with the
evaluation limits of `[content_types]`, a hard time limit, a limit on its
address space, and one check at a time. A definition that never ends, nests
too deeply or asks for too much memory ends that process and not the Hub,
and the check says which it was. A few checks may wait for their turn; a
further one is told to come back later.

Where the Hub cannot limit the memory and processor time of that process,
the check is refused, unless `content_types.check_without_limits` is set.
The packaged service can; `openseat-hub check` says when a host cannot.

Then copy the file into the directory and load it:

```bash
sudo install -o root -g root -m 0644 flask.star /etc/openseat/content-types/
openseat content-types reload
```

```text
flask.star: loaded (flask)
```

Where several nodes serve one database, the definition files are the same on
every node, and the nodes are compared in them (their names and a digest of
each text). To change a definition in a cluster, change the file on every
node, then reload the first node with `openseat content-types reload
--first` (the event `content_types.reload_first` is recorded), and then
reload each of the others with a plain `reload`: it goes through where
another active node already has the same files, and is refused with
`node.mismatch` where none has. Until the last node has reloaded the nodes
differ in the definitions, and a node that starts meanwhile joins only if it
has the files of the oldest active member. A member that crashed and is
still `active` counts with its old files until it is declared gone; `--first`
goes past it.

`reload` needs `server.content_types.manage` and reads the whole directory again. The Hub
is not restarted, and nothing that runs is touched: instances, runs and
open connections go on. For each file it says one of:

| Result | Meaning |
| --- | --- |
| `loaded` | The file's definition is in use from now on. |
| `unchanged` | The file is the one already loaded. |
| `skipped` | The file was not loaded; the reason follows. A definition loaded from this file before stays in use. |
| `removed` | The file is gone, and its type with it. |

A file that is new or changed is first evaluated in a separate process, as
a check is, and by the Hub itself only after it loaded there. A file whose
evaluation ends that process is skipped with the reason, at a reload and
when the Hub starts; the Hub goes on.

The command ends with status 1 when a file was skipped. The Hub also reads
the directory when it starts; what it skips then is in its log, and
`openseat content-types list` shows it to an administrator. Other users see
the types and not the names of the server's files or their errors.
`openseat-hub check` loads the directory too and counts a file that does
not load as a problem. It judges the owners of the files by the Hub's user,
which it takes to be the owner of the Hub's data directory, whoever runs
the check.

## Rules at load

A file is skipped when:

*   it cannot be read, is not UTF-8, or has an error in its text or its
    declaration;
*   its `api_version` is not one this release supports (only `1`);
*   it names a built-in type. An operator type cannot replace a built-in
    one;
*   another file names the same type. Both are skipped;
*   its `kind` (`service` or `job`) differs from the kind of the spaces
    that already use the type. Delete those spaces first, or keep the kind.
    The same rule is held when a space is deployed: a plan of another kind
    than the space has fails with `plan.script_error`;
*   its text nests too deeply: an expression of more than 100 levels
    (brackets inside brackets, or one chain of that many operators), a
    line indented by more than 100 characters, or an `if` with more than
    100 `elif` branches. The built-in definitions keep the same bounds.

### A name that a later release takes

A later release of the Hub may bring a built-in type with the name of one
of your types. Your file is then refused at the first start after the
upgrade, and the spaces of that name are deployed with the built-in
definition from then on; the versions they run keep the plans they have.
The reload report and `openseat-hub check` say so. To keep your own
definition, give it another name and move the spaces to it by deploying
them as new spaces. Names with a prefix of your organisation, such as
`acme-flask`, do not meet this. See [upgrade.md](./upgrade.md).

## What a change means for spaces

A plan is made when a version is deployed, and stored with the version.
Running spaces never evaluate a definition again.

*   A changed definition applies to deployments from the reload on.
    Versions already deployed, and a rollback to one, keep the plan they
    were deployed with.
*   A removed definition leaves its spaces serving. A new deployment of
    such a space fails with `plan.unknown_type`, and `openseat status` says
    that the server no longer has the type. Put the file back and reload to
    deploy again.

## The interface

A file calls `content_type(...)` once and defines `detect(bundle)` and
`plan(ctx)`. The built-in definitions and `flask.star` are the examples; the
reference is the specification of `api_version = 1`.

From this release, `api_version = 1` is a promise for the **stable** part:
later releases may add to it and will not remove or change it. The stable
part is what the built-in types and the Flask fixture use:

*   `content_type(name, api_version, definition_version, kind, slot_unit?,
    settings?)` with `kind = "service"` or `"job"`;
*   `setting(type = "string" | "version" | "path", ...)`;
*   `match(...)`, `fail(code, message)`, the `bundle` object and `ctx`
    (`ctx.bundle`, `ctx.settings`, `ctx.platform`, `ctx.platform.tools`);
*   `service_plan(environment, launch, readiness, routing?, defaults?)`,
    `launch(command, env?, listen)`, `unix_socket()`, `http_get(...)`,
    `routing(websocket)`, `capacity(...)`;
*   `job_plan(environment, run, outputs?, run_on_deploy?, defaults?)`,
    `run(command, env?, workdir?)`, `outputs(index?)`;
*   the environments `python_uv(...)`, `r_renv(...)` and
    `no_environment()`;
*   the placeholders `{env}`, `{bundle}`, `{socket}`, `{output}`,
    `{base_path}` and `{tool:<name>}`.

Added in stage 3d, as part of the stable part:

*   `ctx.params`: a dict from the name of each declared parameter to its
    type, `"string"`, `"integer"`, `"number"`, `"boolean"` or `"date"`.
    Empty without `[params]`. A definition sees no value: values are given
    to each run.
*   `job_plan(params = ...)`: `params_env()` gives each run one variable
    per parameter, `OPENSEAT_PARAM_<name>`; `params_file()` writes the
    values as one JSON object to `.openseat-params.json` at the top of the
    run's working copy, and needs `run(workdir = "copy")`. Absent, the
    type takes no parameters.
*   the placeholder `{params}`: the path of that file. Only with
    `params_file()`, and only in a run's command or variables.
*   `fail("params.invalid", ...)`: a definition may refuse the
    declarations.

State a delivery only when `ctx.params` is not empty, as the built-in
types do: then a space without `[params]` keeps the plan it had. A type
whose plan states no delivery, or a service, while the project file
declares parameters, fails with `params.invalid`. A plan that names
`{params}` while none are declared fails with `plan.script_error`.

The **unstable** part may change in a later release. A definition that uses
it is loaded, and `check`, `reload` and `content-types list` say which part
it uses:

| Part | In this release |
| --- | --- |
| `setting(type = "int" \| "bool")` | Provided. A publisher writes the value as text in `[runtime]` (`"8"`, `"true"`); the definition receives a number or a truth value. |
| `setting(type = "string", allow_empty = True)` | Provided. The publisher may set the text to nothing (`""`), which is otherwise refused, and the default may be empty. For a setting whose empty text turns something off, such as `assets` of the built-in `elixir` type. |
| `run(loopback = True)` | Provided. The run gets a loopback interface in a network namespace of its own. The built-in `quarto` type uses it. |
| `build = [step(...)]` in a plan | Provided; see below. |
| `health = http_get(...)`, `warmup = http_get(...)` in `service_plan` | Provided; see below. |
| `before_start = [...]` in `service_plan` | Only for the built-in type `elixir`. A plan of any other type that gives it ends with `plan.script_error`. |
| `routing(base_path_header = ...)` | Provided; see below. |
| `prebuilt_binary(path = ...)` | An environment that is one finished program of the bundle. The Hub checks the file and copies it to `{env}/bin/<name>`, where `<name>` is the last part of `path`. The first word of the command must be that copy, or the deployment ends with `plan.script_error`. It runs on a `systemd` or `process` backend, where the operator and the account's role allow it: see [`binary.not_allowed`](troubleshooting.md#binarynot_allowed). |
| `rust_cargo(bin = ..., lockfile = "Cargo.lock", package = None, features = "", default_features = True, profile = "release", rust = None, vendor = None)` | An environment that is one Rust program, built by Cargo from the `Cargo.lock` at the top of the bundle and placed at `{env}/bin/<bin>`. `features` is one text of names separated by commas. `rust` is a version, a constraint such as `>=1.85`, `stable`, `beta` or `nightly-YYYY-MM-DD`; `None` is the newest release listed. `vendor` is a directory of the bundle with the vendored sources. It is built on a `systemd` or `process` backend only. |
| `elixir_mix(lockfile = "mix.lock", elixir = None, tool_versions = None, release = None, assets = None)` | An environment that is the release of one Elixir project, built by Mix from the `mix.lock` at the top of the bundle; see below. This release plans it and does not build it yet: a deployment ends with `plan.tool_unavailable`. |
| `ctx.platform.elixir` | Provided. The versions of the toolchains under [`[[interpreters.elixir]]`](./configuration.md#interpreterselixir), as a list of texts. |
| `ctx.platform.rust` | Provided. The versions of the toolchains under [`[[interpreters.rust]]`](./configuration.md#interpretersrust), as a list of texts. |
| `ctx.settings_given` | Provided. The names of the settings that the project's `[runtime]` sets, sorted, also where the value is the default. |

### `elixir_mix(...)`: the release of an Elixir project

Every argument may be left out, and each is given by its name.

*   `elixir`: the version the project's settings ask for: a version such as
    `1.18` or a constraint such as `>=1.17, <2`.
*   `tool_versions`: the version that the project's `.tool-versions` gives
    for `elixir`, such as `1.18.2-otp-27`. It is that one word and not the
    text of the file; anything else is refused with
    `plan.invalid_project_file`. `elixir` wins over it. Without either, the
    newest Elixir listed builds the project.
*   `release`: the release to build, for a project that defines several. A
    lower-case letter, then up to 63 lower-case letters, digits or `_`.
*   `assets`: the Mix task that builds the assets, such as `assets.deploy`.
    The same characters and `.`. `None` or `""` runs none. A `release` or an
    `assets` that breaks its rule is refused with
    `plan.invalid_project_file`.

It takes no build steps, and it is built on a `systemd` or `process` backend
only. The build does not copy `openseat.toml`, `deps/` and `_build/` at the
top of the bundle, or a directory named `.git`.

A definition reads `.tool-versions` itself. This function gives the word for
`elixir`: a `#` begins a comment, and of several versions on the line the
first counts.

```python
def _tool_versions(bundle):
    text = bundle.text(".tool-versions")
    if text == None and not bundle.has(".tool-versions"):
        return None
    if text == None or len(text) > 65536:
        fail("plan.invalid_project_file",
             "`.tool-versions` is not a text of at most 64 KiB")
    for line in text.splitlines():
        words = line.split("#")[0].split()
        if len(words) > 1 and words[0] == "elixir":
            return words[1]
    return None
```

An instance and a run get these variables besides the common ones. `PATH`
(`{env}/bin` and the system's directories), `RELEASE_DISTRIBUTION=none` and
`ERL_CRASH_DUMP_BYTES=0` are fixed. `LANG=C.UTF-8`, `PHX_SERVER=true` and
`PHX_HOST`, which is the host of `OPENSEAT_URL` without its port, are
defaults: the plan, the server and the space can set others. An instance also
gets `RELEASE_TMP`, a private directory that goes with it and that nobody can
set. The script `{env}/bin/openseat-release` makes the directory, so start the
release with it.

### `health`: a check while the instance serves

```python
health = http_get(path = "/healthz", expect_status = [200],
                  interval = "10s", timeout = "2s"),
```

After an instance is ready, the Hub sends this request to it at the
interval, between 1 s and 1 h; the timeout is at most 60 s. An answer with
another status, no answer in time or a refused connection is a failure,
recorded as the event `instance.health_check_failed`. After
`health_failures` failures in a row (a setting of the space's `[capacity]`
table, 3 unless set) the instance is stopped as failed, with the cause
`unhealthy`, and the dispatcher starts another as it does after a crash.
It gets no further request. If it was answering one, it is asked to end
and has the space's `stop_grace` to finish; otherwise it is ended at once.
One good answer starts the count again. An instance that is draining is no
longer asked. `readiness` is still what decides when a new instance gets
requests; a plan without `health` is not asked anything once it is ready.

The path of `readiness`, `health` and `warmup` starts with one `/`, has at
most 1024 bytes and only visible ASCII characters; write others
percent-encoded (`/caf%C3%A9`). An instance that is to be stopped while one
of these requests is unanswered is stopped at once; the request is given
up.

### `warmup`: one request before the first one of a visitor

```python
warmup = http_get(path = "/warm", expect_status = [200], timeout = "30s"),
```

Sent once to each new instance, after its readiness check passed and
before it gets a request. The timeout is at most 10 minutes, and never
longer than what is left of the space's `startup_timeout`; `interval`
has no meaning here and is refused. If the answer is not the expected one,
the instance is stopped and counts as one that failed to start: the event
is `instance.warmup_failed`, the error of the deployment or of the start
is `instance.readiness_timeout` with the cause `warmup_failed`. A space
cannot set or change the warm-up in its project file.

### `routing(base_path_header = ...)`: the prefix in a header

```python
routing = routing(websocket = True, base_path_header = "X-Script-Name"),
```

The Hub sets this header on every request it sends to the instance: the
space's path prefix (`/s/<space>`) where spaces are served under a path,
and an empty value where a space has a host of its own. A value the
visitor sent under that name is replaced. The name must be an ordinary
header name of at most 64 bytes. Refused, when the definition is loaded,
are headers with a meaning of their own (`Host`, `Cookie`, `Authorization`,
`Content-Length` and the like), those the Hub sets or reads
(`X-Forwarded-*`, `X-OpenSeat-*`, `X-Request-Id`, `X-Real-IP`, `Sec-*`,
`Proxy-*`), and those that say who is asking (`X-Remote-*`, `Remote-*`,
`X-Auth-*`, `X-User*`, `X-WebAuth-*`).

### `build = [step(...)]`: commands after the restore

```python
build = [
    step(command = ["{env}/bin/python", "{bundle}/prepare.py", "{env}/data"],
         env = {"PREPARE_MODE": "full"}),
],
```

The steps run in order after the packages are restored, in the same
sandbox as the restore: as the build user, without the space's secrets,
with the bundle readable and not writable, with the environment writable,
and with the network a restore has. Both a `service_plan` and a
`job_plan` may have steps; a plan with `no_environment()` may not.

*   At most 8 steps, 64 arguments per step, 4096 bytes per argument and 32
    variables per step. The 4096 bytes are counted after `{env}` and
    `{bundle}` are replaced, each taken as 512 bytes long, which is the
    most the directories may be: what `content-types check` accepts is
    not refused for its size later.
*   A step knows the placeholders `{env}` and `{bundle}` only. Its program,
    the first argument, must begin with `{env}/`, `{bundle}/` or `/usr/`.
*   A variable of `env` may not be one the build sandbox sets or the
    restore tools read: `PATH`, `HOME`, `TMPDIR`, `LANG`, `USER`,
    `CURL_CA_BUNDLE`, a name that ends in `_PROXY`, or one that begins
    with `LD_`, `UV_`, `PIP_`, `RENV_`, `R_`, `SSL_CERT_` or `OPENSEAT_`.
    Such a name is refused when the plan is made.
*   What a step writes belongs in the environment (`{env}`). The
    environment of a plan with steps is built for its space alone and for
    this bundle: its key covers the steps, the space and the bundle, so it
    is not shared with another space and is built again for a new bundle,
    also when the lockfile is the same.
*   A step that ends with a status other than 0 fails the deployment with
    `restore.package_build_failed`. The publisher's message and the build
    log name the step by its number and the name of its program, never by
    its command: a command, and a script written into one, is text of
    your definition and may hold what a publisher should not read. The
    Hub's log has the commands of each deployment's steps. What a step
    itself prints goes to the build log, which the publisher reads.

On the `process` backend, which is for development, a step runs as the
Hub's user without a sandbox, like the restore itself.

`routing(strip_prefix = False)` is for an application that wants the path
as the browser wrote it. Where spaces are served under a path, the proxy
removes the space's prefix from the request path and states it in
`X-Forwarded-Prefix`; with `strip_prefix = False` the prefix stays in the
path. On a host of its own a space has no prefix, and the setting changes
nothing. It was tested in the proxy's own tests only, not with a deployed
operator type.

There is no TCP listen mode. A service must listen on the Unix socket
`{socket}`; a framework that can only listen on a TCP port cannot be
described by a definition alone. The built-in `streamlit` type shows what
that takes.

## Notes for authors

*   **The socket's permissions.** An instance starts with the file mode
    mask 007, so that the socket it makes is open to the Hub and the space
    and to nobody else. Some servers set a mask of their own before they
    make the socket: gunicorn sets 0 unless told otherwise, which is why
    `flask.star` passes `--umask 0o007`. Check the mode of
    `/run/openseat/i/<instance>/s` after the first deployment of a
    new type; it must not be writable by others.
*   **What a publisher sees of a fault in your definition.** When `plan`
    fails with an error of the definition itself, the publisher gets the
    first line of the error and not the lines of your file; the whole is in
    the Hub's log, and `openseat content-types check <file> --project
    <dir>` shows it to you.
*   **Values built at run time.** The bounds on nesting are checked on the
    text. A `plan` or `detect` that builds a value inside itself many
    thousand times in a loop uses up the stack of the process that
    evaluates it. That process is a child of the Hub, started for the
    call (see below): the deployment fails with `plan.script_limit`, and
    the Hub and the other types go on.
*   **Errors a publisher sees.** `fail("plan.missing_package", "...")` with
    one of the `plan.*` codes of [troubleshooting.md](./troubleshooting.md)
    and a message that says what to change in the project.
*   **Detection.** `openseat init` asks every type; when several fit
    equally well, the publisher chooses with `--type`. Match on what only
    your kind of content has, such as a package in the lockfile.
*   **Version.** Raise `definition_version` when you change a file; it is
    recorded with each deployment.

## Where a definition is evaluated

The Hub never evaluates an operator's definition for the first time in its
own process, and never calls its `detect` or `plan` there:

*   The new or changed files of a start or a reload are loaded by one
    child process of the Hub, all of them. The child answers after each
    file, and each file has the time of one check (four times
    `eval_timeout` and 5 s: 13 s unless set). A file at which the child
    ends or stops answering is the one refused, and a new child goes on
    with the files after it.
*   Every call of `plan`, at a deployment, runs in a child process, with
    the evaluation limits of `[content_types]`, a hard time limit and,
    where the Hub may set them, limits on address space and processor
    time. The child lists and reads the unpacked bundle itself. The Hub
    checks the plan the child answers once more before it uses it.
*   A detection (`openseat init`, `POST /api/v1/content-types/detect`)
    asks all the operator's types in one child, and each in a child of
    its own if that one ends.
*   Deployments and detections have places of their own: four plans and
    two detections run at a time, and neither waits for the other or for
    `content-types check`, which has a turn of its own. A plan waits for a
    place for at most 30 s. When a deployment is cancelled or runs out of
    time, the child that plans it is ended and its place is free at once.
*   Detection is open to every user who may read, so it is bounded: two
    detections run, four wait, and one user has at most two that run or
    wait. A further request is answered at once with `auth.throttled`
    (HTTP 429) and `Retry-After`; the CLI's user tries again.

The Hub loads the directory before it starts to serve. A file that hangs in
a way the evaluator cannot interrupt therefore delays the start by the time
of one check, 13 s unless `eval_timeout` is set, for each such file; all
other files take milliseconds.

The built-in types are part of the release and are evaluated in the Hub's
process, as before.

A child that ends, is stopped at the time limit or answers with more than
16 MiB gives `plan.script_limit`; one that cannot be started gives
`plan.script_error`. The message names the type and its file.

Measured on the development machine, with the optimized program
(`--release`): `plan` of the Flask definition in a child takes 14 ms, which
is what a deployment of an operator's type takes longer than before; a
reload of 50 new definitions takes 65 ms, and of the same 50, unchanged,
1 ms. With the unoptimized program the figures are 51 ms, about 400 ms and
5 ms.

## What was tested

The unstable parts: a Flask fixture (`tests/fixtures/flask-checked`) is
deployed to a real Hub on the `process` backend with a warm-up, a health
check, a base path header and, in a second type, a build step. The tests
see the warm-up request arrive once and before the first request of a
visitor; an instance that starts to fail its health check replaced after
`health_failures` failures; the header with the prefix under
`content.mode = "same-origin"` and empty on a host of its own, and a value
the visitor sent replaced; the build step run after the restore with its
variable, reading the bundle and writing into the environment, and a
failing step failing the deployment with its number. On the `systemd`
backend one test runs a build step in the real build unit and checks its
user, that the bundle cannot be written and that the host's directories
are not there. Another runs the warm-up and the health check of
`flask-checked.star` against sandboxed units: the warm-up arrives once,
after readiness and before the first request of a visitor; health checks
repeat; when the application turns unhealthy while it answers a slow
request, that request is answered to its end (the instance is asked to
end and given `stop_grace`), and another unit, warmed up like the first,
takes its place. Without the stop grace the same test sees the visitor get
`502` (`instance.lost`). The dispatcher's handling of warm-up and health
failures is also tested against a fake backend, and the helper's unit
properties for steps in unit tests.

Not tested for the unstable parts: build steps of an R type (the rules are
the same; no fixture runs one), a step that uses the network, and the base
path header in `content.mode = "host"` beyond the proxy's own tests.

The end-to-end tests run a real Hub with `flask.star` installed through
`reload`: the Flask fixture is deployed and served, with a WebSocket that
stays open across a reload, on the `process` backend, and in a sandboxed
unit on the `systemd` backend. They also install files that would end the
process evaluating them (100 000 nested brackets, a chain of 100 000 terms,
a value built inside itself, one expression asking for 16 GiB) and find
them reported at start, at a reload, by `content-types check` and by
`openseat-hub check`, with the Hub still running. The other parts tested
are named in the changelog.

Not tested: the directory under the packaged unit on a normally booted
host, the kernel ending a child for memory under the packaged unit
(`OOMPolicy=continue` was accepted by systemd 255 and the limits were seen
to hold under the unit's system call filter), and any framework other than
Flask with gunicorn.
