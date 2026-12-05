#!/usr/bin/env bash
# The client of stage 1 against the Hub of today: the promise of the design
# of stage 2a that "a stage 1 CLI works against a stage 2a server without the
# new commands".
#
#   tests/e2e/stage1-client.sh
#
# It builds the `openseat` client as it was at the last commit of stage 1
# (STAGE1 below) from a copy of that commit taken with `git archive`, and
# the `openseat-hub` of this checkout. It starts that Hub with the
# testing-only `process` backend in `subdomain` mode, on 127.0.0.1, and with
# the old client signs the administrator in with the one-time password,
# deploys the FastAPI fixture (`init`, `deploy`), asks for the space's
# `status` and `logs`, opens the space through the Hub, and deletes it.
#
# Needs git with the history of STAGE1 (a shallow clone fetches it), cargo,
# uv on the PATH, a Python 3 (OPENSEAT_E2E_PYTHON, default
# /usr/local/bin/python3, else the python3 of the PATH), and a network that
# reaches pypi.org. It runs as an unprivileged user, on a machine where
# neither the helper nor openseat-pam is set up: a Hub on the testing
# backend refuses to start otherwise. It changes nothing outside its work
# directory. It stops at the first step that does not work, prints the
# Hub's log and exits 1.
#
# Environment:
#   OPENSEAT_E2E_WORK   the work directory; it must not exist yet. Default:
#                       a new temporary directory, removed at the end.
#   CARGO_TARGET_DIR    where this checkout's Hub is built (default: target).
#                       The old client is built in the work directory.
set -euo pipefail

# The last commit of stage 1.
STAGE1=779cd4f0bb07bd62eff971518a4fe264320250b9

repo=$(cd "$(dirname "$0")/../.." && pwd)
fixture=$repo/crates/openseat-hub/tests/fixtures/fastapi
space=stage1-client
admin_password="a long password for the stage 1 client"

say() { echo "stage1-client: $*"; }
step_name=start
step() {
    step_name=$1
    say "--- $1"
}
fail() {
    echo "stage1-client: FAILED in step \"$step_name\": $*" >&2
    if [ -f "${work:-/nonexistent}/hub.log" ]; then
        echo "--- the Hub's log:" >&2
        tail -n 100 "$work/hub.log" >&2
    fi
    exit 1
}

if [ -n "${OPENSEAT_E2E_WORK:-}" ]; then
    work=$OPENSEAT_E2E_WORK
    [ ! -e "$work" ] || { echo "stage1-client: $work exists already" >&2; exit 1; }
    mkdir -p "$work"
    keep_work=1
else
    work=$(mktemp -d /tmp/osh-stage1.XXXXXX)
    keep_work=0
fi
hub_pid=
cleanup() {
    if [ -n "$hub_pid" ]; then
        kill "$hub_pid" 2>/dev/null || true
        wait "$hub_pid" 2>/dev/null || true
    fi
    if [ "$keep_work" = 0 ]; then
        # The environments the Hub built have directories without the
        # write bit.
        chmod -R u+w "$work" 2>/dev/null || true
        rm -rf "$work" || true
    fi
}
trap cleanup EXIT

python=${OPENSEAT_E2E_PYTHON:-}
if [ -z "$python" ]; then
    if [ -x /usr/local/bin/python3 ]; then
        python=/usr/local/bin/python3
    else
        python=$(command -v python3) || fail "no python3"
    fi
fi
uv=$(command -v uv) || fail "uv is not on the PATH"

# ---------------------------------------------------------------------------
step "build the client of stage 1"
if ! git -C "$repo" cat-file -e "$STAGE1^{commit}" 2>/dev/null; then
    git -C "$repo" fetch --quiet --depth 1 origin "$STAGE1" \
        || fail "cannot fetch $STAGE1"
fi
mkdir -p "$work/stage1"
git -C "$repo" archive "$STAGE1" | tar -x -C "$work/stage1"
(cd "$work/stage1" && cargo build --quiet --locked -p openseat-cli \
    --target-dir "$work/stage1-target") || fail "the old client does not build"
old_cli=$work/stage1-target/debug/openseat
"$old_cli" --version

step "build this checkout's Hub"
(cd "$repo" && cargo build --quiet --locked -p openseat-hub) || fail "the Hub does not build"
hub=${CARGO_TARGET_DIR:-$repo/target}/debug/openseat-hub
[ -x "$hub" ] || fail "no Hub at $hub"

# ---------------------------------------------------------------------------
step "start the Hub"
port=$("$python" -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
version=$("$python" -c 'import sys; print("%d.%d.%d" % sys.version_info[:3])')
cat > "$work/hub.toml" <<EOF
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
EOF
otp=$("$hub" init-admin --config "$work/hub.toml" | tail -n 1 | tr -d '[:space:]')
[ -n "$otp" ] || fail "init-admin printed no password"
"$hub" serve --config "$work/hub.toml" > "$work/hub.log" 2>&1 &
hub_pid=$!
for _ in $(seq 600); do
    if curl -fsS "http://127.0.0.1:$port/api/v1/meta" -H "Host: localhost:$port" > /dev/null 2>&1; then
        break
    fi
    kill -0 "$hub_pid" 2>/dev/null || fail "the Hub ended at start"
    sleep 0.1
done
curl -fsS "http://127.0.0.1:$port/api/v1/meta" -H "Host: localhost:$port" > /dev/null \
    || fail "the Hub does not answer"

# The old client, with a configuration of its own and no proxy.
old() {
    env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy \
        -u OPENSEAT_SERVER -u OPENSEAT_TOKEN -u OPENSEAT_PROFILE \
        OPENSEAT_CONFIG_DIR="$work/cli" "$old_cli" "$@"
}

# ---------------------------------------------------------------------------
step "login with a password"
printf '%s\n%s\n' "$otp" "$admin_password" \
    | old login --server "http://localhost:$port" --username admin --password-stdin \
    || fail "the old client cannot sign in"
old whoami | grep -q admin || fail "whoami does not name the administrator"

step "deploy the FastAPI fixture"
project=$work/project
mkdir -p "$project"
cp "$fixture"/* "$project"/
(cd "$project" && old init --name "$space") || fail "init"
grep -q 'type = "fastapi"' "$project/openseat.toml" || fail "init did not detect fastapi: $(cat "$project/openseat.toml")"
(cd "$project" && old deploy) || fail "deploy"

step "status"
status=$(old status --space "$space") || fail "status"
echo "$status"
echo "$status" | grep -q "serving\|idle" || fail "status does not say the space is up"

step "open the space"
token=$(sed -n 's/^token = "\(.*\)"$/\1/p' "$work/cli/config.toml" | head -n 1)
[ -n "$token" ] || fail "the old client stored no token"
answer=$(curl -fsS "http://127.0.0.1:$port/" -H "Host: $space.apps.test:$port" \
    -H "Authorization: Bearer $token") || fail "the space does not answer"
echo "$answer"
echo "$answer" | grep -q '"version"' || fail "the space did not answer as the fixture does"

step "logs"
logs=$(old logs --space "$space") || fail "logs"
echo "$logs" | grep -q "Uvicorn running" || fail "the log does not show the application: $logs"

step "delete"
old delete --space "$space" --yes || fail "delete"
if old status --space "$space" > /dev/null 2>&1; then
    fail "the space is still there"
fi

say "the client of stage 1 works against this Hub"
