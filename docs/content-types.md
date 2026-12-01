# Content types

A content type is a definition of how to build and run one kind of content.
It is one Starlark file with two functions. `detect` says whether the type
fits a project. `plan` returns how a bundle is restored, launched and
checked. A definition reads only the bundle and the type settings, and
changes nothing.

This release loads three built-in types:

| Type | Version of the definition | Slot unit | Default `slots_per_instance` |
| --- | --- | --- | --- |
| `fastapi` | 1.0.0 | request | 50 |
| `shiny-python` | 1.0.0 | session | 20 |
| `streamlit` | 0.1.0 | session | 10 |

List what a server has:

```bash
openseat content-types list
```

Operator content types, installed beside the built-in ones, are not part of
this release.

## What all three have in common

*   **Lockfile.** The bundle must hold `uv.lock` or `pylock.toml` at its
    root. If both exist, `uv.lock` is used. A `requirements.txt` is not a
    lockfile. Without a lockfile the deployment fails with
    `plan.lockfile_missing`.
*   **Environment.** The Hub builds a virtual environment with uv from the
    lockfile: `uv venv`, then `uv sync --frozen --no-install-project
    --no-editable --compile-bytecode`. Two versions with the same lockfile
    and interpreter share one environment.
*   **Interpreter.** The type setting `python` chooses it. Without the
    setting, the Hub chooses from the interpreters the operator listed. See
    [configuration.md](./configuration.md#interpreterspython-and-interpretersr).
*   **Listening.** The instance listens on a Unix socket that the Hub names.
    The application does not choose a port.
*   **WebSocket.** All three types allow WebSocket connections.

In a launch command, `{env}` is the environment's directory, `{socket}` the
instance's socket, and `{base_path}` the path prefix of the space, which is
empty in `subdomain` mode.

Detection is used by `openseat init` only. A deployment always uses the type
that `openseat.toml` states. When several types fit, the one with the higher
priority is offered first.

## `fastapi`

**Detects**: a lockfile that lists the `fastapi` package. Priority 0.

**Needs in the lockfile**: `uvicorn`. Without it the deployment fails with
`plan.missing_package`. The definition does not check for `fastapi` itself at
deployment, so any ASGI application that uvicorn can serve works.

**Type settings**:

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `entrypoint` | text | `"main:app"` | `module:object` of the ASGI application. |
| `python` | version | unset | The Python version or constraint. |

**Launch**:

```text
{env}/bin/uvicorn <entrypoint> --uds {socket} --root-path {base_path}
```

**Readiness**: `GET /openapi.json` every 500 ms until the answer is 200 or
404.

**Slots**: one slot is one request in flight.

## `shiny-python`

**Detects**: a lockfile that lists the `shiny` package, and a file `app.py`
at the root. Priority 1.

**Needs in the lockfile**: `uvicorn`. Without it the deployment fails with
`plan.missing_package`.

**Type settings**:

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `entrypoint` | text | `"app:app"` | `module:object` of the application. |
| `python` | version | unset | The Python version or constraint. |

**Launch**:

```text
{env}/bin/uvicorn <entrypoint> --uds {socket}
```

**Readiness**: `GET /` every 500 ms until the answer is 200.

**Slots**: one slot is one browser session. A session stays on its instance.

## `streamlit`

**Detects**: a lockfile that lists the `streamlit` package. Priority 2, so it
is offered before the other two when several fit.

**Needs in the lockfile**: `streamlit`. The definition checks only that a
lockfile exists and that the entrypoint file is in the bundle. If the file is
absent the deployment fails with `plan.invalid_project_file`.

**Type settings**:

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `entrypoint` | path | `"app.py"` | The script, relative to the bundle's root. |
| `python` | version | unset | The Python version or constraint. |

**Launch**:

```text
{env}/bin/python {env}/openseat/run-streamlit.py <entrypoint> {socket}
```

`run-streamlit.py` is a script of the Hub. The Hub writes it into every
Python environment it builds. It makes Streamlit listen on the instance's
Unix socket by replacing an internal function of Streamlit. It was confirmed
with Streamlit 1.67.0 on Python 3.13 only. On a Streamlit version that lacks
that function, the instance stops at start with the message
`openseat: this Streamlit version is not supported`.

**Readiness**: `GET /_stcore/health` every 500 ms until the answer is 200.

**Slots**: one slot is one browser session.

## R types: present, not loaded

`crates/openseat-content/builtin/` also holds `shiny-r.star` and
`plumber.star`. The Hub does not load them, and `openseat content-types
list` does not show them. A project file with `type = "shiny-r"` or
`type = "plumber"` fails with `plan.unknown_type`.

They are not verified:

*   Their launch commands are placeholders. They name the scripts
    `run-shiny.R` and `run-plumber.R`, which do not exist.
*   How Shiny for R and Plumber listen on a Unix socket is an open question
    of the specification (Q7, Q11).
*   The text of `plumber.star` is not from the specification, which has none.
*   The procedure that restores an R environment with renv is written and
    has never been run: no machine it was developed on had R.

`openseat init` still recognises an R project from a Connect `manifest.json`
and can write `type = "shiny-r"` or `type = "plumber"` with `--type`. Such a
file cannot be deployed to this release.

## What the application sees

Every instance gets the variables listed in
[project-file.md](./project-file.md#launch). With `identity = "header"`, the
default, each request carries the viewer in `X-Openseat-User` and
`X-Openseat-Groups`. The Hub removes every `X-Openseat-*` header that a
client sent, and removes its own cookies and the viewer's token, before a
request reaches the application.
