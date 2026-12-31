# The crates

| Crate | What it is |
| --- | --- |
| `openseat-types` | Shared types: identifiers, error codes, units, the configuration file, the project file, settings, plans, specs, events, paths, and the API's requests and responses. |
| `openseat-telemetry` | OpenTelemetry set-up, metric names, request ids and log following. |
| `openseat-store` | The metadata store: repository interfaces, the SQLite and PostgreSQL implementations, migrations and a conformance suite. |
| `openseat-secrets` | Key files, sealing of secret values, and signing. |
| `openseat-content` | Content types: the Starlark engine, the registry and the built-in definitions. |
| `openseat-exec` | The execution backend interface, the `process`, `systemd`, `podman` and `kubernetes` backends, a fake for tests, environment builds and the build proxy. |
| `openseat-helper` | The privileged helper of the `systemd` backend. A binary that runs as root. |
| `openseat-shim` | The first process of every container of the `podman` backend, and the library it shares with the helper. |
| `openseat-agent` | The network side of a content pod of the `kubernetes` backend. |
| `openseat-mix` | The program that fetches and unpacks the packages of an Elixir build inside the build's sandbox, and names the release at its end. |
| `openseat-dispatch` | Capacity and dispatch: instances, slots, sessions, the scaler and the crash back-off. |
| `openseat-auth` | Sign-in, sessions, tokens, roles, galaxies with their members, and access decisions. |
| `openseat-pam` | The root program that checks passwords of host accounts through PAM. |
| `openseat-integrations` | Connections to external services, their tokens, and fetching Git sources. |
| `openseat-mail` | The text of a mail about a run, and sending it. |
| `openseat-proxy` | The request path to instances: routing by host, header rewriting, WebSocket upgrades. |
| `openseat-deploy` | Bundles, deployments, changes of settings and secrets, volumes, and retention. |
| `openseat-ext-connect` | The Posit Connect extension: the converter of Connect's bundles, and the routes that Connect's publishing clients call. |
| `openseat-hub` | The server binary `openseat-hub`: the listener, the API, the sign-in pages and the operator's commands. |
| `openseat-cli` | The client binary `openseat`. |
| `xtask` | Repository tasks: `cargo xtask check-deps` and `cargo xtask check-kinds`. |
