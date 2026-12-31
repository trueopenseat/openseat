# The trial of an Elixir build in the sandbox

Research for the environment kind `elixir_mix`. It is not a test of the Hub:
of the Hub's programs only `openseat-helper` runs, as the first program of
each unit.

`trial.sh` takes a Mix project through the steps the kind is to take, each in
a transient unit of systemd with the properties that
`crates/openseat-helper/src/unit.rs` gives a unit of that sort:

| Step | Unit | Network |
| --- | --- | --- |
| Fetch and unpack (`fetch.py`) | A build with the relay and a proxy (`proxy.py`) that knows two hosts | `repo.hex.pm`, `github.com` |
| `mix deps.compile`, `mix compile`, the assets, `mix release` | A build without them, one unit for each command | Its own loopback |
| The migration | A run | `deny`, or `allow` through `pasta` |
| The start, one request, `SIGTERM` | An instance | The same |

It ends with what the unit left in every place it can write to.

```sh
cargo build -p openseat-helper
sudo tests/research/elixir/trial.sh \
  /opt/elixir/1.18.4/bin/elixir /opt/erlang/27.3.4 /opt/elixir/mix-1.18 PROJECT
```

It needs root, systemd 254 or later, `python3`, `git`, a C compiler for
packages with native code, and `pasta` for `allow`. Where systemd is not the
first process, `scripts/boot-systemd-ns.sh` boots one for the trial; it has no
controllers there, so CPU, memory and process limits are not enforced. Never
run a project you do not trust: only the sandbox under trial holds it.

`fetch.py` understands a lockfile as Mix writes it and checks each archive.
It is no lockfile reader to build on.

## Variables

All are optional.

| Variable | Meaning |
| --- | --- |
| `OPENSEAT_TRIAL_HELPER` | The helper's program. Default: `target/debug/openseat-helper` |
| `OPENSEAT_TRIAL_ESBUILD` | An `esbuild` to place for the project |
| `OPENSEAT_TRIAL_TAILWIND` | A `tailwind`, as `VERSION=FILE` |
| `OPENSEAT_TRIAL_ASSETS` | The words after `mix` that make the assets; empty for none. Default: `do deps.loadpaths --no-deps-check + assets.deploy` |
| `OPENSEAT_TRIAL_RELEASE` | The release, for a project with several |
| `OPENSEAT_TRIAL_MIGRATE` | The function to migrate with, such as `Hello.Release.migrate` |
| `OPENSEAT_TRIAL_ENV` | A file with the project's own variables, one `NAME=value` on a line |
| `OPENSEAT_TRIAL_NETWORK` | `deny` (default) or `allow`, for the migration and the instance |
| `OPENSEAT_TRIAL_RELEASE_TMP` | `RELEASE_TMP` of the release; empty for none. Default: `/tmp/openseat-release` |
| `OPENSEAT_TRIAL_LOOPBACK` | `0`: compile as the Rust kind does, with Unix sockets only. Mix 1.18 fails so |
| `OPENSEAT_TRIAL_MDWX` | `1`: `MemoryDenyWriteExecute`, which none of these units has |
| `OPENSEAT_TRIAL_USR` | The unpacked root of another distribution, whose `/usr` and `/etc` files the units see |
| `OPENSEAT_TRIAL_BUILD_ENV` | More `NAME=value` words for the compile units |
| `OPENSEAT_TRIAL_FIRST` | A shell script to run in the compile unit first |
| `OPENSEAT_TRIAL_INSPECT` | A shell script to run as root beside the instance, with `MAIN`, `DIR` and `IN` |
| `OPENSEAT_TRIAL_DEPS`, `OPENSEAT_TRIAL_BUILT` | Packages, or an environment, of an earlier trial, to save time |
| `OPENSEAT_TRIAL_BUILD_ONLY`, `OPENSEAT_TRIAL_GO_ON` | `1`: stop after the build; go on after a failed migration |
| `OPENSEAT_TRIAL_DIR` | The trial's directory, kept after it. Not beneath `/tmp`. Default: a new one, removed |
| `OPENSEAT_TRIAL_LINES` | How many lines of each step's log to show |

## What differs from the helper's units

*   Properties are given to `systemd-run` as text and not over D-Bus, and the
    log and the variables are files that systemd opens.
*   Each command of a build has a unit of its own. The helper gives them all
    to one unit; systemd makes the mounts anew for each command there too.
*   The step that writes a run's result (`ExecStopPost`) is left out.

The results are in `docs/research/experiments-elixir.md` of the specification
repository.
