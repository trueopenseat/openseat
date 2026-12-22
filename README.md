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

**Not released.** You build from source, or build the package yourself.
The code implements stages 1 and 2a of the specification and part of
stages 2b and 3a; none of it is released.

*   **The `systemd` backend is the one for real use.** `openseat-hub check`
    has the helper attempt every forbidden action on the host at hand, and
    the Hub refuses deployments that need a protection the attempts did
    not see hold. It is installed and fully tested on Ubuntu 24.04 x86_64
    only.
*   **The `process` backend is for testing only.** It gives no isolation
    between applications, and none between an application and the Hub.
*   **This code is not yet a security boundary.** No person but its authors
    has read the helper and the proxy, and nothing is signed. Before it is
    used for code you do not trust, read [the full status](./docs/status.md)
    and the [known limitations](./docs/known-limitations.md).

## Quick start

[docs/install.md](./docs/install.md#quick-start-for-evaluation) has a quick
start for evaluation: build, write a small `hub.toml`, start the Hub, and
deploy a FastAPI application, on one Linux machine with Rust and uv.

## Documentation

The documentation website is at <https://trueopenseat.github.io/openseat/>.
The same pages are under [docs/](./docs/) in this repository. Start with:

*   [Installing](./docs/install.md) and [upgrading](./docs/upgrade.md)
*   [Configuration](./docs/configuration.md): every key of `hub.toml`
*   [The project file](./docs/project-file.md): `openseat.toml`
*   [The command line](./docs/cli.md)
*   [Content types](./docs/content-types.md)
*   [Troubleshooting](./docs/troubleshooting.md): one entry for each error
    code
*   [Coming from Posit Connect](./docs/from-connect.md)

The design is in the specification repository,
[openseat-apps-server-spec](https://github.com/trueopenseat/openseat-apps-server-spec).
The documents here describe what the code does, which in places is less
than the specification plans.

## Building

The Rust version is pinned in `rust-toolchain.toml`.

```bash
cargo build -p openseat-hub -p openseat-cli
OPENSEAT_SKIP_HOST_TESTS=1 cargo test --workspace --exclude openseat-helper
cargo xtask check-deps
cargo xtask check-kinds
```

The helper's tests need root. See [Building and
testing](./docs/building-and-testing.md), [The crates](./docs/the-crates.md)
and [The dependency rule](./docs/the-dependency-rule.md).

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
