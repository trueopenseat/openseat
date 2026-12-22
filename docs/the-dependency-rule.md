# The dependency rule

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
