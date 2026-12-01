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
*   **The `systemd` backend establishes its six protections by test on
    each host, and has been run on Ubuntu 24.04 with systemd 255 only.**
    `openseat-hub check` has the root helper attempt every forbidden
    action in probe units; the Hub refuses deployments that require a
    protection the probe did not see hold, and calls such a host "NOT FIT
    FOR UNTRUSTED CODE ON THIS HOST". Kept as host tests: the filesystem
    view, separate users, the environment hand-over, the socket, a
    network namespace for every unit, real builds, resource limits, a
    FastAPI deployment through the Hub. The limits were seen enforced on a
    normally booted Ubuntu 24.04 in CI. The network namespaces (through
    `pasta`, package `passt`) were added after that run and have so far
    run only on systemd in private namespaces of a virtual machine; the
    same tests run them in CI once its host job installs `passt`.
    **Not verified anywhere:** the packaged unit files, hosts with
    AppArmor profiles for instances, IPv6, other distributions, a second
    person's reading of the helper and the build proxy, a 24-hour run.
    See [packaging/README.md](./packaging/README.md).
*   **Five content types work: FastAPI, Shiny for Python, Streamlit, Shiny
    for R and Plumber.** The two R types were run with the R packages of
    Ubuntu 24.04 only, and never against a public R repository.
*   **Nothing has been released.** `scripts/build-release.sh` builds a
    Debian package and an archive of the client, and neither has been
    published, signed or installed on a host. You build from source.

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
| [docs/performance.md](./docs/performance.md) | The performance targets, as measured. |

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
    helper's probe has run. The probe starts short-lived units in the
    sandbox of an instance and of a build and attempts each forbidden
    action; `openseat-hub check` and the Hub's start use it. A protection
    counts only when every attempt on it was refused. A host whose
    control groups lack the memory, pids or cpu controller (a container,
    some virtual machines) does not get `resource_limits`, and with the
    default `isolation.require` the Hub refuses every deployment there.
*   Resource limits (memory, CPU, processes) were seen enforced on a
    normally booted Ubuntu 24.04 with systemd 255 in CI, with the
    out-of-memory kill and its cause read from a real unit. Nowhere else.
*   Every unit has a network namespace of its own. An instance with
    `network = "allow"` reaches the outside through one `pasta` process
    of its own (package `passt`; about 28 MiB of memory each), outbound
    only and IPv4 only; nothing reaches a port it binds or its abstract
    Unix sockets. A build has no network and reaches only the Hub's build
    proxy. This was run in the namespaced systemd of a virtual machine;
    the run on a normally booted host is the CI host job's, which must
    install `passt`. This mechanism is more than the specification names
    (systemd properties only) and awaits its author's confirmation; see
    `docs/research/experiments-systemd.md` there.
*   The unit files of `openseat-helper` and of the Hub, with their
    hardening directives, were started by the installation test
    (`tests/e2e/install.sh`) in the namespaced systemd of a virtual machine,
    with the package unpacked there. On a normally booted host with
    `apt-get` it is the CI run's; see `docs/install.md`, "The tested path".
*   Known limits of the sandbox: the Hub's user could swap a directory
    for a link between the helper's check and the mount; there is no size
    limit on data directories or logs; the helper sees accounts in
    `/etc/passwd` and `/etc/group` only, not those of LDAP or SSSD; an
    instance with network access can reach other machines of the site's
    network (not the host itself, and not link-local addresses).
*   The helper needs `libnss-systemd` and `passt` on the host: systemd
    does not start a unit as a user id without an account, and the helper
    writes the accounts of unit users to `/run/userdb`; `pasta` gives
    each instance with network access its own network namespace.
*   The package that `scripts/build-release.sh` builds from `packaging/`
    was unpacked into a scratch directory only. Its post-installation
    script has not been run and no unit in it has been started. It cannot
    be signed yet: there is no release key.
    See [packaging/README.md](./packaging/README.md).
*   The client is built and packaged for Linux on x86_64 only. For the
    other platforms the specification names, see
    [docs/install.md](./docs/install.md#the-client-on-other-platforms).

Serving:

*   `content.mode = "same-origin"` serves every space under `/s/<space>/`
    on the Hub's own host. It is for a development machine only: a space's
    page then shares a browser origin with the Hub and with every other
    space. The two R types have not been tried in it. Every real
    installation needs `"subdomain"`, with a wildcard DNS record and
    certificate for the content domain.
*   HTTP/1.1 only, towards clients and towards instances. No HTTP/2.
*   On a Hub with the `process` backend a space cannot be made `public`.
*   `identity = "start"` (one instance per user) is refused.
*   Each instance listens on a Unix socket whose path must fit in 107
    bytes. With the `process` backend this limits the length of
    `server.data_dir`.

Content:

*   The R content types `shiny-r` and `plumber` were confirmed with R
    4.3.3, shiny 1.8.0, plumber 1.2.1, httpuv 1.6.14 and renv 1.0.3, the
    versions Ubuntu 24.04 ships, from a repository on the test machine.
    Newer versions, and a restore from CRAN or Posit Package Manager, have
    not been run. `repositories.r` has no default: the operator sets it.
    A Plumber space does not serve Plumber's documentation pages.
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
*   The performance figures of the specification were measured once, on
    a small shared machine with the `process` backend only:
    [docs/performance.md](./docs/performance.md). Nothing was measured with
    the `systemd` backend or on the reference host.
*   One security advisory is accepted in `deny.toml` with its reason: the
    bundled SQLite (RUSTSEC-2026-0459). The fix needs a newer major
    version of the database library.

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
*   **R** with `Rscript` and compilers, for the R end-to-end tests
    (`crates/openseat-hub/tests/e2e_r.rs`). They take packages from Posit
    Public Package Manager, or from the https repository
    `OPENSEAT_TEST_R_REPOSITORY` names (with `OPENSEAT_TEST_RENV_VERSION`
    for the renv version it holds). Without R they fail;
    `OPENSEAT_SKIP_R_TESTS=1` skips them and says so.

`OPENSEAT_SKIP_HOST_TESTS` exists for the host tests: the tests that need
systemd as the service manager and a running `openseat-helper`. They are
`tests/host_systemd.rs` of the helper, `tests/systemd_conformance.rs` and
`tests/g3_isolation.rs` of `openseat-exec` (the hostile fixture of
acceptance test G-3 is in `tests/fixtures/hostile/`), and
`tests/e2e_systemd.rs` of `openseat-hub`. On a machine without systemd they
fail. They do not skip themselves, because a security test that is silently
skipped looks like one that passed. Setting the variable to `1` says by
name that they are not run; each then reports that it was skipped.

`scripts/host-tests.sh` runs them, as root. Without an argument it boots
systemd in private PID and mount namespaces (`scripts/boot-systemd-ns.sh`),
for machines whose own PID 1 is not systemd; with `--on-host` it uses a
normally booted test host. Where the kernel's list of control-group
controllers lacks memory, pids or cpu, the tests print that limits were
not verified, and do not count them as passed. They have run in the
namespaces of one virtual machine, where limits could not be verified; no
machine has run them with `--on-host`.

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
