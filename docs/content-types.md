# Content types

A content type is a definition of how to build and run one kind of content.
It is one Starlark file with two functions. `detect` says whether the type
fits a project. `plan` returns how a bundle is restored, launched and
checked. A definition reads only the bundle and the type settings, and
changes nothing.

This release loads fourteen built-in types. Seven are services, which keep
instances running:

| Type | Version of the definition | Slot unit | Default `slots_per_instance` |
| --- | --- | --- | --- |
| `elixir` | 1.0.0 | session | 100 |
| `fastapi` | 1.0.0 | request | 50 |
| `plumber` | 0.1.0 | request | 1 |
| `shiny-python` | 1.0.0 | session | 20 |
| `shiny-r` | 1.0.0 | session | 20 |
| `rust` | 1.1.0 | request | 100 |
| `streamlit` | 0.1.0 | session | 10 |

Seven are jobs, which run to completion; see [Job types](#job-types) and
[jobs.md](./jobs.md):

| Type | Version of the definition | What it is |
| --- | --- | --- |
| `script-python` | 1.0.0 | A Python script. |
| `script-r` | 1.0.0 | An R script. |
| `script-bash` | 1.0.0 | A shell script. |
| `script-rust` | 1.1.0 | A Rust program. |
| `quarto` | 1.0.0 | A Quarto document or project, rendered to HTML. |
| `rmarkdown` | 1.0.0 | An R Markdown document, rendered to HTML. |
| `static` | 1.0.0 | Finished files, such as HTML pages, served as they are. |

List what a server has:

```bash
openseat content-types list
```

An operator can install further types beside these; the list then shows
them with the origin `operator`. See
[content-type-authoring.md](./content-type-authoring.md).

## What the three Python types have in common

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

The two R types are described under [R types](#r-types).

Every service instance gets `OPENSEAT_SOCKET`, the path of the Unix socket
the instance serves on; it is the same as `{socket}`.

In a launch command, `{env}` is the environment's directory, `{socket}` the
instance's socket, and `{base_path}` the path prefix of the space, which is
empty in `subdomain` mode.

In [`host` mode](./addresses.md#the-host-mode) and in
[same-origin mode](./configuration.md#same-origin-mode) a space is served
under a path prefix, `/s/<space>` or `/<alias>`. The Hub removes that prefix
before it asks the application, and states it in `X-Forwarded-Prefix`,
`OPENSEAT_BASE_PATH` and `{base_path}`.

A definition says how its type is served with the arguments of `routing()`:
`strip_prefix` (default `True`: the Hub removes the prefix) and
`path_prefix` (default `True`: the type can be served under a prefix). A
type with `path_prefix = False` is deployed in `subdomain` mode only;
elsewhere its deployment fails with `plan.mode_unsupported`. Every built-in
type keeps both defaults.

What was tried:

| Type | Under a prefix |
| --- | --- |
| `fastapi` | Works. uvicorn gets the prefix as `--root-path`, so the generated `/docs` page and the `servers` entry of `/openapi.json` name it. Tested with the client and plain requests. |
| `shiny-python` | Works without being told the prefix: the page uses relative addresses. Tested in Chromium, WebSocket included, in same-origin mode and in `host` mode over TLS: every file the page loads is under the prefix. |
| `streamlit` | Works without being told the prefix: the page finds its scripts and `_stcore/stream` relative to its own address. Tested in Chromium with the fixture's one page, in same-origin mode and in `host` mode over TLS; `server.baseUrlPath` is not set. |
| `shiny-r` | Works without being told the prefix: the page uses relative addresses. Tested in `host` mode with requests as a browser sends them, WebSocket included; not in a browser. |
| `plumber` | Works: the router is asked without the prefix. Tested in `host` mode with plain requests. Plumber's documentation pages are not served. |
| `elixir` | A Phoenix project works after four small changes, which are [below](#elixir) under "Under a path". Without them it loads none of its files. Tested in Chromium in same-origin mode over TLS, with LiveView over a WebSocket and by long polling; not tried in `host` mode. |
| `rust` | The program is asked without the prefix, and builds its own links from `OPENSEAT_BASE_PATH`. Tested in `host` mode with plain requests. |
| `quarto`, `rmarkdown` | The rendered files refer to each other with relative addresses. Tested in `host` mode with a Quarto document: every file the page names loads under the prefix. |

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

## R types

`shiny-r` and `plumber` have this in common:

*   **Lockfile.** The bundle must hold `renv.lock` at its root, written with
    `renv::snapshot()`. Without it the deployment fails with
    `plan.lockfile_missing`. Only packages from a repository are restored;
    a package from GitHub or a local file fails with
    `restore.unsupported_source`.
*   **Environment.** The Hub installs renv, in the version
    `tools.renv_version` names, into a library of the build, and runs
    `renv::restore(lockfile = "renv.lock", library = "{env}/library",
    prompt = FALSE, clean = TRUE)`. Packages come from `repositories.r`,
    whatever repository the lockfile names. The cache is private to the
    build and the library holds real files, no links. Packages installed on
    the host are hidden from the build and from the instance. Two versions
    with the same lockfile and interpreter share one environment.
*   **Repository.** `repositories.r` has no default. Until the operator sets
    it, an R deployment fails with `restore.repository_denied`. See
    [configuration.md](./configuration.md#repositories).
*   **Interpreter.** The type setting `r` chooses it; `openseat init` writes
    the version `renv.lock` records. `Rscript` must be in the same directory
    as the `R` the operator listed.
*   **Start.** R is started with `--vanilla`: the bundle's `.Rprofile`,
    `.Renviron`, `.RData` and `renv/activate.R` are not read. Code that
    relied on them must move into the application.
*   **Listening.** The instance listens on a Unix socket that the Hub names.

They were confirmed with R 4.3.3, shiny 1.8.0, plumber 1.2.1, httpuv 1.6.14
and renv 1.0.3, the versions Ubuntu 24.04 ships. Other versions have not
been run.

## On the `systemd` backend

The host tests (`scripts/host-tests.sh`, test program `e2e_systemd`) deploy
the fixture of every built-in type through the `systemd` backend and ask
it through the Hub:

| Type | What the test asks | Found |
| --- | --- | --- |
| `fastapi` | JSON answers; the Hub is killed and finds the unit again. | Works. |
| `shiny-python` | The page and a computed value over a WebSocket, before and after the Hub is killed. | Works. |
| `streamlit` | The page and `/_stcore/health`. | Works. `run-streamlit.py` binds the socket itself; it gets the unit's file mode mask, so only the space's group and the Hub may connect. |
| `shiny-r` | The page, `shared/shiny.min.js`, a computed value over a WebSocket; the bundle's `.Rprofile` did not run. | Works. httpuv makes the socket with the unit's mask. |
| `plumber` | JSON answers and the router's own 404. | Works. |

What holds for every one of them there:

*   The environment is built in a build unit with an empty network
    namespace. uv and R (libcurl) reach the repositories through the
    Hub's build proxy and nothing else; the proxy's
    `repositories.allowed_hosts` is the whole policy. R packages with C
    and C++ code are compiled inside the unit; that needs the compilers
    and libraries on the host, under `/usr`.
*   The instance runs as the space's user with an empty root, in a
    network namespace of its own. R is visible there because `/usr` and
    `/etc/R` are; an interpreter outside `/usr` is shown with its
    installation directory.
*   The socket is `/run/openseat/i/<instance>/s`, far below the 107 bytes
    a socket's path may have.
*   httpuv and Streamlit do not remove their socket when they are
    stopped. The helper removes it with the rest of the runtime
    directory. (It used to log every such stop as `suspicious`; a socket
    under the instance's own socket name is now expected, and anything
    else an instance leaves is still logged.)

Where this was run, and where not yet: see
[packaging/README.md](../packaging/README.md#status). The Streamlit
fixture needs Python 3.13 or newer; the R tests need R and a repository
that holds the fixtures' package versions, and fail on a host without R
unless `OPENSEAT_SKIP_R_TESTS=1` skips them by name.

### `shiny-r`

**Detects**: `renv.lock` with `app.R`, or with `ui.R` and `server.R`, at the
bundle's root. Priority 1.

**Needs in the lockfile**: `shiny`. Without it the deployment fails with
`plan.missing_package`.

**Type settings**:

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `appdir` | path | `"."` | The directory that holds `app.R`, or `ui.R` and `server.R`. |
| `r` | version | unset | The R version. |

**Launch**:

```text
{r}/Rscript --vanilla {env}/openseat/run-shiny.R <appdir> {socket}
```

`run-shiny.R` is a script of the Hub, written into every R environment it
builds. It calls `shiny::runApp` with the socket's path as the port, which
is how Shiny is told to listen on a Unix socket.

**Readiness**: `GET /` every second until the answer is 200.

**Slots**: one slot is one browser session. A session stays on its instance.
A browser whose WebSocket drops gets a new session when it connects again:
Shiny does not resume the old one, and what the session held is gone.

### `plumber`

**Detects**: `plumber.R` at the bundle's root and a `renv.lock` that lists
the `plumber` package. Priority 0.

**Needs in the lockfile**: `plumber`. The entrypoint file must be in the
bundle; if it is absent the deployment fails with
`plan.invalid_project_file`.

**Type settings**:

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `entrypoint` | path | `"plumber.R"` | The file that defines the API. |
| `r` | version | unset | The R version. |

**Launch**:

```text
{r}/Rscript --vanilla {env}/openseat/run-plumber.R <entrypoint> {socket}
```

`run-plumber.R` is a script of the Hub. Plumber's own `run` listens on TCP
only, so the script hands the router to httpuv, which listens on the socket.
The documentation pages that `run` adds (`/__docs__/`, `/openapi.json`) are
not served. The working directory is the directory of the entrypoint.

**Readiness**: `GET /` every second until the answer is 200 or 404.

**Slots**: one slot is one request in progress, and the default is one slot
per instance, because R serves one request at a time. WebSocket connections
are not allowed.

## `rust`

A Rust web program, built by Cargo from `Cargo.lock`. It is built on a
`systemd` or `process` backend; on another one a deployment ends with
`plan.tool_unavailable`.

**A first application.** The operator has listed a
[Rust toolchain](./configuration.md#interpretersrust). Make a project:

```bash
cargo new hello && cd hello
cargo add axum
cargo add tokio --features macros,net,rt-multi-thread,signal
```

and write `src/main.rs`:

```rust
use axum::{Router, http::HeaderMap, routing::get};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};

async fn hello(headers: HeaderMap) -> String {
    let user = headers.get("x-openseat-user").and_then(|v| v.to_str().ok());
    format!("Hello, {}!\n", user.unwrap_or("stranger"))
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let socket = std::env::var("OPENSEAT_SOCKET").expect("OPENSEAT_SOCKET is not set");
    let mut stop = signal(SignalKind::terminate())?;
    let app = Router::new().route("/", get(hello));
    axum::serve(UnixListener::bind(socket)?, app)
        .with_graceful_shutdown(async move {
            stop.recv().await;
        })
        .await
}
```

The Hub names the socket, and sends `SIGTERM` before it stops an instance:
the program then ends the requests it has, within `stop_grace`. Try it on your
machine with `OPENSEAT_SOCKET=/tmp/hello.sock cargo run`, and in another
terminal `curl --unix-socket /tmp/hello.sock http://localhost/`. Then:

```bash
openseat init      # detects rust, writes openseat.toml
openseat deploy    # sends the source, builds it on the server, starts it
```

The first build compiles every crate. A later deployment of the same source,
such as one that changes only `openseat.toml`, builds nothing. One of changed
source compiles every crate again, unless the operator has turned on the
[cache](./configuration.md#cache).

*   **Detects:** a `Cargo.toml` whose `[dependencies]` name `axum`,
    `actix-web`, `warp`, `poem`, `salvo` or `hyper`, by the name of the
    dependency or by its `package` key. The package at the top and the
    members of `[workspace] members` are read; `exclude` is not. The
    lockfile is not read.
*   **Needs:** `Cargo.toml` and `Cargo.lock` at the top of the bundle.
    Without them: `plan.lockfile_missing`. A workspace with no package of
    its own needs `package`; a package with more than one program needs
    `bin`. Otherwise: `plan.invalid_project_file`, which lists the choices.
*   **Runs:** `{env}/bin/<bin>`. The program listens on the Unix socket
    named by the variable `OPENSEAT_SOCKET`.
*   **Settings in `[runtime]`:** `package`, `bin`, `features` (names
    separated by commas), `default_features` (`true` or `false`),
    `profile` (`release` by default; `test` and `bench` are refused),
    `rust` (the toolchain), `vendor` (a directory of the bundle) and
    `health`. Without `rust` the toolchain is the `channel` of
    `rust-toolchain.toml` or `rust-toolchain`, else the `rust-version` of
    the package, else the newest one listed.
*   **The build:** `cargo fetch --locked`, then `cargo build --frozen`. Build
    scripts and procedural macros run in the second step only, which has no
    network on a `systemd` backend: one that downloads something fails there.
    `target/` at the top, every `.cargo/` directory and `openseat.toml` are not
    part of the build, so settings in `.cargo/config.toml` have no effect. A
    symbolic link in the source is refused. What a build can reach is in
    [security-review.md](./security-review.md#a-rust-build-what-it-may-reach).
*   **Crates** come from crates.io, or the mirror the operator chose, from Git
    over `https` and from the registries the operator lists. To build without
    them, run `cargo vendor vendor` and set `vendor = "vendor"`.
    The `.cargo/config.toml` that `cargo vendor` asks for is not needed.
*   **A finished program:** `binary` names a program of the bundle, such as
    `dist/hello`, which is run as `{env}/bin/hello` instead of a build.
    `Cargo.toml` and `Cargo.lock` are then not needed. Of the other settings
    only `health` may be set beside it; any other is refused with
    `plan.invalid_project_file`, also where it says what the default is. The
    path has at most 512 bytes and ends in a name of 1 to 64 letters, digits,
    `_`, `-` or `.`, which does not start with `-` or `.` and does not end
    with `.`. The Hub checks the file and does not build it. The operator must
    allow such programs, and your role too: see
    [`binary.not_allowed`](./troubleshooting.md#binarynot_allowed). They run
    on a `systemd` or `process` backend only. A `[launch] command` of your
    own must begin with `{env}/bin/hello` too, and may add arguments. The Hub
    checks the program file only: libraries or other files that the program
    loads from its bundle, for example through `LD_PRELOAD` in
    `[launch] env`, are not checked. A static program runs on every server of
    its architecture; one linked to glibc needs a server whose glibc is not
    older: see [platforms.md](./platforms.md#the-c-library-of-a-finished-program).
*   **Readiness:** `GET /` every 500 milliseconds until the answer is 200,
    204, 301, 302, 303, 307, 308, 401, 403 or 404. With `health`, that path
    must answer 200, and is checked every 10 seconds while the instance
    runs.
*   **Slots:** one slot is one request in progress, 100 for each instance.
    WebSocket connections are allowed.

## `elixir`

A web application made with Phoenix, Phoenix LiveView or Plug, built by Mix
from `mix.lock` into a release. It is built on a `systemd` or `process`
backend; on another one a deployment ends with `plan.tool_unavailable`.
[phoenix.md](./phoenix.md) leads from a new Phoenix project to its open page;
this section is the reference.

*   **Detects:** `mix.exs` and `mix.lock` at the top of the bundle, where
    `mix.lock` has an entry `phoenix`, `bandit` or `plug_cowboy`. The
    `mix.exs` of an umbrella project is at the top too. A Rust project with
    an Elixir project in a directory of its own stays `rust`. Where the top
    has both an Elixir and a Rust web project, both types fit and
    `openseat init` asks.
*   **Needs:** `mix.exs` and `mix.lock` at the top of the bundle. Without
    them: `plan.lockfile_missing`.
*   **Runs:** `{env}/bin/openseat-release start`, which starts the release
    whatever its name is. The application listens on the Unix socket named
    by the variable `OPENSEAT_SOCKET`; see below.
*   **Settings in `[runtime]`:** `elixir`, `release`, `assets`, `migrate`
    and `health`, in the table below. A value that cannot be right is
    refused with `plan.invalid_project_file`.
*   **Readiness:** `GET /` every 500 milliseconds until the answer is 200,
    204, 301, 302, 303, 307, 308, 401, 403 or 404. With `health`, that path
    must answer 200, and is checked every 10 seconds while the instance
    runs. The request is for the host `localhost`, which the settings Phoenix
    generates leave out of the redirect to HTTPS. Leave `health` unset in a
    project that redirects `localhost` too.
*   **Slots:** one slot is one visitor's session, 100 for each instance.
    WebSocket connections are allowed.
*   **Instances:** one, unless `[capacity] max_instances` says more.
    Instances are not connected to each other. An application that uses
    PubSub or Presence and needs more than one shares them through its
    database or Redis.

| Setting | Default | Meaning |
| --- | --- | --- |
| `elixir` | unset | The Elixir version. Without it, the version for `elixir` in `.tool-versions`, else the newest one listed. |
| `release` | unset | The release to build, for a project that defines more than one: a lower-case letter, then up to 63 lower-case letters, digits or `_`. |
| `assets` | `"assets.deploy"` | The Mix task that builds the assets, used when the project names it. `""` builds none. |
| `migrate` | unset | A function that changes the database, such as `"Hello.Release.migrate"`. Each deployment runs it once, before the first instance of the new version starts. See below. |
| `health` | unset | A path that answers 200 when the application is well. |

**Assets.** The Hub looks for the task in the `mix.exs` at the top and in
those of `apps/*/`. It reads them as text: the task counts as named where its
name stands in quotes, as in `"assets.deploy": [...]`, or, for a name without
a dot, as a key such as `build: [...]`. A comment that holds the name in
quotes counts too; set `assets = ""` if the build then fails for a task that
does not exist. If no `mix.exs` names `assets.deploy`, no assets are built. A
task that you set yourself and no `mix.exs` names is refused with
`plan.invalid_project_file`.

**The socket.** A Phoenix project adds these lines at the end of
`config/runtime.exs`, with its own names:

```elixir
if socket = System.get_env("OPENSEAT_SOCKET") do
  config :hello, HelloWeb.Endpoint,
    http: [ip: {:local, socket}, port: 0],
    server: true
end
```

Without them the application starts on a port that nobody can reach, and the
instance does not become ready. The files that Phoenix generates for an
umbrella project do not read `PHX_HOST`. Such a project also adds
`url: [host: System.get_env("PHX_HOST"), port: 443, scheme: "https"]`:
without it LiveView refuses the visitors' WebSocket. A space with more than
one address lists them in `check_origin`.

A project without Phoenix has no endpoint: its own code starts the web server,
usually in `start/2` of its application. With Bandit:

```elixir
listen =
  case System.get_env("OPENSEAT_SOCKET") do
    nil -> [port: 4000]
    socket -> [ip: {:local, socket}, port: 0]
  end

children = [{Bandit, [plug: Hello.Router] ++ listen}]
```

With Plug.Cowboy the last line is
`children = [{Plug.Cowboy, scheme: :http, plug: Hello.Router, options: listen}]`.

An older project may have `config/releases.exs` and no `config/runtime.exs`.
Add the lines at the end of that file, and do not make a `config/runtime.exs`
beside it: Mix then reads only the new file, and the release loses its
settings.

`openseat init` prints the lines a project needs, and does not change the
project's files. When an instance is not ready in time, the message of the
failed deployment shows the lines for Phoenix again.

**What is sent and what is built.** `openseat deploy` leaves out `deps/`,
`_build/` and `.elixir_ls/` at the top, and `erl_crash.dump` in any directory,
because a crash dump may hold secrets. A deployment from Git takes what is in
the repository: `deps/` and `_build/` count towards the limits of a bundle and
the build does not copy them, but it copies the other two, so do not commit
them. All else that no ignore rule names is sent and copied, so name what only
your machine needs, such as `node_modules/`, in `.gitignore` or
`.openseatignore`. A link in the bundle is refused. Phoenix's `.gitignore` names
`priv/static/assets/`, because the build makes the assets. A project that sets
`assets = ""` and brings finished ones adds `!/priv/static/assets/` and
`!/priv/static/cache_manifest.json` to `.openseatignore`.

**A database in a file.** What `mix phx.new --database sqlite3` generates
stops at start when `DATABASE_PATH` is not set. Give it a file in the space's
data directory, which every version of the space keeps, in
`config/runtime.exs`:

```elixir
database_path =
  System.get_env("DATABASE_PATH") ||
    Path.join(System.fetch_env!("OPENSEAT_DATA_DIR"), "app.db")
```

`openseat init` prints these lines for such a project.

The project changes its tables by itself: its `application.ex` runs the
migrations whenever a release starts. If you set `migrate`, take the child
`{Ecto.Migrator, …}` and the function `skip_migrations?` out of that file, as
[the guide](./phoenix.md#migrations) shows, or both run them. At its very first start the log may hold
an `[error]` line or two of `Exqlite.Connection` that end with
`database is locked`: the application's own connections met on the new file, and
those that failed connect again.

**HTTPS.** What Phoenix generates in `config/prod.exs` (`force_ssl`) sends a
visitor of plain HTTP to `https`. The Hub tells the application how the visitor
came. Behind a proxy that ends TLS, the proxy must send
`X-Forwarded-Proto: https` and be listed in the Hub's
[`server.trusted_proxies`](./configuration.md#server); else the browser is sent
from `https` to `https` without end. On a Hub that serves plain HTTP only, take
`force_ssl` out.

**Under a path.** In `host` and `same-origin` mode the space is at a path of a
host, and what Phoenix generates knows only a host of its own: without its
files, its page is bare and LiveView does not connect. Four changes make it work
in every mode, with the names of your project for `HelloWeb`. In
`config/runtime.exs`, add `path:` to the endpoint's `url:`. It gives the prefix
to everything written as `~p"/..."`, the files under `priv/static` included:

```elixir
url: [host: host, port: 443, scheme: "https", path: System.get_env("OPENSEAT_BASE_PATH", "/")],
```

In `lib/hello_web/components/layouts/root.html.heex`, below the line of
`csrf-token`, tell the page where LiveView is:

```heex
<meta name="live-path" content={HelloWeb.Endpoint.path("/live")} />
```

In `assets/js/app.js`, connect there instead of to `"/live"`:

```javascript
const livePath = document.querySelector("meta[name='live-path']").getAttribute("content")
const liveSocket = new LiveSocket(livePath, Socket, {
```

In `lib/hello_web/components/layouts.ex`, and wherever else a link is written as
a plain `href="/"`, use `~p`:

```heex
<a href={~p"/"} class="flex-1 flex w-fit items-center gap-2">
```

The Hub puts the prefix in front of the path of the application's cookies.
LiveView's check of the origin needs nothing: it compares the host, which is
`PHX_HOST`. Give visitors the space's
[primary address](./addresses.md#the-primary-address): the page names that one
also for a visitor who came by an alias, and LiveView does not connect there.

**Variables.** Besides the [common ones](./project-file.md#launch), an
instance gets:

| Variable | Value | Can the space set another? |
| --- | --- | --- |
| `PHX_HOST` | The host of `OPENSEAT_URL` | yes |
| `PHX_SERVER` | `true` | yes |
| `LANG` | `C.UTF-8` | yes |
| `SECRET_KEY_BASE` | 64 random characters that the Hub makes for the space; see below | yes |
| `RELEASE_TMP` | A private directory that goes with the instance | no |
| `RELEASE_DISTRIBUTION` | `none`: the instance opens no port for other Erlang nodes | no |
| `ERL_CRASH_DUMP_BYTES` | `0`: no crash dump, which would hold the secrets | no |

A value for one of the last three in `[launch] env` or in a secret has no
effect. A release may write its settings to `RELEASE_TMP` before it starts,
secrets included. On the `systemd` backend the directory is in the `/tmp` of
the instance's own unit, on `process` in the instance's runtime directory. A
run, such as the migration, has a directory of its own.

**The migration.** With `migrate`, each deployment runs
`{env}/bin/openseat-release eval` with that function once, after the build and
before the first instance of the new version starts. The function is written as
`Module.function`, in at most 200 characters. It has the variables, the
secrets, the volumes and the memory of an instance, but no `OPENSEAT_SOCKET`.
Its output is in the deployment's log.

The version before answers its visitors meanwhile, so it must be able to work
with the changed database. If the function fails, or takes longer than the
operator allows, the deployment fails and the version before stays active:
see [`deploy.migration_failed`](./troubleshooting.md#deploymigration_failed).
A part of the changes may then be in the database, and the next deployment
runs the function again. The migrations of Ecto go on where they stopped.

The Hub makes no copy of the database before the migration. Make your own copy
before a change that removes or rewrites data. Change the database in two
deployments: the first one adds what the new version needs, and a later one
removes what no version uses any more. Then the version before works during
the migration, and after a rollback.

Two migrations of one space never run at the same time. A migration that has
to wait, for an earlier one or for a free place for a run, says so in the
deployment's log. If it waits too long, the deployment fails and nothing was
run. If the deployment is cancelled, or its Hub stops, the migration is
stopped too.

When the Hub stops during the deployment of a commit that the space
[follows](./deploy-from-git.md), it deploys that commit again without a request, and
the migration runs again. Ecto keeps a list of the migrations that ran, so it
runs only the others. A function of your own must be able to run twice. After
a migration that failed, took too long or was lost, the commit is not tried
again.

A rollback, a restart, a rebuild and a change of settings or secrets do not
run it. A rollback does not undo what it changed.

**`SECRET_KEY_BASE`.** Phoenix signs its sessions with it. The Hub makes the
value when the space first needs it and keeps it sealed, as it keeps secrets.
It stays the same across versions, rollbacks and restarts, on every node, and
when the space moves, so visitors stay signed in. Every instance gets it, and
so does every run in an Elixir environment. The Hub never shows it, and it is
not one of the space's secrets: it cannot be deleted, and an owner's approval
stands when it is made. The answer of `GET /api/v1/spaces/{name}/secrets` has
the name under `provided_by_hub` while it is in use.

To use a value of your own, set a secret of that name with at least 64
characters, such as the output of `mix phx.gen.secret`:
`openseat secrets set SECRET_KEY_BASE`. A plain variable of that name in
`[launch] env` works too, but everyone who may read the settings can read it.
Visitors then sign in again. When the secret and the variable are removed, the
Hub's value is used again, the same one as before; so after the Hub's value was
exposed, keep the secret.

**Programs without cookies.** A session is recognised by its cookie. A
program that calls the application and does not keep the cookie takes a new
slot with each request, until `[session] session_idle_timeout`. For an API
called this way, set more `slots_per_instance` or a shorter timeout.

## Job types

A job has no socket, no health check and no slots. Its plan names the
command of a run. [jobs.md](./jobs.md) describes runs, their settings and
how output is served. A script type is offered by `openseat init` below the
service types: a lockfile that lists a web framework says more than a file
named `main.py`.

### `script-python`

*   **Detects:** `uv.lock` or `pylock.toml`, and `main.py`.
*   **Needs:** the lockfile. Without it: `plan.lockfile_missing`.
*   **Runs:** `{env}/bin/python ./<entrypoint>` in the bundle's directory,
    with the environment uv built from the lockfile.
*   **Settings in `[runtime]`:** `entrypoint` (default `main.py`),
    `python`.
*   **Parameters:** one variable each, `OPENSEAT_PARAM_<name>`; see
    [jobs.md](./jobs.md#parameters).

### `script-r`

*   **Detects:** `renv.lock` and `main.R`.
*   **Needs:** `renv.lock`, an R interpreter and `repositories.r`, as the
    [R types](#r-types) do.
*   **Runs:** `Rscript ./<entrypoint>` with the library renv restored.
*   **Settings in `[runtime]`:** `entrypoint` (default `main.R`), `r`.
*   **Parameters:** one variable each, `OPENSEAT_PARAM_<name>`.

### `script-bash`

*   **Detects:** `main.sh`, and no lockfile.
*   **Needs:** nothing. It has no environment: the script sees the base
    system the sandbox shows, `/usr` and little else.
*   **Runs:** `/bin/bash ./<entrypoint>`.
*   **Settings in `[runtime]`:** `entrypoint` (default `main.sh`).
*   **Parameters:** one variable each, `OPENSEAT_PARAM_<name>`.

### `script-rust`

A Rust program that runs to its end, built as [`rust`](#rust) is and on the
same backends. After `cargo new report`, `src/main.rs` may be:

```rust
fn main() {
    let region = std::env::var("OPENSEAT_PARAM_region").unwrap_or_else(|_| "north".to_owned());
    println!("report for {region}");
}
```

`cargo run` tries it and writes `Cargo.lock`, which the Hub needs; `openseat
init` then writes `openseat.toml`. For the parameter, add to it:

```toml
[params.region]
type = "string"
default = "north"
```

```bash
openseat deploy                                # builds it, and runs nothing
openseat run --param region=south --follow     # prints: report for south
```

*   **Detects:** a `Cargo.toml`. It is offered below the service types: a
    `Cargo.toml` that names a web framework says more.
*   **Needs:** `Cargo.lock`, and a choice of `package` and `bin` as
    [`rust`](#rust) does.
*   **Runs:** `{env}/bin/<bin>`, built by Cargo from the lockfile.
*   **Settings in `[runtime]`:** the same as `rust`, without `health`.
    `binary` too is as [there](#rust).
*   **Parameters:** one variable each, `OPENSEAT_PARAM_<name>`.

### `quarto`

*   **Detects:** `_quarto.yml`, or a `.qmd` file at the top of the bundle.
*   **Needs:** the tool `quarto` in `[[tools.installed]]`; without it the
    deployment fails with `plan.tool_unavailable`. For R chunks:
    `renv.lock` with the packages `knitr` and `rmarkdown`. For Python
    chunks: `uv.lock` or `pylock.toml` with `ipykernel` (the package
    `jupyter` brings it). A bundle with both lockfiles is refused. A
    document without code needs no lockfile and gets no environment.
*   **Runs:** `quarto render [./input] --output-dir {output}` in a writable
    copy of the bundle. With a `_quarto.yml` the whole project is rendered;
    without one, the single `.qmd` file, or the one `input` names.
*   **Settings in `[runtime]`:** `input`, `python`, `r`.
*   **Parameters:** with `[params]`, `--execute-params` and the path of
    the JSON file come after the input. Python chunks need `papermill`.
    A `_freeze` or cache directory in the bundle is refused.
*   **Rendered at deployment:** yes.
*   **Confirmed with:** Quarto 1.11.9, R 4.3.3 with knitr, Python 3.13 with
    Jupyter.

A project's `_quarto.yml` can name scripts that Quarto runs before or after
the render. They run inside the run's sandbox, as the render does.

### `rmarkdown`

*   **Detects:** `renv.lock` and a `.Rmd` file, and no `_quarto.yml`.
*   **Needs:** `renv.lock` with the package `rmarkdown`, and the tool
    `pandoc` in `[[tools.installed]]`.
*   **Runs:** `rmarkdown::render` beside the source in a writable copy of
    the bundle, then copies the page and the files beside it to the output.
    Rendering straight into another directory writes absolute paths into
    the page.
*   **Settings in `[runtime]`:** `input`, `r`.
*   **Parameters:** with `[params]`, the JSON file is read with jsonlite
    and passed to `rmarkdown::render`. A cache directory in the bundle is
    refused.
*   **Rendered at deployment:** yes.
*   **Confirmed with:** rmarkdown 2.32, R 4.3.3, pandoc 3.9.

### `static`

*   **Detects:** `index.html` at the top of the bundle, and neither a lockfile nor code (`requirements.txt`, `pyproject.toml`, `main.py`, `app.py`, `app.R` and the like).
    Every other type that fits is offered first.
*   **Needs:** the page `index` names, inside `directory`, as a regular
    file of the bundle. Without it: `plan.invalid_project_file`.
*   **Runs:** `/bin/cp -R -P -- <directory>/. {output}`: the directory's
    files, hidden ones included, are copied into the output. No
    environment and no tool.
*   **Settings in `[runtime]`:** `directory` (default `.`, the whole
    bundle), `index` (default `index.html`): the file a directory's address
    serves. `index` is a name in `directory`, without `/`; below the top,
    a directory serves a file of that name if it has one, else its
    `index.html`. Both settings take letters, digits and `._-/` only, and
    no `..`.
*   **Rendered at deployment:** yes: the copy is the deployment's run. A
    run asked for later copies again and publishes the same files as a new output.
*   **Served** with the rules of every job's output
    ([jobs.md](./jobs.md#how-it-is-served)): access is checked first;
    the content type comes from the file extension, with
    `X-Content-Type-Options: nosniff`; `Cache-Control: private, no-cache`
    (`no-cache` for a public space) and an `ETag`; a path that would leave
    the output is refused; only `GET` and `HEAD`.
*   **Refused output:** a link anywhere in `directory` is copied as a link,
    and the output is then refused with `run.output_refused`; so is a file
    with more than one hard link or a set-user-id bit. The output is
    within `limits.output_size` and `limits.output_files`, or the
    deployment fails with `run.output_too_large`.

With `directory = "."` everything in the bundle is served, the project file
`openseat.toml` included, and for a bundle published from Posit Connect's
clients also its `manifest.json`. Neither holds a secret; secrets are never
in a bundle. Put the pages in a directory of their own and set `directory`
when only they should be served.

## What the application sees

Every instance gets the variables listed in
[project-file.md](./project-file.md#launch). With `identity = "header"`, the
default, each request carries the viewer in `X-Openseat-User` and
`X-Openseat-Groups`. The Hub removes every `X-Openseat-*` header that a
client sent, and removes its own cookies and the viewer's token, before a
request reaches the application.

### Calling a space with a token

A program calls a private space with a Hub token, in `Authorization:
Bearer <token>` or in `X-OpenSeat-Auth`:

```bash
curl -H "X-OpenSeat-Auth: Bearer $TOKEN" \
     -H "Authorization: Bearer the-application-s-own-key" \
     https://sales.apps.example.com/data
```

`X-OpenSeat-Auth` takes `Bearer <token>` or the token alone, and leaves
`Authorization` to the application. When it is sent:

*   it names the caller, before a token in `Authorization` and before the
    browser's session, with the same scopes and checks;
*   a token that is unknown, expired, of Connect's form, malformed or sent
    in two headers is refused with `401 auth.invalid_credentials`, also on
    a public space, and the request goes no further;
*   it never reaches the application;
*   `Authorization` reaches the application as it was sent, unless a piece
    of it begins with `ost_` or `osc_`.

Without it, the Hub removes every `Authorization` header when any piece of
one, split at spaces, tabs and commas, begins with `ost_` or `osc_` or is
32 letters and digits, whatever the scheme (`Bearer`, `Basic`, `Key` or
none): such a value is, or looks like, a token of the Hub or a token for
Posit Connect's clients. An application whose own credentials have that
shape loses them; its callers send their Hub token in `X-OpenSeat-Auth`,
or the space sets [`[session] pass_authorization`](./project-file.md#session),
under which only a value with an `ost_` or `osc_` piece, or a token for
Posit Connect's clients that the Hub issued, is removed. Any other
`Authorization` reaches the application.

`X-OpenSeat-Auth` is read only on a space's addresses, not by the Hub's API
(`/api/v1`) or under `/__api__`.
