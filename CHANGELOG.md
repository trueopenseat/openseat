# Changelog

Versions follow semantic versioning. No version has been released.

## Unreleased

The first implementation of stage 1 of the specification. It is for
evaluation and development on a machine where every publisher is trusted.
See the status and the known limitations in the [README](./README.md).

### What exists

- `openseat-hub`, the server. One listener serves the Hub's host and every
  space at `<space>.<content domain>`, over HTTP/1.1, with or without TLS.
  Commands: `serve`, `check`, `init-admin`, `detect-interpreters`, `backup`.
- `openseat`, the client. Commands: `login`, `logout`, `whoami`, `init`,
  `deploy`, `status`, `logs`, `events`, `versions`, `rollback`, `settings`,
  `secrets`, `access`, `restart`, `delete`, `content-types`, `tokens`,
  `admin`.
- Deployments in five phases: upload, plan, restore, start, activate. A
  failed deployment leaves the active version serving. Versions are kept for
  rollback.
- Three content types, written in Starlark: `fastapi`, `shiny-python` and
  `streamlit`. Python environments are built with uv from `uv.lock` or
  `pylock.toml`, and shared between versions with the same lockfile.
- Capacity and dispatch: instances with slots for sessions or requests,
  scaling between `min_instances` and `max_instances`, scale to zero, sticky
  sessions, draining of replaced versions, and a back-off for spaces whose
  instances crash.
- Changes of settings and secrets without a deployment. An instance with
  the change must become ready before the old ones are replaced.
- Local accounts with one-time first passwords, the roles `viewer`,
  `publisher` and `admin`, groups, tokens with scopes, and access rules for
  each space with the visibilities `private`, `all_users` and `public`.
- Secrets sealed with a key file; signed sessions and tokens.
- The metadata store on SQLite, with migrations and an event log.
- Adoption of running instances when the Hub restarts.
- Telemetry over OTLP: metrics, spans and the log lines of instances.
- The `process` execution backend, for testing only. It does not isolate
  content.
- The `systemd` execution backend and the root helper `openseat-helper`,
  with unit files and package metadata in `packaging/`. Written and tested
  against stand-ins. Never run under systemd.
- The documentation in `docs/`, and a test that fails when an error code
  has no entry in `docs/troubleshooting.md`.

### Not in this state

- No isolation that has been verified on a host. The host experiments of the
  specification (E1 to E12) are not done.
- R Shiny and Plumber. Their definitions are in the source tree and are not
  loaded.
- `content.mode = "same-origin"` is accepted by the configuration and not
  served.
- HTTP/2.
- Release packages.
