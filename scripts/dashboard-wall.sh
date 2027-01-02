#!/usr/bin/env bash
# The wall around the steps of `dashboard.yml` that run code of the dashboard's
# crates: build scripts, procedural macros and tests.
#
#   scripts/dashboard-wall.sh run [--write DIR]... -- PROGRAM [ARGUMENT]...
#   scripts/dashboard-wall.sh probe
#
# `run` starts a program as the same user, but
# - in an empty network namespace, so there is no address to connect to;
# - with no extra groups, no capabilities and no way to get more rights, so
#   neither `sudo` nor the socket of a container engine gives the network back;
# - with a new /run and /tmp, and no sight of the processes outside, which
#   could do it in its place;
# - with everything read-only but /tmp and each DIR, so that no later step runs
#   a file that it changed;
# - with the variables HOME, PATH and LANG alone.
#
# It does not make the result true: a hostile crate runs as the same user, and can
# overwrite what the build writes, or the comparison's own result, in the DIRs.
#
# `probe` tries each of these doors, first outside, where it has to be open (else
# the trial would prove nothing), then behind the wall, where it has to be shut.
# It tries the addresses WALL_ADDRESS and WALL_NAME (host:port). On a machine
# without a container engine, set WALL_NO_ENGINE=1.
#
# It needs Linux, util-linux 2.37, and root or `sudo` without a password.
set -euo pipefail

self="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"

fail() {
  echo "dashboard-wall: $*" >&2
  exit 1
}

run() {
  local writes=()
  while [ "${1:-}" = --write ]; do
    [ -d "${2:-}" ] || fail "--write: ${2:-} is not a directory"
    writes+=("$(realpath "$2")")
    shift 2
  done
  if [ "${1:-}" != -- ] || [ $# -lt 2 ]; then
    fail "usage: run [--write DIR]... -- PROGRAM [ARGUMENT]..."
  fi
  shift
  local root=()
  [ "$(id -u)" = 0 ] || root=(sudo -n)
  exec "${root[@]}" unshare --net --mount --pid --fork --kill-child --mount-proc -- \
    "$self" inside "$(id -u)" "$(id -g)" "$PWD" "$HOME" "$PATH" "${#writes[@]}" "${writes[@]}" "$@"
}

# As root, in the new namespaces: makes the mounts, then gives the rights away.
inside() {
  local uid="$1" gid="$2" dir="$3" home="$4" path="$5" count="$6"
  shift 6
  local writes=("${@:1:count}")
  shift "$count"
  mount -t tmpfs -o mode=0755,nosuid,nodev tmpfs /run
  mount -t tmpfs -o mode=1777,nosuid,nodev tmpfs /tmp
  local write
  for write in "${writes[@]}"; do
    mount --bind "$write" "$write"
  done
  local target keep
  while IFS= read -r target; do
    target="$(printf '%b' "$target")"
    # /proc, /sys and /dev take no files; what is below /run and /tmp is hidden.
    case "$target" in
      /proc | /proc/* | /sys | /sys/* | /dev | /dev/* | /run | /run/* | /tmp | /tmp/*) continue ;;
    esac
    keep=no
    for write in "${writes[@]}"; do
      [ "$target" != "$write" ] || keep=yes
    done
    [ "$keep" = yes ] || mount -o remount,bind,ro "$target"
  done < <(findmnt --raw --noheadings --output TARGET)
  # Again, through the mounts that were just made.
  cd "$dir"
  exec setpriv --reuid="$uid" --regid="$gid" --clear-groups --no-new-privs \
    --inh-caps=-all --ambient-caps=-all --bounding-set=-all -- \
    env -i HOME="$home" PATH="$path" LANG=C.UTF-8 "$@"
}

# The doors. Each succeeds when it is open.
MARK=86397
connects() {
  # shellcheck disable=SC2016 # the inner shell reads its own arguments
  timeout 10 bash -c 'exec 3<>"/dev/tcp/${1%:*}/${1##*:}"' _ "$1"
}
door_address() { connects "$WALL_ADDRESS"; }
door_name() { connects "$WALL_NAME"; }
door_root() { [ "$(sudo -n id -u)" = 0 ] && sudo -n unshare --net true; }
door_engine() {
  local socket
  for socket in /var/run/docker.sock /run/docker.sock /run/podman/podman.sock; do
    if curl -q --silent --max-time 5 --output /dev/null --unix-socket "$socket" http://engine/_ping; then
      return 0
    fi
  done
  return 1
}
door_home() {
  local file
  file="$(mktemp "$HOME/.wall-XXXXXX")" && rm "$file"
}
door_checkout() {
  local file
  file="$(mktemp "$(dirname "$self")/.wall-XXXXXX")" && rm "$file"
}
# The pattern does not find itself.
door_processes() { grep -qs "[${MARK:0:1}]${MARK:1}" /proc/[0-9]*/cmdline; }
door_variables() { [ -n "${WALL_SECRET:-}" ]; }

DOORS=(address name root engine home checkout processes variables)

probe() {
  export WALL_ADDRESS="${WALL_ADDRESS:-1.1.1.1:443}" WALL_NAME="${WALL_NAME:-github.com:443}"
  export WALL_SECRET=outside
  sleep "$MARK" &
  local sleeper=$! door bad=0
  # shellcheck disable=SC2064 # the number is known now
  trap "kill $sleeper" EXIT
  for door in "${DOORS[@]}"; do
    if [ "$door" = engine ] && [ "${WALL_NO_ENGINE:-}" = 1 ]; then
      echo "outside: engine is left out"
    elif "door_$door" 2>/dev/null; then
      echo "outside: $door is open"
    else
      echo "outside: $door is shut, so the trial would prove nothing" >&2
      bad=1
    fi
  done
  "$self" run -- "$self" doors "$WALL_ADDRESS" "$WALL_NAME" || bad=1
  [ "$bad" = 0 ] || fail "the wall is not proved"
  echo "every door that is open outside is shut behind the wall"
}

# Behind the wall. The one thing that has to work there is a file in /tmp.
doors() {
  WALL_ADDRESS="$1" WALL_NAME="$2"
  local door bad=0
  for door in "${DOORS[@]}"; do
    if "door_$door" 2>/dev/null; then
      echo "behind the wall: $door is OPEN" >&2
      bad=1
    else
      echo "behind the wall: $door is shut"
    fi
  done
  local file
  file="$(mktemp /tmp/wall-XXXXXX)"
  rm "$file"
  [ "$(awk '$1 == "NoNewPrivs:" { print $2 }' /proc/self/status)" = 1 ] || {
    echo "behind the wall: a program can get more rights" >&2
    bad=1
  }
  [ "$(awk '$1 ~ /^Cap/ && $2 !~ /^0+$/' /proc/self/status)" = "" ] || {
    echo "behind the wall: there are capabilities" >&2
    bad=1
  }
  [ "$(awk '$1 == "Groups:" { print NF }' /proc/self/status)" = 1 ] || {
    echo "behind the wall: there are extra groups" >&2
    bad=1
  }
  # There are more sockets than the engine's: of the system's and of the
  # user's services.
  [ -z "$(find /run ! -type d 2>&1)" ] || {
    echo "behind the wall: there is something in /run" >&2
    bad=1
  }
  return "$bad"
}

[ $# -gt 0 ] || fail "usage: dashboard-wall.sh run [--write DIR]... -- PROGRAM... | probe"
what="$1"
shift
case "$what" in
  run | probe | inside | doors) "$what" "$@" ;;
  *) fail "no such command: $what" ;;
esac
