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
*   The directory and each file must belong to root or to the Hub's user,
    and nobody else may be able to write them (no write permission for the
    group or for others). A directory that fails this is not used at all,
    and what was loaded before stays in use. A file that fails this is
    skipped.
*   A symbolic link is not followed. Copy the file into the directory.
*   At most 200 files, each at most 256 KiB.
*   A directory that does not exist means no operator types.

## Check, install, reload

Check a file before installing it. The check needs the `admin` role and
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
evaluation limits of `[content_types]`, a hard time limit, and one check at
a time. A definition that never ends or uses too much memory ends that
process and not the Hub.

Then copy the file into the directory and load it:

```bash
sudo install -o root -g root -m 0644 flask.star /etc/openseat/content-types/
openseat content-types reload
```

```text
flask.star: loaded (flask)
```

`reload` needs the `admin` role and reads the whole directory again. The Hub
is not restarted, and nothing that runs is touched: instances, runs and
open connections go on. For each file it says one of:

| Result | Meaning |
| --- | --- |
| `loaded` | The file's definition is in use from now on. |
| `unchanged` | The file is the one already loaded. |
| `skipped` | The file was not loaded; the reason follows. A definition loaded from this file before stays in use. |
| `removed` | The file is gone, and its type with it. |

The command ends with status 1 when a file was skipped. The Hub also reads
the directory when it starts; what it skips then is in its log, and
`openseat content-types list` shows it. `openseat-hub check` loads the
directory too and counts a file that does not load as a problem; run it as
the Hub's user.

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

The **unstable** part may change in a later release. A definition that uses
it is loaded, and `check`, `reload` and `content-types list` say which part
it uses:

| Part | In this release |
| --- | --- |
| `setting(type = "int" \| "bool")` | Provided. A publisher writes the value as text in `[runtime]` (`"8"`, `"true"`); the definition receives a number or a truth value. |
| `run(loopback = True)` | Provided. The run gets a loopback interface in a network namespace of its own. The built-in `quarto` type uses it. |
| `build = [step(...)]` in a plan | Not provided. A definition that uses it is refused with a message that says so. |
| `health = http_get(...)`, `warmup = http_get(...)` in `service_plan` | Not provided; refused in the same way. |
| `routing(base_path_header = ...)` | Not provided; refused in the same way. |

`routing(strip_prefix = ...)` belongs to the `host` content mode and arrives
with it.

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
*   **Errors a publisher sees.** `fail("plan.missing_package", "...")` with
    one of the `plan.*` codes of [troubleshooting.md](./troubleshooting.md)
    and a message that says what to change in the project.
*   **Detection.** `openseat init` asks every type; when several fit
    equally well, the publisher chooses with `--type`. Match on what only
    your kind of content has, such as a package in the lockfile.
*   **Version.** Raise `definition_version` when you change a file; it is
    recorded with each deployment.

## What was tested

The end-to-end tests run a real Hub with `flask.star` installed through
`reload`: the Flask fixture is deployed and served, with a WebSocket that
stays open across a reload, on the `process` backend, and in a sandboxed
unit on the `systemd` backend. The other parts tested are named in the
changelog. Not tested: the directory under the packaged unit on a normally
booted host, and any framework other than Flask with gunicorn.
