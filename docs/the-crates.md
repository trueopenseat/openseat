# The crates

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
