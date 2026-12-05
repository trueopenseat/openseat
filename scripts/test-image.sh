#!/usr/bin/env bash
# Tests the image to try the Hub (scripts/build-image.sh), as the
# verification plan of stage 4 asks for piece 4.2-B:
#
#   - the testing-only statement is in the image's labels;
#   - the image's user is 10001, not root; no file in it has a set-user-id
#     or set-group-id bit; its first process is tini;
#   - run with a read-only root, no capability, `no-new-privileges`, a
#     memory-backed /tmp and a volume: `check` and the start log begin with
#     "TESTING ONLY: content is not isolated", the Hub starts, the FastAPI
#     fixture deploys with the client from this machine and serves, and
#     `survives_hub_restart` is reported missing;
#   - after the fixture's instances have been stopped, no process of theirs
#     remains, zombie or not (/proc read through `docker exec`);
#   - the Hub stops on `docker stop`.
#
# Usage: scripts/test-image.sh <image>
#
# Environment:
#   OPENSEAT_IMAGE_TEST_CLI   The client to deploy with. Default:
#                             target/release/openseat, or
#                             $CARGO_TARGET_DIR/release/openseat.
#   OPENSEAT_IMAGE_TEST_DOCKER_ARGS
#                             More arguments for each `docker run`, split
#                             at spaces, for a site that needs them (a
#                             proxy, a certificate authority).
#
# Needs docker, curl and a network that reaches pypi.org from a container.
# It creates one volume and one container, both removed at the end. It
# stops at the first check that fails, prints the Hub's log and exits 1.
set -euo pipefail

TESTING_LINE="TESTING ONLY: content is not isolated"

image=${1:-}
[ -n "$image" ] || { echo "usage: scripts/test-image.sh <image>" >&2; exit 2; }
repo=$(cd "$(dirname "$0")/.." && pwd)
fixture=$repo/crates/openseat-hub/tests/fixtures/fastapi
cli=${OPENSEAT_IMAGE_TEST_CLI:-${CARGO_TARGET_DIR:-$repo/target}/release/openseat}
# Deliberately split at spaces.
# shellcheck disable=SC2206
extra=(${OPENSEAT_IMAGE_TEST_DOCKER_ARGS:-})
space="image-test"
admin_password="a long password for the image test"

run=$(date +%s)-$$
volume=openseat-image-test-$run
container=openseat-image-test-$run
work=$(mktemp -d "${TMPDIR:-/tmp}/openseat-image-test.XXXXXX")

say() { echo "test-image: $*"; }
step_name=start
step() {
    step_name=$1
    say "--- $1"
}
fail() {
    echo "test-image: FAILED in step \"$step_name\": $*" >&2
    if docker container inspect "$container" >/dev/null 2>&1; then
        echo "--- the Hub's log:" >&2
        docker logs "$container" 2>&1 | tail -n 100 >&2
    fi
    exit 1
}
cleanup() {
    docker rm --force --volumes "$container" >/dev/null 2>&1 || true
    docker rm --force --volumes "$container-files" >/dev/null 2>&1 || true
    docker volume rm --force "$volume" >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap cleanup EXIT

[ -x "$cli" ] || fail "no client at $cli; set OPENSEAT_IMAGE_TEST_CLI"
docker image inspect "$image" >/dev/null 2>&1 || fail "no image $image"

# How the verification plan runs it: read-only root, no capability, no new
# privileges, a memory-backed /tmp, the volume. No --user: the image's own.
hardened=(--read-only --cap-drop ALL --security-opt no-new-privileges --tmpfs /tmp
    --volume "$volume:/var/lib/openseat" "${extra[@]}")

# ---------------------------------------------------------------------------
step "the labels say testing only"
label=$(docker image inspect --format '{{index .Config.Labels "io.openseat.testing-only"}}' "$image")
[ "$label" = "$TESTING_LINE" ] || fail "the label io.openseat.testing-only is '$label'"
description=$(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.description"}}' "$image")
case "$description" in
"$TESTING_LINE"*) ;;
*) fail "the label org.opencontainers.image.description does not begin with the testing line: '$description'" ;;
esac

step "the user is 10001, not root"
user=$(docker image inspect --format '{{.Config.User}}' "$image")
[ "$user" = "10001:10001" ] || fail "the image's user is '$user', not 10001:10001"
uid=$(docker run --rm --entrypoint /usr/bin/id "${extra[@]}" "$image" -u)
[ "$uid" = 10001 ] || fail "a container of the image runs as user id $uid"

step "the first process is tini"
entrypoint=$(docker image inspect --format '{{json .Config.Entrypoint}}' "$image")
[ "$entrypoint" = '["/usr/bin/tini","-g","--","/usr/bin/openseat-hub"]' ] ||
    fail "the entry point is $entrypoint"

step "no file has a set-user-id or set-group-id bit"
docker create --name "$container-files" "$image" >/dev/null
docker export "$container-files" | tar -tvf - >"$work/files"
docker rm --volumes "$container-files" >/dev/null
[ "$(wc -l <"$work/files")" -gt 1000 ] || fail "the image's file list is short: $(wc -l <"$work/files") entries"
awk 'substr($1, 4, 1) ~ /[sS]/ || substr($1, 7, 1) ~ /[sS]/' "$work/files" >"$work/setid"
[ ! -s "$work/setid" ] || fail "files with a set-id bit: $(cat "$work/setid")"

step "the configuration is root's and read-only to the Hub's user"
grep -E ' etc/openseat/hub\.toml$' "$work/files" | grep -qE '^-rw-r--r-- 0/0 ' ||
    fail "etc/openseat/hub.toml is not root's with mode 0644: $(grep -E ' etc/openseat/' "$work/files")"
grep -E ' etc/openseat/$' "$work/files" | grep -qE '^drwxr-xr-x 0/0 ' ||
    fail "etc/openseat is not root's with mode 0755: $(grep -E ' etc/openseat/' "$work/files")"

# What a `process` Hub is to refuse beside: the sockets of the root helper
# and of openseat-pam, and credentials without [safeguards].
step "no socket of the helper or of openseat-pam, no credential"
if grep -E ' run/openseat-(helper|pam)' "$work/files"; then
    fail "the image has a path of the helper or of openseat-pam"
fi
docker run --rm --entrypoint /bin/cat "${extra[@]}" "$image" /etc/openseat/hub.toml >"$work/hub.toml"
grep -qE '^kind = "process"$' "$work/hub.toml" || fail "the configuration has no process backend"
[ "$(grep -cE '^\[\[backends\]\]' "$work/hub.toml")" = 1 ] || fail "the configuration has more than one backend"
if grep -nE '^[[:space:]]*(\[\[auth\.providers\]\]|\[email\]|\[safeguards\]|[a-z_]*(secret|password|token)[a-z_]*[[:space:]]*=|allow_unprotected)' "$work/hub.toml"; then
    fail "the configuration holds a credential or a safeguard"
fi

# ---------------------------------------------------------------------------
step "check begins with the testing line"
docker volume create "$volume" >/dev/null
docker run --rm "${hardened[@]}" "$image" check >"$work/check" 2>&1 ||
    fail "check failed: $(cat "$work/check")"
cat "$work/check"
head -n 1 "$work/check" | grep -qF "$TESTING_LINE" || fail "the first line of check does not say '$TESTING_LINE'"
grep -E 'survives_hub_restart' "$work/check" | grep -q 'MISSING' ||
    fail "check does not report survives_hub_restart missing"

step "create the administrator"
docker run --rm "${hardened[@]}" "$image" init-admin >"$work/otp" 2>"$work/init-admin.log" ||
    fail "init-admin failed: $(cat "$work/init-admin.log")"
otp=$(tail -n 1 "$work/otp" | tr -d '[:space:]')
[ -n "$otp" ] || fail "init-admin printed no password"

step "start the Hub"
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])' 2>/dev/null) ||
    port=18080
docker run --detach --name "$container" "${hardened[@]}" --publish "127.0.0.1:$port:8080" "$image" >/dev/null
hub=http://localhost:$port
for _ in $(seq 120); do
    if curl -fsS --noproxy '*' "$hub/api/v1/meta" >/dev/null 2>&1; then
        break
    fi
    [ "$(docker container inspect --format '{{.State.Running}}' "$container")" = true ] ||
        fail "the Hub ended at start"
    sleep 0.5
done
curl -fsS --noproxy '*' "$hub/api/v1/meta" >/dev/null || fail "the Hub does not answer at $hub"

step "the start log begins with the testing line"
docker logs "$container" >"$work/start.log" 2>&1
head -n 1 "$work/start.log" | grep -qF "$TESTING_LINE" ||
    fail "the first line of the start log does not say '$TESTING_LINE': $(head -n 1 "$work/start.log")"

step "the first process is tini, the Hub its child, as user 10001"
comm1=$(docker exec "$container" cat /proc/1/comm)
[ "$comm1" = tini ] || fail "process 1 is '$comm1'"
docker exec "$container" sh -c 'cat /proc/[0-9]*/status' >"$work/status"
if awk '$1 == "Uid:" && ($2 == 0 || $3 == 0)' "$work/status" | grep -q .; then
    fail "a process of the container runs as root"
fi

# ---------------------------------------------------------------------------
# The client, with a configuration of its own and no proxy.
client() {
    env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy \
        -u OPENSEAT_SERVER -u OPENSEAT_TOKEN -u OPENSEAT_PROFILE \
        OPENSEAT_CONFIG_DIR="$work/cli" "$cli" "$@"
}

step "sign in"
printf '%s\n%s\n' "$otp" "$admin_password" |
    client login --admin --server "$hub" --username admin --password-stdin ||
    fail "the client cannot sign in"

step "deploy the FastAPI fixture"
project=$work/project
mkdir -p "$project"
cp "$fixture"/* "$project"/
(cd "$project" && client init --name "$space") || fail "init"
grep -q 'type = "fastapi"' "$project/openseat.toml" || fail "init did not detect fastapi"
(cd "$project" && client deploy) || fail "deploy"

step "the space serves"
token=$(sed -n 's/^token = "\(.*\)"$/\1/p' "$work/cli/config.toml" | head -n 1)
[ -n "$token" ] || fail "the client stored no token"
answer=$(curl -fsS --noproxy '*' "$hub/s/$space/" -H "Authorization: Bearer $token") ||
    fail "the space does not answer"
echo "$answer"
echo "$answer" | grep -q '"fixture":"fastapi"' || fail "the space did not answer as the fixture does"

step "survives_hub_restart is reported missing"
client admin status >"$work/admin-status" || fail "admin status"
cat "$work/admin-status"
grep -E 'survives_hub_restart' "$work/admin-status" | grep -qi 'missing' ||
    fail "admin status does not report survives_hub_restart missing"

# ---------------------------------------------------------------------------
# The processes of the container: pid, name, state and parent, from /proc.
processes() {
    docker exec "$container" sh -c 'cat /proc/[0-9]*/stat 2>/dev/null' |
        sed -E 's/^([0-9]+) \((.*)\) ([A-Za-z]) ([0-9]+) .*/\1 \2 \3 \4/'
}

step "stop the fixture's instances"
processes >"$work/before"
cat "$work/before"
grep -qE '^[0-9]+ (python|python3|uvicorn)' "$work/before" ||
    fail "no process of the fixture was seen while it served"
client delete --space "$space" --yes || fail "delete"

step "no process of the fixture remains, zombie or not"
left=""
for _ in $(seq 60); do
    processes >"$work/after"
    # The shell and cat of the reading itself are left out.
    left=$(awk '$2 != "sh" && $2 != "cat" && ($2 != "tini" && $2 != "openseat-hub" || $3 == "Z")' "$work/after")
    [ -z "$left" ] && break
    sleep 0.5
done
cat "$work/after"
[ -z "$left" ] || fail "processes left after the instances were stopped: $left"

step "the Hub stops on docker stop"
docker stop --time 30 "$container" >/dev/null
code=$(docker container inspect --format '{{.State.ExitCode}}' "$container")
[ "$code" = 0 ] || fail "the container ended with status $code"

say "the image works, and says it is for testing only"
