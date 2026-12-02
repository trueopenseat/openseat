#!/usr/bin/env bash
# A Hub with the testing-only `process` backend in a scratch directory,
# for tests/soak/soak.sh on a machine without the installed package.
#
#   hub-process.sh WORK BIN_DIR setup    write hub.toml, create the admin
#   hub-process.sh WORK BIN_DIR start    start `openseat-hub serve`
#   hub-process.sh WORK BIN_DIR stop     SIGTERM, and SIGKILL after 30 s
#   hub-process.sh WORK BIN_DIR restart  stop, then start
#
# The Hub's PID is in WORK/hub.pid, its output in WORK/hub.log, the
# one-time password of `admin` in WORK/otp, the port in WORK/port.
set -euo pipefail

work=$1
bin=$2
action=$3

die() {
    echo "hub-process: $*" >&2
    exit 1
}

running() {
    [ -s "$work/hub.pid" ] && kill -0 "$(cat "$work/hub.pid")" 2>/dev/null
}

start() {
    if running; then die "the Hub runs already, as process $(cat "$work/hub.pid")"; fi
    # Many sockets at once are part of the load.
    ulimit -n "$(ulimit -Hn)"
    # As in the packaged unit: see packaging/openseat-hub.service.
    MALLOC_ARENA_MAX=2 MALLOC_TRIM_THRESHOLD_=131072 MALLOC_MMAP_THRESHOLD_=131072 setsid "$bin/openseat-hub" serve --config "$work/hub.toml" \
        </dev/null >>"$work/hub.log" 2>&1 &
    echo $! >"$work/hub.pid"
}

stop() {
    local pid waited=0
    running || return 0
    pid=$(cat "$work/hub.pid")
    kill -TERM "$pid"
    while kill -0 "$pid" 2>/dev/null; do
        # A process that ended and was not reaped yet still has a PID.
        if grep -q '^State:.*zombie' "/proc/$pid/status" 2>/dev/null; then break; fi
        if [ "$waited" -ge 300 ]; then
            echo "hub-process: the Hub did not stop within 30 s of SIGTERM; killing it" >&2
            kill -KILL "$pid" 2>/dev/null || true
            break
        fi
        sleep 0.1
        waited=$((waited + 1))
    done
    rm -f "$work/hub.pid"
}

case "$action" in
setup)
    [ ! -e "$work/hub.toml" ] || die "$work/hub.toml exists; give a new directory"
    uv=$(command -v uv) || die "uv is not on the PATH"
    # An interpreter that stays: not the one of a throwaway environment.
    python=$(readlink -f "$(command -v python3)")
    version=$("$python" -c 'import platform; print(platform.python_version())')
    port=$("$python" -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
    mkdir -p "$work"
    echo "$port" >"$work/port"
    cat >"$work/hub.toml" <<TOML
[server]
hub_host = "localhost"
listen = "127.0.0.1:$port"
data_dir = "$work/data"
keys_dir = "$work/keys"
allow_insecure_cookies = true

[content]
mode = "subdomain"
domain = "apps.test"

[tools]
uv = "$uv"

[[interpreters.python]]
version = "$version"
path = "$python"

[[backends]]
name = "testing"
kind = "process"
default = true
TOML
    "$bin/openseat-hub" init-admin --config "$work/hub.toml" >"$work/otp"
    ;;
start) start ;;
stop) stop ;;
restart)
    stop
    start
    ;;
*) die "unknown action '$action'" ;;
esac
