# Building and testing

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
    (see [docs/configuration.md](./configuration.md#what-a-hub-with-the-testing-backend-refuses));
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
*   **Elixir, Erlang, Hex and Rebar**, for the tests of Elixir builds
    (`elixir_build.rs` and the host test `host_elixir.rs`, both in
    `crates/openseat-exec/tests/`). `OPENSEAT_TEST_ELIXIR`
    names the program `elixir`, `OPENSEAT_TEST_ERLANG` the directory with
    `bin/erl`, and `OPENSEAT_TEST_MIX_HOME` the `MIX_HOME` with Hex and
    Rebar; `scripts/install-elixir.sh` installs all of them on x86_64 and
    prints the variables. Without them the tests fail;
    `OPENSEAT_SKIP_ELIXIR_TESTS=1` skips them and says so. The packages come
    from a repository that the tests start themselves. The end-to-end test
    of an application on the Hub, `crates/openseat-hub/tests/e2e_elixir.rs`,
    needs the same.
*   **esbuild, tailwind and the internet**, for the tests of a real Phoenix
    project (`crates/openseat-hub/tests/e2e_browser_elixir.rs`, and
    `e2e_systemd_elixir.rs` on a host). They also need the Elixir above and
    the browser below. `OPENSEAT_TEST_ESBUILD` and `OPENSEAT_TEST_TAILWIND`
    name the programs, which `scripts/install-elixir.sh` installs too; each
    file's name ends with its version. The packages come from `repo.hex.pm`
    and `github.com` through the Hub's own build proxy, which connects to
    them directly, on port 443. The Hub runs
    `/usr/lib/openseat/openseat-mix`: put it there on a test machine with
    `sudo install -D target/debug/openseat-mix /usr/lib/openseat/openseat-mix`
    (`scripts/host-tests.sh` does it by itself). Without one of these the
    tests fail; `OPENSEAT_SKIP_PHOENIX_TESTS=1` skips them and says so. In CI
    they run where the other slow tests do, never on a push.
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
`tests/g3_isolation.rs`, `tests/host_rust.rs` and `tests/host_elixir.rs` of
`openseat-exec` (the hostile fixture of
acceptance test G-3 is in `tests/fixtures/hostile/`), and
`tests/e2e_systemd*.rs` of `openseat-hub`. On a machine without systemd they
fail. They do not skip themselves, because a security test that is silently
skipped looks like one that passed. Setting the variable to `1` says by
name that they are not run; each then reports that it was skipped.

`scripts/host-tests.sh` runs them, as root, beside an installed Hub if one
is there: its units, sockets and directories are those of the namespaces
`t` and `hostile` (`isolation.namespace`, C156), it runs the tests' Hubs as
the user `ostest-hub`, and it fails if the default prefix's units or
`/run/openseat` changed. Without an argument it boots
systemd in private PID and mount namespaces (`scripts/boot-systemd-ns.sh`),
for machines whose own PID 1 is not systemd, and leaves it running for the
next run (`OPENSEAT_NS_DIR=target/host-tests scripts/boot-systemd-ns.sh stop`
ends it); with `--on-host` it uses a
normally booted test host. Where the kernel's list of control-group
controllers lacks memory, pids or cpu, the tests print that limits were
not verified, and do not count them as passed. They have run in the
namespaces of one virtual machine, where limits could not be verified; no
machine has run them with `--on-host`.

The CI workflow in `.github/workflows/ci.yml` sets the variable, installs uv
and runs the helper's tests as root and all others as the runner's user. The workflow has not run yet, so it is untested.

Two independent readings by an automated reviewer are recorded in
[docs/security-review.md](./security-review.md). The first, of the code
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

## The cluster harness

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
