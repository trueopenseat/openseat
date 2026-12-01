#!/bin/bash
# Runs the host tests: the tests that need a real systemd and the real
# openseat-helper. They are the only evidence that the sandbox holds, so
# they fail on a machine that cannot run them; nothing here skips silently.
#
#   scripts/host-tests.sh              in a systemd booted in private PID and
#                                      mount namespaces (containers, sandboxes)
#   scripts/host-tests.sh --on-host    on this machine's own systemd: a normally
#                                      booted TEST host (see below)
#   scripts/host-tests.sh ... NAME     only the test programs whose name
#                                      contains NAME (host_systemd, conformance, g3,
#                                      e2e)
#
# Needs root, cargo, uv, a Python 3 under /usr, and `pasta` (package
# `passt`): every instance with network access gets a network namespace
# of its own through it. The tests reach pypi.org.
#
# What it does:
#   1. builds the helper, the Hub, the CLI and the test programs;
#   2. (without --on-host) boots systemd in namespaces with
#      scripts/boot-systemd-ns.sh, unless one is already running;
#   3. inside: creates the system user `openseat` if the machine has none
#      (useradd --system), writes two test configurations into a new state
#      directory, and starts two helpers from the build directory as
#      transient units: the ordinary one, and one whose `tools.uv` is the
#      hostile build step of acceptance test G-3;
#   4. runs the helper's host tests as root and the others as `openseat`;
#   5. stops the helpers and the units they started.
#
# On a normally booted host (--on-host): use a test machine, not one in
# service. The script uses the real /run/openseat, /run/openseat-helper and
# /run/userdb, so the packaged openseat-helper.socket and openseat-hub.service
# must be stopped first; it refuses to run while they are active. Nothing is
# installed: the helper runs from the build directory.
#
# Environment:
#   OPENSEAT_HOST_WORK   where state is kept (default: target/host-tests).
#                        Each run gets a new directory below it; old ones
#                        are left for inspection and can be removed by hand.
#   OPENSEAT_NS_DIR      where the namespace's systemd.pid is kept (default:
#                        OPENSEAT_HOST_WORK). Point it at an existing
#                        namespace to reuse it.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
work=${OPENSEAT_HOST_WORK:-$repo/target/host-tests}
ns_dir=${OPENSEAT_NS_DIR:-$work}
mode=namespace
filter=
inner=

while [ $# -gt 0 ]; do
  case "$1" in
    --on-host) mode=host ;;
    --inner) inner=$2; shift ;;
    -h|--help) sed -n '2,40p' "$0"; exit 0 ;;
    *) filter=$1 ;;
  esac
  shift
done

say() { echo "host-tests: $*"; }
die() { echo "host-tests: $*" >&2; exit 1; }

[ "$(id -u)" = 0 ] || die "this script needs root: it starts the root helper and switches to the user openseat"

# ---------------------------------------------------------------------------
# Inside: systemd is the service manager here.
if [ -n "$inner" ]; then
  list=$inner
  state=$(dirname "$list")
  [ -d /run/systemd/system ] || die "systemd is not the service manager here"

  if ! id openseat >/dev/null 2>&1; then
    say "creating the system user openseat (useradd --system)"
    useradd --system --home-dir /var/lib/openseat --shell /usr/sbin/nologin openseat
  fi
  [ -x /usr/bin/pasta ] || die "/usr/bin/pasta is missing: install the package passt (apt install passt)"
  if ! grep -Eq '^passwd:.*systemd' /etc/nsswitch.conf; then
    say "WARNING: /etc/nsswitch.conf does not list systemd for passwd; units will fail with"
    say "         status 217 until libnss-systemd is installed (apt install libnss-systemd)"
  fi

  for unit in openseat-helper.socket openseat-helper.service openseat-hub.service; do
    if systemctl is-active --quiet "$unit"; then
      die "$unit is active; stop the packaged services before running host tests on this machine"
    fi
  done

  python=$(command -v python3.13 || command -v python3.12 || command -v python3)
  python=$(readlink -f "$python")
  case "$python" in /usr/*) ;; *) die "the Python interpreter $python is not under /usr, where a unit can see it";; esac
  version=$("$python" -c 'import platform; print(platform.python_version())')
  uv=$(command -v uv) || die "uv is not on the PATH"

  install -d -m 0755 "$state" "$state/bin"
  install -m 0755 "$uv" "$state/bin/uv"
  install -m 0755 "$repo/tests/fixtures/hostile/build/build-step.py" "$state/bin/hostile-build-step"
  for data in data hostile-data; do
    install -d -o openseat -g openseat -m 0700 "$state/$data"
    for d in bundles envs builds spaces logs logs/instances logs/builds logs/deployments; do
      install -d -o openseat -g openseat -m 0700 "$state/$data/$d"
    done
  done
  install -d -o openseat -g openseat -m 0700 "$state/keys" "$state/home"

  config() { # file data-dir uv first-id last-id
    cat > "$1" <<TOML
# Written by scripts/host-tests.sh for one test run. Not for an installation.
[server]
hub_host = "localhost"
listen = "127.0.0.1:18080"
data_dir = "$2"
keys_dir = "$state/keys"
allow_insecure_cookies = true

[content]
mode = "subdomain"
domain = "apps.test"

[isolation]
uid_range = [$4, $5]

[limits]
cpu = 4
memory = "4GiB"
pids = 512

[builds]
cpu = 2
memory = "4GiB"
timeout = "10m"

[[interpreters.python]]
version = "$version"
path = "$python"

[tools]
uv = "$3"

[[backends]]
name = "systemd"
kind = "systemd"
default = true
TOML
    chown root:openseat "$1"; chmod 0640 "$1"
  }
  # Two helpers must never give the same user id to two units.
  config "$state/hub.toml" "$state/data" "$state/bin/uv" 61184 63999
  config "$state/hostile-build.toml" "$state/hostile-data" "$state/bin/hostile-build-step" 64000 65519

  stop_all() {
    systemctl stop openseat-test-helper.service openseat-test-hostile-helper.service 2>/dev/null || true
    systemctl stop 'openseat-i-*.service' 'openseat-b-*.service' 'openseat-p-*.service' 2>/dev/null || true
    # The network units of instances; each removes its namespace as it stops.
    systemctl stop 'openseat-n-*.service' 2>/dev/null || true
    systemctl reset-failed 'openseat-*' 2>/dev/null || true
  }
  stop_all
  # What an earlier run left in the runtime directories.
  for dir in /run/openseat /run/openseat-hostile; do
    if [ -d "$dir" ]; then find "$dir" -mindepth 1 -delete 2>/dev/null || true; fi
  done
  install -d -o openseat -g openseat -m 0711 /run/openseat /run/openseat/i /run/openseat-hostile /run/openseat-hostile/i
  install -d -o root -g openseat -m 0750 /run/openseat-helper

  helper=$repo/target/debug/openseat-helper
  # What an operator behind a TLS-inspecting network sets on the helper's unit.
  pass=()
  for name in SSL_CERT_FILE UV_NATIVE_TLS UV_SYSTEM_CERTS; do
    if [ -n "${!name:-}" ]; then pass+=("--setenv=$name=${!name}"); fi
  done
  systemd-run --quiet --unit=openseat-test-helper --collect "${pass[@]}" \
    -p StandardOutput="append:$state/helper.log" -p StandardError="append:$state/helper.log" \
    "$helper" --config "$state/hub.toml" --socket /run/openseat-helper/helper.sock
  systemd-run --quiet --unit=openseat-test-hostile-helper --collect "${pass[@]}" \
    -p StandardOutput="append:$state/hostile-helper.log" -p StandardError="append:$state/hostile-helper.log" \
    "$helper" --config "$state/hostile-build.toml" --socket /run/openseat-helper/hostile-build.sock \
    --run-dir /run/openseat-hostile
  for socket in helper.sock hostile-build.sock; do
    for i in $(seq 50); do [ -S "/run/openseat-helper/$socket" ] && break; sleep 0.1; done
    [ -S "/run/openseat-helper/$socket" ] || { tail -5 "$state"/*helper.log; stop_all; die "the helper did not start"; }
  done

  controllers=$(cat /sys/fs/cgroup/system.slice/cgroup.controllers 2>/dev/null || cat /sys/fs/cgroup/cgroup.controllers)
  say "systemd $(systemctl --version | head -1 | cut -d' ' -f2), control-group controllers for units: ${controllers:-none}"
  for needed in memory pids cpu; do
    case " $controllers " in *" $needed "*) ;; *)
      say "NOTE: no \`$needed\` controller here: resource limits CANNOT be verified on this machine."
      say "      The tests that need it print that they did not verify it; they do not pass it." ;;
    esac
  done

  export OPENSEAT_HOST_CONFIG="$state/hub.toml"
  export OPENSEAT_HOST_HOSTILE_CONFIG="$state/hostile-build.toml"
  export OPENSEAT_HOST_HOSTILE_SOCKET=/run/openseat-helper/hostile-build.sock
  export OPENSEAT_HOST_HOSTILE_RUN_DIR=/run/openseat-hostile
  export OPENSEAT_CLI_BINARY="$repo/target/debug/openseat"
  unset OPENSEAT_SKIP_HOST_TESTS

  failed=0; ran=0
  while read -r who binary; do
    name=$(basename "$binary")
    if [ -n "$filter" ] && [[ "$name" != *"$filter"* ]]; then continue; fi
    ran=$((ran + 1))
    say "running $name as $who"
    if [ "$who" = root ]; then
      "$binary" --test-threads=1 --nocapture || failed=$((failed + 1))
    else
      # /tmp of the tests is the namespace's; HOME is in the state directory.
      setpriv --reuid=openseat --regid=openseat --init-groups \
        env HOME="$state/home" "$binary" --test-threads=1 --nocapture || failed=$((failed + 1))
    fi
  done < "$list"
  stop_all
  say "$ran test programs run, $failed failed; state and logs are in $state"
  [ "$failed" = 0 ] && [ "$ran" -gt 0 ]
  exit
fi

# ---------------------------------------------------------------------------
# Outside: build, find or boot a systemd, go inside.
cd "$repo"
say "building"
cargo build -q -p openseat-helper -p openseat-hub -p openseat-cli
state=$work/run-$(date +%Y%m%d-%H%M%S)-$$
mkdir -p "$state"
chmod 0755 "$work" "$state"
list=$state/tests.list
: > "$list"
programs() { # user, then cargo test arguments
  local who=$1; shift
  cargo test -q --no-run --message-format=json "$@" 2>"$state/build.err" \
    | python3 -c '
import json, sys
for line in sys.stdin:
    try: m = json.loads(line)
    except ValueError: continue
    if m.get("reason") == "compiler-artifact" and m.get("profile", {}).get("test") and m.get("executable"):
        print(sys.argv[1], m["executable"])' "$who" >> "$list"
}
programs root -p openseat-helper --test host_systemd \
  && programs openseat -p openseat-exec --test systemd_conformance --test g3_isolation \
  && programs openseat -p openseat-hub --test e2e_systemd \
  || { cat "$state/build.err" >&2; die "a test program did not build"; }
[ "$(wc -l < "$list")" = 4 ] || die "expected four test programs, built: $(cat "$list")"

if [ "$mode" = host ]; then
  [ -d /run/systemd/system ] || die "--on-host needs systemd as this machine's service manager"
  exec "$repo/scripts/host-tests.sh" --inner "$list" ${filter:+"$filter"}
fi

pid=
if [ -s "$ns_dir/systemd.pid" ]; then
  pid=$(cat "$ns_dir/systemd.pid")
  # Any answer will do: a systemd with a failed unit says "degraded".
  if ! nsenter -t "$pid" -m -p systemctl show --property=Version >/dev/null 2>&1; then pid=; fi
fi
if [ -z "$pid" ]; then
  say "booting systemd in private PID and mount namespaces"
  OPENSEAT_NS_DIR="$ns_dir" "$repo/scripts/boot-systemd-ns.sh" start
  pid=$(cat "$ns_dir/systemd.pid")
else
  say "using the systemd already running in namespaces (PID $pid)"
fi
exec nsenter -t "$pid" -m -p "$repo/scripts/host-tests.sh" --inner "$list" ${filter:+"$filter"}
