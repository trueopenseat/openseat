# True Open Seat Hub

A server for publishing data applications and APIs on your own
infrastructure. A publisher runs `openseat deploy` in a project directory.
The Hub builds the environment from the project's lockfile, starts the
application, and serves it at a host name of its own, with sign-in and
access rules. It is an open-source alternative to Posit Connect.

The terms used in this repository: a **space** is one hosted application
with its settings and history. A **bundle** is the uploaded source. A
**version** is a bundle that was deployed successfully. An **instance** is
one running process of a version. A **content type** says how one kind of
application is built and started. A **publisher** deploys; an **operator**
installs and configures the Hub.

## Status

**For evaluation and development only. Not for production.** Use it on a
machine where every publisher is trusted.

*   **The `process` backend is for testing only.** It gives no isolation
    between applications, and none between an application and the Hub. Every
    application, and every package installation, runs as the Hub's own user
    and can read the Hub's database, its keys, and every space's files and
    secrets. It is the only backend that has actually been run.
*   **The `systemd` backend has never been run under systemd.** It and its
    root helper are written, and their logic is tested against stand-ins.
    The host experiments the specification requires (E1 to E12) are not
    done. It must not be used to run untrusted code until they are.
*   **Three content types work: FastAPI, Shiny for Python and Streamlit.**
    R Shiny and Plumber are not available yet.
*   **Nothing has been released.** There are no packages and no published
    binaries. You build from source.

More in [Known limitations](#known-limitations).

## Quick start

[docs/install.md](./docs/install.md#quick-start-for-evaluation) has a quick
start for evaluation: build, write a small `hub.toml`, start the Hub, and
deploy a FastAPI application, on one Linux machine with Rust and uv.

## Documentation

| Document | Content |
| --- | --- |
| [docs/install.md](./docs/install.md) | Status, the quick start, and what is known about installing on a server. |
| [docs/upgrade.md](./docs/upgrade.md) | Backup, restore and upgrade. |
| [docs/configuration.md](./docs/configuration.md) | Every key of `hub.toml`. |
| [docs/project-file.md](./docs/project-file.md) | Every table and setting of `openseat.toml`. |
| [docs/cli.md](./docs/cli.md) | The commands of `openseat` and `openseat-hub`. |
| [docs/content-types.md](./docs/content-types.md) | The content types: what each detects, needs and starts. |
| [docs/troubleshooting.md](./docs/troubleshooting.md) | One entry for each error code. |
| [docs/from-connect.md](./docs/from-connect.md) | For people who know Posit Connect. |

The design is in the specification repository,
[openseat-apps-server-spec](https://github.com/trueopenseat/openseat-apps-server-spec).
This repository implements its stage 1. The documents here describe what the
code does, which in places is less than the specification plans.

## Known limitations

Isolation and the host:

*   The `process` backend provides none of the six protections of the
    specification. It does not limit CPU, memory, processes or network
    access, whatever `[resources]` says. A build is asked to use the Hub's
    build proxy and nothing forces it to.
*   With the `process` backend an instance is a child of the Hub. An
    instance that is running when the Hub stops keeps running, and a
    restarted Hub adopts it, but nothing guarantees that it outlives the
    Hub.
*   The `systemd` backend reports every protection as missing until the
    host has been checked, so with the default `isolation.require` it
    refuses every deployment.
*   `openseat-helper` prints a warning at every start that it is
    unverified. No transient unit, no unit property and no D-Bus call of it
    has been accepted by a real systemd. Its hardening directives have not
    been run.
*   Known gaps of the sandbox design, to be settled by the experiments: a
    build can connect to every loopback port of the host; with
    `network = "allow"` an instance shares the host's abstract Unix sockets;
    the Hub's user could swap a directory for a link between the helper's
    check and the mount; there is no size limit on data, temporary
    directories or logs; the helper sees accounts in `/etc/passwd` and
    `/etc/group` only, not those of LDAP or SSSD.
*   The helper's request format has no operation for the probe units of
    `openseat-hub check`, so `check` cannot test protections on a host.
*   The files in `packaging/` have not been installed and no unit in them
    has been started. There is no script that builds the package, and
    nothing fetches the uv binary that the default `tools.uv` path expects.
    See [packaging/README.md](./packaging/README.md).

Serving:

*   `content.mode = "same-origin"` is accepted by the configuration and not
    served. Only `"subdomain"` works, which needs a wildcard DNS record and
    certificate for the content domain.
*   HTTP/1.1 only, towards clients and towards instances. No HTTP/2.
*   On a Hub with the `process` backend a space cannot be made `public`.
*   `identity = "start"` (one instance per user) is refused.
*   Each instance listens on a Unix socket whose path must fit in 107
    bytes. With the `process` backend this limits the length of
    `server.data_dir`.

Content:

*   The R content types `shiny-r` and `plumber` are in the source tree and
    are not loaded. Their launch commands are placeholders and the scripts
    they name do not exist. The procedure that restores an R environment
    with renv has never been run.
*   `streamlit` starts through a script that replaces an internal function
    of Streamlit. It was confirmed with Streamlit 1.67.0 on Python 3.13
    only.
*   Operator content types cannot be installed. Only the built-in ones
    exist.
*   The Hub uses the interpreters listed in `hub.toml`. It does not install
    Python or R.

Accounts and storage:

*   Local accounts with passwords only. No OIDC, SAML, LDAP or PAM.
*   SQLite only, and one Hub on one host.
*   The Hub's web pages are the sign-in pages. There is no dashboard;
    everything else is done with the `openseat` client or the API.

The project:

*   No release has been made, so no upgrade and no restore from a backup has
    been carried out. `openseat-hub backup` itself was run.
*   There is no end-to-end test crate as the specification plans it (`e2e/`).
    The end-to-end tests are in `crates/openseat-hub/tests/` and
    `crates/openseat-deploy/tests/`, and use the `process` backend.
*   The performance figures of the specification have not been measured.

## The crates

| Crate | What it is |
| --- | --- |
| `openseat-types` | Shared types: identifiers, error codes, units, the configuration file, the project file, settings, plans, specs, events, paths, and the API's requests and responses. |
| `openseat-telemetry` | OpenTelemetry set-up, metric names, request ids and log following. |
| `openseat-store` | The metadata store: repository interfaces, the SQLite implementation, migrations and a conformance suite. |
| `openseat-secrets` | Key files, sealing of secret values, and signing. |
| `openseat-content` | Content types: the Starlark engine, the registry and the built-in definitions. |
| `openseat-exec` | The execution backend interface, the `process` and `systemd` backends, a fake for tests, environment builds and the build proxy. |
| `openseat-helper` | The privileged helper of the `systemd` backend. A binary that runs as root. |
| `openseat-dispatch` | Capacity and dispatch: instances, slots, sessions, the scaler and the crash back-off. |
| `openseat-auth` | Sign-in, sessions, tokens and access decisions. |
| `openseat-proxy` | The request path to instances: routing by host, header rewriting, WebSocket upgrades. |
| `openseat-deploy` | Bundles, deployments, changes of settings and secrets, and retention. |
| `openseat-hub` | The server binary `openseat-hub`: the listener, the API, the sign-in pages and the operator's commands. |
| `openseat-cli` | The client binary `openseat`. |
| `xtask` | Repository tasks: `cargo xtask check-deps`. |

## Building and testing

The Rust version is pinned in `rust-toolchain.toml`.

```bash
cargo build -p openseat-hub -p openseat-cli
```

The binaries are `target/debug/openseat-hub` and `target/debug/openseat`.

```bash
OPENSEAT_SKIP_HOST_TESTS=1 cargo test --workspace
```

The tests need:

*   **root**: the helper's tests change the owner of files and plant
    set-user-id files and links to check that the helper refuses them. They
    fail as another user.
*   **the network**: the tests of environment builds and the end-to-end
    tests install packages from `pypi.org` with the real uv.
*   **uv** on the `PATH` and **Python** at `/usr/local/bin/python3`.

`OPENSEAT_SKIP_HOST_TESTS` exists for one test, the conformance suite of the
`systemd` backend. It needs a host with systemd as the service manager and a
running `openseat-helper`. On a machine without them the test fails. It does
not skip itself, because a security test that is silently skipped looks like
one that passed. Setting the variable to `1` says by name that the suite is
not run; the test then reports that it was skipped. No machine has yet run
it without the variable.

The CI workflow in `.github/workflows/ci.yml` sets the variable, installs uv
and runs the tests as root. The workflow has not run yet, so it is untested.

An independent security review of the code that runs today found no critical
or high defect. Its six medium and low findings are fixed, each with a
regression test. The review did not exercise the proxy against a deployed
application, the environment build path, or the key handling in depth.

```bash
cargo clippy --workspace --all-targets -- -D warnings
```

```bash
cargo fmt --all --check
```

## The dependency rule

A crate may depend only on the workspace crates listed for it in
`xtask/src/main.rs`. Every crate may use `openseat-types`; the helper uses
nothing else, and the client uses only `openseat-types` and
`openseat-telemetry`, so that neither pulls in the server. Only
`openseat-hub` depends on all of them.

```bash
cargo xtask check-deps
```

`unsafe` code is forbidden by a workspace lint.

## Security

See [SECURITY.md](./SECURITY.md) for how to report a vulnerability. Read
the [Status](#status) first: this code is not yet a security boundary.

## Licence

Apache-2.0. See [LICENSE](./LICENSE) and [NOTICE](./NOTICE).
