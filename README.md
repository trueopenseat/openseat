# True Open Seat Hub

A server for publishing data applications and APIs on your own
infrastructure: R Shiny, Shiny for Python, FastAPI, Streamlit and Plumber. It
is an open-source alternative to Posit Connect.

**Status: early development. Nothing here can be installed or run as a
server yet.**

The design is in the specification repository,
[openseat-apps-server-spec](https://github.com/trueopenseat/openseat-apps-server-spec).
This repository follows the build order of its stage 1 document.

| Step | Crate | State |
| --- | --- | --- |
| 1 | `openseat-types` | Identifiers, error codes, units, the project file, settings, plans, specs, events, paths. The API request and response types are not written yet. |
| 2 | `openseat-store` | The schema of stage 1 as migration 1; the SQLite store with users, spaces, leases and the event log; the conformance suite. The other tables have no repository yet. |
| 3 | `openseat-secrets`, `openseat-telemetry` | Not started |
| 4 | `openseat-content` | Not started |
| 5 | `openseat-helper`, `openseat-exec` | Not started. Waits for the host experiments of the specification |
| 6 | `openseat-dispatch` | Not started |
| 7 | `openseat-auth`, `openseat-proxy` | Not started |
| 8 | `openseat-deploy` | Not started |
| 9 | `openseat-hub`, `openseat-cli` | Not started |

## Building

The Rust version is pinned in `rust-toolchain.toml`.

```bash
cargo test --workspace
```

```bash
cargo clippy --workspace --all-targets -- -D warnings
```

```bash
cargo xtask check-deps
```

`check-deps` enforces the dependency rule of the specification: a crate may
depend only on the workspace crates listed for it in `xtask/src/main.rs`.

## Licence

Apache-2.0. See [LICENSE](./LICENSE) and [NOTICE](./NOTICE).
