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

**Not released.** The code implements stage 1 of the specification, and
every release gate of that stage passes on Ubuntu 24.04 in CI. You build
from source, or build the package yourself.

*   **The `systemd` backend is the one for real use.** A root helper runs
    each application as a unit with a user, a filesystem view and a network
    namespace of its own, under memory, process and CPU limits.
    `openseat-hub check` has the helper attempt every forbidden action on
    the host at hand, and the Hub refuses deployments that need a
    protection the attempts did not see hold. On a normally booted Ubuntu
    24.04 with systemd 255, in CI, all six protections are present and
    tested, and a deployment runs under the default requirements. It needs
    the packages `passt` and `libnss-systemd`.
*   **The package installs and works.** CI builds the Debian package,
    installs it with apt on a fresh machine, starts the packaged services,
    deploys through them, restarts the Hub, takes a backup and removes the
    package. `tests/e2e/install.sh` is that test and the worked example of
    an installation.
*   **The `process` backend is for testing only.** It gives no isolation
    between applications, and none between an application and the Hub. The
    Hub says so at start, in `check` and in `admin status`.
*   **Five content types work: FastAPI, Shiny for Python, Streamlit, Shiny
    for R and Plumber.** The host tests deploy each of them through the
    `systemd` backend: the environment is built in a build unit that
    reaches only the Hub's build proxy, and the application is served
    from a sandboxed unit in a network namespace of its own. CI runs this
    on a normally booted Ubuntu 24.04, with R 4.3 from Ubuntu and the
    packages of Posit Package Manager.

*   **Stage 2a is implemented: sign-in through a provider, scripts and
    documents, addresses and one instance per user, and content types of
    the operator.** None of it is released.
    People can sign in through an OpenID Connect or OAuth 2.0 provider, and
    `openseat login` then works through the browser
    ([docs/sign-in.md](./docs/sign-in.md)). This is the first milestone of
    stage 2a. It is tested against a test provider inside the tests, and
    its main paths against one real identity provider, dex.
*   **Scripts and documents exist.** A Python, R or bash script runs to
    completion when a run is asked for, and a Quarto or R Markdown document
    is rendered when it is deployed; the Hub serves the rendered files
    under the space's access rules ([docs/jobs.md](./docs/jobs.md)). This
    is the second milestone of stage 2a. A
    host test kills a run for its memory and holds it to its limits of
    processes and processor time; it can do that only on a host whose
    control groups have those controllers (the hosted CI machine), not on
    the development machine. Documents with Python and R code are rendered
    in the sandbox of a run on systemd.
*   **Aliases, the `host` mode and one instance per user exist.** A space
    can have further addresses; `content.mode = "host"` serves every space
    on one host under a path, without protecting spaces from each other;
    and `identity = "start"` runs one instance for each user
    ([docs/addresses.md](./docs/addresses.md)). This is the third milestone
    of stage 2a. `host` mode was tested in a headless Chromium over TLS,
    with a certificate the test makes, the attack on the hand-over page
    included; not in other browsers.
*   **Content types of the operator exist.** Definitions placed in a
    directory are loaded, checked and reloaded without a restart of the
    Hub, and are evaluated in a process of their own
    ([docs/content-type-authoring.md](./docs/content-type-authoring.md)).
    This is the fourth and last milestone of stage 2a. Only Flask was run
    as an operator's type, on both backends, with its health and warm-up
    checks.
*   **Custom domains exist.** This is the first milestone of stage 2b. A
    space can be served at a host name of its own, attached by an
    administrator or by its owner under suffixes the operator lists; the
    Hub picks the certificate by server name, or a proxy in front ends TLS
    ([docs/custom-domains.md](./docs/custom-domains.md)). Tested with the
    real programs and certificates the tests make; not in a real browser,
    and not behind a real proxy.
*   **Integrations and deploying from Git exist.** This is the second
    milestone of stage 2b. An administrator registers a GitHub OAuth App, a
    GitLab application or another OAuth 2.0 client; users connect their
    account on the Hub's account page; and a space deploys, on request, from
    a branch or tag of a repository with the connection of the person who
    asks ([docs/integrations.md](./docs/integrations.md),
    [docs/deploy-from-git.md](./docs/deploy-from-git.md)). Tested against
    stand-ins for GitHub, GitLab and an OAuth 2.0 server in the test
    process; not against the real services, and not in a real browser.
*   **The Hub socket exists.** This is the third milestone of stage 2b.
    Every instance and run has a Unix socket on which it asks the Hub for
    the token of the viewer it serves (after the viewer agrees on a
    consent page), the integration's own token, or, for a job, its
    owner's token; with the owner's leave a space reads its own state and
    starts its own runs ([docs/hub-socket.md](./docs/hub-socket.md)).
    Tested end to end with the `process` backend and stand-ins for the
    services, and on the `systemd` backend for the socket's isolation; not
    against the real services, and not in a real browser.
*   **Schedules exist.** This is the first milestone of stage 3a. A script
    or a document runs at the times of five cron fields in a time zone, set
    in the project file or with `openseat schedule`; missed firings are
    skipped or made up once, and a firing never starts two runs
    ([docs/schedules.md](./docs/schedules.md)). Tested with a clock the
    tests move: a Hub stopped across firings, a clock set forward and back,
    clock changes, and two schedulers on one database. One Hub node only.

Before it is used for code you do not trust, know what has **not** been
done: no person but its authors has read the helper and the proxy; it is
installed and fully tested on Ubuntu 24.04 x86_64 only (the helper's tests
also pass on aarch64 and with the systemd of Debian 13 and RHEL 9, see
[docs/platforms.md](./docs/platforms.md)); the IPv6 of instances was tested on a test
network, not on a host with public IPv6; the
longest run under load was 5 hours 20 minutes, not the 24 hours a release
needs; it found the Hub's memory rising, and with the fix the same run
passed every rule
([docs/performance.md](./docs/performance.md)); nothing is signed, because
the project has no release key yet. Two independent readings by an
automated reviewer, one of the running code and one of the helper and the
proxy's request handling, found no critical or high defect; their findings
are fixed. They are recorded, with what they did not reach, in
[docs/security-review.md](./docs/security-review.md).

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
| [docs/platforms.md](./docs/platforms.md) | What was run on which platform (Ubuntu 24.04, aarch64, Debian 13, Rocky Linux 9), what that shows, and the minimum systemd version. |
| [docs/configuration.md](./docs/configuration.md) | Every key of `hub.toml`. |
| [docs/sign-in.md](./docs/sign-in.md) | Sign-in through an identity provider: configuration, accounts, groups, and the limits. |
| [docs/account-pages.md](./docs/account-pages.md) | The account pages for your password and your API tokens: the fresh proof, the five minutes, accounts that cannot give one, and the operator's setting for each provider. |
| [docs/spaces-list.md](./docs/spaces-list.md) | The front page and the API's list of spaces: search, filters, sort, paging, your role in each space, and what a browser is told. |
| [docs/project-file.md](./docs/project-file.md) | Every table and setting of `openseat.toml`. |
| [docs/cli.md](./docs/cli.md) | The commands of `openseat` and `openseat-hub`. |
| [docs/content-types.md](./docs/content-types.md) | The content types: what each detects, needs and starts. |
| [docs/content-type-authoring.md](./docs/content-type-authoring.md) | Content types of the operator: where the files go, check and reload, the rules, and what the interface promises. |
| [docs/jobs.md](./docs/jobs.md) | Scripts and documents: runs, their settings, published output, and the tools the operator installs. |
| [docs/schedules.md](./docs/schedules.md) | Schedules of scripts and documents: the fields, time zones and clock changes, missed firings, pausing, and the API. |
| [docs/reports.md](./docs/reports.md) | Variants of a document: declaring them, their addresses, refresh, schedules, mail and the owner's approval. |
| [docs/notifications.md](./docs/notifications.md) | Notifications of a space: a signed call to an address when a run or a deployment ends, how it is checked, sent and tried again, and the operator's lists. |
| [docs/addresses.md](./docs/addresses.md) | Aliases, the `host` mode that serves every space on one host, and one instance per user. |
| [docs/custom-domains.md](./docs/custom-domains.md) | Custom domains: who may attach one, certificates by server name, a proxy that ends TLS, sessions, and the `host` mode. |
| [docs/host-mode.md](./docs/host-mode.md) | The `host` mode in one paragraph, and where in addresses.md each part of it is described. |
| [docs/integrations.md](./docs/integrations.md) | Integrations with external services: templates, registering one, connecting an account, tokens, and the rules of the Hub's outbound calls. |
| [docs/deploy-from-git.md](./docs/deploy-from-git.md) | A space's Git source and deploying from it: the rules, the steps, and the errors. |
| [docs/hub-socket.md](./docs/hub-socket.md) | The Hub socket of each instance and run: tokens for viewers, services and owners, consent, the owner's approval, self-access, and examples in Python, R and shell. |
| [docs/troubleshooting.md](./docs/troubleshooting.md) | One entry for each error code. |
| [docs/from-connect.md](./docs/from-connect.md) | For people who know Posit Connect. |
| [docs/performance.md](./docs/performance.md) | The performance targets, as measured. |
| [docs/security-review.md](./docs/security-review.md) | The record of the independent readings of the code: findings, fixes, and what was not reached. |

The design is in the specification repository,
[openseat-apps-server-spec](https://github.com/trueopenseat/openseat-apps-server-spec).
This repository implements its stages 1 and 2a, the first three milestones of stage 2b, and the first milestone of stage 3a. The documents here describe what the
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
    only; nothing reaches a port it binds or its abstract
    Unix sockets. A build has no network and reaches only the Hub's build
    proxy. The CI host job runs this on a normally booted Ubuntu 24.04.
    The mechanism is more than the specification names (systemd
    properties only) and awaits its author's confirmation; see
    `docs/research/experiments-systemd.md` there.
*   The unit files of `openseat-helper` and of the Hub, with their
    hardening directives, are started by the installation test
    (`tests/e2e/install.sh`), which CI runs on a normally booted Ubuntu
    24.04 after installing the package with apt; see `docs/install.md`,
    "The tested path".
*   Known limits of the sandbox: when the helper is restarted while a
    build runs, the later commands of that build are protected against a
    swapped directory by device and inode number alone (see
    [docs/security-review.md](./docs/security-review.md)); there is no
    size limit on data directories or logs; the helper sees accounts in
    `/etc/passwd` and `/etc/group` only, not those of LDAP or SSSD; an
    instance with network access can reach other machines of the site's
    network (not the host itself, and not link-local addresses).
*   The helper needs `libnss-systemd` and `passt` on the host: systemd
    does not start a unit as a user id without an account, and the helper
    writes the accounts of unit users to `/run/userdb`; `pasta` gives
    each instance with network access its own network namespace.
*   The package that `scripts/build-release.sh` builds from `packaging/`
    is installed, used and removed by that test. Signing works and is
    tested with a throwaway key (`tests/e2e/signing.sh`), but no release
    is signed: the project has no release key yet. An upgrade from one
    package version to the next, and the way back, is tested by
    `tests/e2e/upgrade.sh`, with two builds of one source and from the
    package of stage 1 to this one (migrations 2 to 4 applied with a space
    in use); both have been rehearsed in a systemd in private namespaces
    only, not run with `apt-get`. CI runs both.
    See [packaging/README.md](./packaging/README.md).
*   The client is built and packaged for Linux on x86_64 only. For the
    other platforms the specification names, see
    [docs/install.md](./docs/install.md#the-client-on-other-platforms).

Serving:

*   `content.mode = "same-origin"` serves every space under `/s/<space>/`
    on the Hub's own host. It is for a development machine only: a space's
    page then shares a browser origin with the Hub and with every other
    space. The two R types have not been tried in it.
*   `content.mode = "host"` serves every space on one content host. The
    Hub stays protected, but spaces are not protected from each other: use
    it only where every publisher is trusted with every other publisher's
    viewers. Streamlit was not tried in it. Only `"subdomain"`, with a
    wildcard DNS record and certificate for the content domain, keeps
    spaces apart in the browser.
*   HTTP/1.1 only, towards clients and towards instances. No HTTP/2.
*   On a Hub with the `process` backend a space cannot be made `public`.
*   `identity = "start"` (one instance per user) was tested against the
    real programs with FastAPI only. A type that counts sessions, such as
    Shiny, is covered by the dispatcher's tests with a fake backend.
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
*   Operator content types: `build` steps, `health`, `warmup` and
    `routing(base_path_header)` are unstable parts of the interface and
    may change. A space cannot override the warm-up of its type. A service
    must listen on a Unix socket. Only Flask fixtures were run as operator
    types. `detect` and `plan` of an operator's type run in a child
    process of the Hub, which adds its start to every deployment of such
    a type.
*   Jobs: schedules run on one Hub node only; nothing sends mail about
    runs. The `quarto` and `rmarkdown`
    types need Quarto and pandoc, which the operator installs; they were
    confirmed with Quarto 1.11.9 and pandoc 3.9 only. `openseat-hub backup`
    does not include rendered outputs. Rendered files are served without
    byte ranges.
*   The Hub uses the interpreters listed in `hub.toml`. It does not install
    Python or R.

Accounts and storage:

*   Sign-in is by local password or through an OIDC or OAuth 2.0 provider.
    No SAML, LDAP or PAM. Sign-in through a provider was tested against a
    test provider inside the tests, which signs with ES256, and against
    dex, which signs with RS256
    ([what was tested against dex](./docs/sign-in.md#tested-against-dex)).
    No other real identity provider was tried.
*   The Hub learns a user's groups at the provider only when the user signs
    in. A person removed there keeps access until their session or token
    ends, unless the account is disabled
    ([docs/sign-in.md](./docs/sign-in.md#the-limit-membership-can-be-out-of-date)).
*   A user can be talked into approving another person's `openseat login`
    in the browser. The approval page shows what is asking; the risk is
    not eliminated.
*   SQLite only, and one Hub on one host.
*   The Hub's web pages are the sign-in pages. There is no dashboard;
    everything else is done with the `openseat` client or the API.

The project:

*   No release has been made. An upgrade between two builds of one source
    and a restore from a backup were carried out in a rehearsal
    ([docs/upgrade.md](./docs/upgrade.md)); an upgrade that migrates the
    database has not happened, because there is one schema.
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
| `xtask` | Repository tasks: `cargo xtask check-deps` and `cargo xtask check-kinds`. |

## Building and testing

The Rust version is pinned in `rust-toolchain.toml`.

```bash
cargo build -p openseat-hub -p openseat-cli
```

The binaries are `target/debug/openseat-hub` and `target/debug/openseat`.

```bash
OPENSEAT_SKIP_HOST_TESTS=1 cargo test --workspace --exclude openseat-helper
as_root="target.'cfg(unix)'.runner = 'sudo --preserve-env=OPENSEAT_SKIP_HOST_TESTS,OPENSEAT_TEST_AS_ROOT'"
export OPENSEAT_SKIP_HOST_TESTS=1 OPENSEAT_TEST_AS_ROOT=1
cargo test --config "$as_root" -p openseat-helper
cargo test --config "$as_root" -p openseat-hub --lib as_root_
```

The last two commands build as you and run only the test programs as
root, through `sudo`, so that nothing of root's is left in `target` or in
your Cargo directory.

The tests need:

*   **an unprivileged user** for every crate but the helper. A Hub with
    the testing backend (`process`) refuses to start as root, and on a
    machine where `/run/openseat-helper` or `/run/openseat-pam` exists
    (see [docs/configuration.md](./docs/configuration.md#what-a-hub-with-the-testing-backend-refuses));
    the Hub's tests start such Hubs and fail there.
*   **root** for the helper's tests: they change the owner of files and
    plant set-user-id files and links to check that the helper refuses
    them. They fail as another user.
*   **the network**: the tests of environment builds and the end-to-end
    tests install packages from `pypi.org` with the real uv.
*   **uv** on the `PATH` and **Python** at `/usr/local/bin/python3`.
*   **R** with `Rscript` and compilers, for the R end-to-end tests
    (`crates/openseat-hub/tests/e2e_r.rs`). They take packages from Posit
    Public Package Manager, or from the https repository
    `OPENSEAT_TEST_R_REPOSITORY` names (with `OPENSEAT_TEST_RENV_VERSION`
    for the renv version it holds). Without R they fail;
    `OPENSEAT_SKIP_R_TESTS=1` skips them and says so.

*   **Quarto and pandoc**, for the document tests
    (`crates/openseat-hub/tests/e2e_jobs.rs`). `OPENSEAT_TEST_QUARTO` and
    `OPENSEAT_TEST_PANDOC` name the two programs. Without a variable the
    tests that need the tool are skipped and say so. The fixtures of jobs
    are in `tests/fixtures/`.
*   **Node with Playwright and its Chromium**, for the tests in a browser
    (`crates/openseat-hub/tests/e2e_browser*.rs`). Without them they fail;
    `OPENSEAT_SKIP_BROWSER_TESTS=1` skips them and says so.
*   **dex**, for the sign-in tests against a real provider
    (`crates/openseat-hub/tests/sign_in_dex.rs`). Run dex 2.46.1 with
    `tests/e2e/idp/dex.yaml` and set `OPENSEAT_TEST_DEX` to its issuer,
    `http://127.0.0.1:5556/dex`. dex publishes its program in its image
    only (`ghcr.io/dexidp/dex`); CI runs that image. Without the variable
    the tests are skipped and say so.

*   **PostgreSQL**, for the tests of a cluster
    (`crates/openseat-hub/tests/cluster_harness.rs`). See "The cluster
    harness" below.

`OPENSEAT_SKIP_HOST_TESTS` exists for the host tests: the tests that need
systemd as the service manager and a running `openseat-helper`. They are
`tests/host_systemd.rs` of the helper, `tests/systemd_conformance.rs` and
`tests/g3_isolation.rs` of `openseat-exec` (the hostile fixture of
acceptance test G-3 is in `tests/fixtures/hostile/`), and
`tests/e2e_systemd.rs` of `openseat-hub`. On a machine without systemd they
fail. They do not skip themselves, because a security test that is silently
skipped looks like one that passed. Setting the variable to `1` says by
name that they are not run; each then reports that it was skipped.

`scripts/host-tests.sh` runs them, as root, beside an installed Hub if one
is there: its units, sockets and directories are those of the namespaces
`t` and `hostile` (`isolation.namespace`, C156), it runs the tests' Hubs as
the user `ostest-hub`, and it fails if the default prefix's units or
`/run/openseat` changed. Without an argument it boots
systemd in private PID and mount namespaces (`scripts/boot-systemd-ns.sh`),
for machines whose own PID 1 is not systemd; with `--on-host` it uses a
normally booted test host. Where the kernel's list of control-group
controllers lacks memory, pids or cpu, the tests print that limits were
not verified, and do not count them as passed. They have run in the
namespaces of one virtual machine, where limits could not be verified; no
machine has run them with `--on-host`.

The CI workflow in `.github/workflows/ci.yml` sets the variable, installs uv
and runs the helper's tests as root and all others as the runner's user. The workflow has not run yet, so it is untested.

Two independent readings by an automated reviewer are recorded in
[docs/security-review.md](./docs/security-review.md). The first, of the code
that runs today, found no critical or high defect; its six medium and low
findings are fixed, each with a regression test. The second, of the helper
and the proxy's request handling, found one low-to-medium defect, which is
fixed and has a host test.

```bash
cargo clippy --workspace --all-targets -- -D warnings
```

```bash
cargo fmt --all --check
```

### The cluster harness

Stage 5.2 lets several Hub nodes serve one database and one data
directory. Its tests use a harness in `crates/openseat-hub/tests/common/`:
`cluster.rs` and the files it includes (`cluster_db.rs`, `cluster_net.rs`,
`cluster_ns.rs`, `balancer.rs`). A test includes `cluster.rs` beside
`mod common;`. The harness's own tests are in `tests/cluster_harness.rs`.

A cluster of the harness is, on one machine:

*   node processes started from the built `openseat-hub` binary, each
    with a name, a port, a configuration file and a log of its own, all
    with one data directory at one path;
*   one PostgreSQL database, which every node reaches through a relay of
    its own, so that a test can cut one node off, slow it, or stop the
    database for every node;
*   a small balancer that keeps a browser on its node with a cookie,
    checks every node's readiness address, and can be tried without a
    Hub against stand-in nodes.

A test can stop a node cleanly, kill its Hub alone, kill the Hub with
everything it started, freeze and wake it, and start it in a process-id
namespace of its own. It can stop and start the database, and start it
again on the same data with a clock that is ahead.

What the switches do, and what they refuse:

*   **A node's processes.** Each Hub leads a session of its own. What it
    starts stays in that session when its parent ends and when the Hub
    ends, by a stop, a kill or by itself. So the harness knows a node's
    processes for as long as they live. "Powered off" ends them all,
    looks again, and fails the test if one is left. So does the end of
    a cluster.
*   **"Slow" delays pieces, not statements.** A relay cannot read an
    encrypted connection. It delays every piece that arrives from the
    node, a read of up to 16 KiB, one after another. A simple query
    waits once. The first use of a prepared statement on a connection
    waits twice. A new connection waits once for each piece of its
    handshake, six or seven times with TLS and a password;
    `Database::new_connection` measures the number, and a test states
    its bound from that. The calls are `Node::slow_database_pieces` and
    `Database::slow_pieces`.
*   **One fault at a time.** A node's way to the database is not cut,
    slowed or reconnected while the database as a whole is slowed or
    stopped, and the database as a whole is not slowed, stopped or
    restarted while a node's way is cut or slowed. Each such call fails
    the test with the reason. Starting the database undoes its stop and
    nothing else.
*   **A cut is exact and closes nothing.** Once the call that cuts a
    node has returned, no byte passes in either direction. While a node
    is cut, neither side learns that the other closed a connection. A
    relay is still not the network: a connection to it is always
    accepted, and TCP keep-alive never notices a cut.
*   **The harness's own database server** is stopped in order at the
    end of a cluster. A test fails if the server leaves a shared-memory
    segment or a file under `/dev/shm`. The superuser's password is in
    no file once the server has it, and the server's directory is
    closed to other users.
*   **The runtime directory.** A Hub on the testing backend keeps its
    runtime files in `run` below the data directory and has no key to
    put them elsewhere. So the nodes share that directory
    (`RuntimeDir::Shared`, the default). Only a node in a namespace of
    its own can have one of its own (`RuntimeDir::Own`); for any other
    node the harness refuses it with that reason.
*   **The balancer** closes a connection on which nothing passes for
    its idle limit, 75 seconds unless a test sets another. It removes
    the forwarded headers a browser sent and sends `X-Forwarded-For`,
    `X-Forwarded-Proto` and `X-Forwarded-Host` of its own; the nodes
    of a cluster with a balancer trust it as a proxy. It keeps no
    connection to a node: one request per connection. It does not try
    another node when one gives no answer, and one good check brings a
    node back. A test behind it is no evidence for what a real balancer
    does there.
*   **The balancer's ALB-like mode** (`BalancerOptions::alb()`,
    `ClusterOptions { alb: true, .. }`) behaves as an AWS Application Load
    Balancer does: its own opaque `AWSALB` cookie, which a node cannot
    move; a check that fails for a `404` as for a `503` and then moves
    sticky browsers; `X-Forwarded-For` appended to, and `X-Forwarded-Proto:
    https`. `tests/cluster_balancers_alb.rs` runs spaces on any node behind
    it; `tests/cluster_balancers_traefik.rs` runs a real Traefik (the
    binary of `OPENSEAT_TRAEFIK`, or `traefik` on the `PATH`) with the
    files of `tests/cluster/traefik/` in front of the nodes.

What the tests need:

*   The tests of the balancer need nothing.
*   The tests of a node's way to the database use the server that
    `OPENSEAT_TEST_POSTGRES` names, as the other tests of a Hub on
    PostgreSQL do. The variable names a file with the keys `host`, `port`,
    `admin_user`, `admin_password_file`, `tls` and `tls_ca_file`.
*   The tests that stop the database or shift its clock run a server of
    their own. They need the server programs `postgres` and `initdb`,
    version 15 or newer. The harness looks in
    `/usr/lib/postgresql/<version>/bin` and on the `PATH`;
    `OPENSEAT_TEST_POSTGRES_PROGRAMS` names another directory. The shifted
    clock needs the library `libfaketime.so.1` (the package `libfaketime`
    on Debian and Ubuntu); `OPENSEAT_TEST_SHIFT_LIBRARY` names it where it
    is not under `/usr/lib`.
*   Every test with a node needs the program `setsid` of util-linux.
*   The test of a node in a namespace of its own needs root, the programs
    `unshare` and `setpriv`, and `OPENSEAT_TEST_CLUSTER_USER` naming an
    unprivileged user. The Hub and the database server run as that user,
    with a small environment of their own.
    `OPENSEAT_TEST_PYTHON` names the Python of the node's configuration
    where it is not at `/usr/local/bin/python3`.

A test that lacks what it needs writes one line that begins with
`skipped:` and passes. `OPENSEAT_REQUIRE_CLUSTER=1` makes that a failure,
whatever the test lacks: the database, the programs, the library, or an
unprivileged user to run as when the test program is root.
`OPENSEAT_REQUIRE_CLUSTER_ROOT=1` does the same for the test that needs
root. With either variable one test fails unless every kind of test it
requires can run. CI sets the first in its `cluster` job. One step of
its `host` job sets both, names the one test that needs root exactly,
and fails unless that test ran.
`OPENSEAT_SKIP_POSTGRES=1` skips the tests with a database on purpose.
Without it, and without a server and the programs, one test fails and
says what is missing.

The harness starts several nodes on one database, with the test hooks
that a build with the feature `test-hooks` has (a stand-in for a file
system that misbehaves, a mount table that a file adds to, a node without
a deadline of runs). A release does not read the variables of those
hooks. The harness runs nodes on the testing backend (`process`) only.

## The dependency rule

A crate may depend only on the workspace crates listed for it in
`xtask/src/main.rs`. Every crate may use `openseat-types`; the helper uses
nothing else, and the client uses only `openseat-types` and
`openseat-telemetry`, so that neither pulls in the server. Only
`openseat-hub` depends on all of them.

```bash
cargo xtask check-deps
```

Only the code of a backend kind names that kind: its types, its
`BackendKind` variant, and the helper's socket. Everything else reaches a
backend through the set of backends.

```bash
cargo xtask check-kinds
```

`unsafe` code is forbidden by a workspace lint.

## Security

See [SECURITY.md](./SECURITY.md) for how to report a vulnerability. Read
the [Status](#status) first: this code is not yet a security boundary.

The helper and the proxy's request handling have been read by an automated
reviewer that did not write them, not yet by a person other than their
authors. [docs/security-review.md](./docs/security-review.md) records the
readings: what was found and fixed, what was examined and found sound, and
what was not reached.

## Licence

Apache-2.0. See [LICENSE](./LICENSE) and [NOTICE](./NOTICE).
