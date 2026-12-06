#!/usr/bin/env bash
# The checks of piece 4.3-F that need a real Podman: the `podman` kind
# itself, on a host with the set-up. Each check prints one line
#
#   F43|<arch>|<check>|<verdict>|<what was observed>
#
# with verdict PASS or FAIL, or INFO for a measurement. A failed check
# never stops the others; the script's status is 1 when one failed. A
# check passes only on what it observed: a command that failed for
# another reason (it did not run, the configuration was refused, a file
# it needs is not there) is a FAIL that says so.
#
# Run as root on a disposable, normally booted host (a CI runner):
#
#   sudo tests/research/podman-43f.sh [SECTION...]
#
# Sections (default: all, in order; BUILD and SETUP are needed by the
# others and run first whatever is asked):
#   BUILD    the Hub, the conformance test and the static shim, built from
#            this checkout with the cargo of the user that ran sudo
#            (OPENSEAT_HUB and OPENSEAT_SHIM name prebuilt ones); the shim
#            installed where the kind's containers find it
#            (/usr/lib/openseat/shim, as the package installs it)
#   SETUP    the host set-up as the Hub prints it (podman-step0b.sh V U Z,
#            kept in place), then the runtime user's manager and socket
#   IMAGE    the test image (tests/images/podman-test.Containerfile), as the
#            runtime user
#   SUITE    the exec crate's `podman_conformance` test as the Hub's user:
#            the lifecycle, adoption, every protection Tested
#   RECORD   a start with nothing changed takes the record and starts no
#            probe container (the suite's own test of it, which takes the
#            record in one process as a serving Hub does); `check --again`
#            says that it stores nothing
#   RESTART  `systemctl restart user@<uid>.service`: `check --again` passes
#            or names `containers recover --print`
#   NET      the address rules removed and the manager reloaded:
#            establishment finds the reach and `allow` is refused
#   DELEGATE the `Delegate=` drop-in removed and the manager restarted:
#            `resource_limits` is not Tested
#   READ     as the runtime user, outside a container: the Hub's data
#            directory and configuration cannot be read (each first shown
#            readable to the Hub's user)

# The sections are called by name ("s_$s").
# shellcheck disable=SC2317
set -u
export LC_ALL=C

if [ "$(id -u)" != 0 ]; then
  echo "run as root" >&2
  exit 2
fi

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
ARCH=$(uname -m)
HUB=openseat
RT=openseat-runtime
SOCKDIR=/run/openseat-podman
SHIM_PATH=/usr/lib/openseat/shim
CLEAN_PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
WORK=$(mktemp -d /tmp/os-43f.XXXXXX)
chmod 755 "$WORK"
DATA=$WORK/hub-data
KEYS=$WORK/hub-keys
CONFIG=$WORK/hub.toml
IMAGE=localhost/openseat-test:1
# What BUILD leaves, where the Hub's user can run it.
HUBBIN=$WORK/openseat-hub
SUITEBIN=$WORK/podman_conformance
FAILED=0

res() {
  echo "F43|$ARCH|$1|$2|$3"
  if [ "$2" = FAIL ]; then FAILED=1; fi
}
sec() { echo; echo "================ $* ================"; }
ruid() { id -u "$RT"; }
asrt() {
  local u
  u=$(ruid)
  (cd / && sudo -u "$RT" env -i PATH="$CLEAN_PATH" HOME="/var/lib/$RT" USER="$RT" LOGNAME="$RT" \
    XDG_RUNTIME_DIR="/run/user/$u" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$u/bus" "$@")
}
pm() { asrt podman "$@"; }
ashub() { (cd / && sudo -u "$HUB" env -i PATH="$CLEAN_PATH" HOME=/ "$@"); }

# The cargo of the user that ran sudo, run as that user with its own
# directory first in PATH: sudo's secure_path does not hold it.
CARGO_USER=${SUDO_USER:-root}
cargo_bin() {
  local home cargo
  home=$(getent passwd "$CARGO_USER" | cut -d: -f6)
  cargo=$home/.cargo/bin/cargo
  [ -x "$cargo" ] || cargo=$(command -v cargo || true)
  echo "$cargo"
}
as_builder() {
  local cargo
  cargo=$(cargo_bin)
  if [ -z "$cargo" ] || [ ! -x "$cargo" ]; then
    echo "no cargo for $CARGO_USER" >&2
    return 1
  fi
  sudo -u "$CARGO_USER" -H env PATH="$(dirname "$cargo"):/usr/bin:/bin" CARGO_INCREMENTAL=0 \
    CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 "$@"
}

# The runtime user's manager, its bus and the API's socket, waited for.
runtime_up() {
  local u
  u=$(ruid) || return 1
  systemctl start "user-runtime-dir@$u.service" "user@$u.service" >/dev/null 2>&1
  for _ in $(seq 1 60); do [ -S "/run/user/$u/bus" ] && break; sleep 1; done
  env -i PATH="$CLEAN_PATH" systemctl --user -M "$RT@" start podman.socket >/dev/null 2>&1
  for _ in $(seq 1 60); do [ -S "$SOCKDIR/podman.sock" ] && break; sleep 1; done
  [ -S "/run/user/$u/bus" ] && [ -S "$SOCKDIR/podman.sock" ]
}

# A configuration the Hub's parser takes: the required [server] and
# [content] keys, the data and keys directories under the work directory,
# the `podman` entry and the test image. Readable by the Hub's group
# only, as the package installs /etc/openseat/hub.toml.
write_config() {
  install -d -m 0700 -o "$HUB" -g "$HUB" "$DATA" "$KEYS"
  cat > "$CONFIG" <<EOF
[server]
hub_host = "localhost"
listen = "127.0.0.1:8080"
data_dir = "$DATA"
keys_dir = "$KEYS"
allow_insecure_cookies = true

[content]
mode = "subdomain"
domain = "apps.test"

[[backends]]
name = "pod"
kind = "podman"
default = true

[[images]]
name = "default"
reference = "$IMAGE"
EOF
  chown "root:$HUB" "$CONFIG"
  chmod 0640 "$CONFIG"
}

# `check` as the Hub's user, its output in $WORK/$1.log; fails unless the
# configuration was taken. Further arguments go to `check`.
hub_check() {
  local name=$1
  shift
  [ -x "$HUBBIN" ] || { echo "no Hub was built" > "$WORK/$name.log"; return 2; }
  ashub "$HUBBIN" check --config "$CONFIG" "$@" > "$WORK/$name.log" 2>&1
  local rc=$?
  grep -q '^configuration: valid' "$WORK/$name.log" || return 2
  return "$rc"
}
# The line of `check` for one protection.
protection_line() { grep -E "^ *$2:" "$WORK/$1.log" | head -n 1; }

s_BUILD() {
  sec "BUILD: the Hub, the conformance test and the shim from this checkout"
  if [ -n "${OPENSEAT_HUB:-}" ]; then
    install -m 0755 "$OPENSEAT_HUB" "$HUBBIN"
  elif as_builder cargo build -q --locked -p openseat-hub --bin openseat-hub \
    --manifest-path "$ROOT/Cargo.toml" > "$WORK/build-hub.log" 2>&1; then
    install -m 0755 "$ROOT/target/debug/openseat-hub" "$HUBBIN"
  fi
  if [ -x "$HUBBIN" ]; then
    res BUILD-HUB PASS "$("$HUBBIN" --version 2>&1)"
  else
    res BUILD-HUB FAIL "$(tail -n 3 "$WORK/build-hub.log" 2>/dev/null | tr '\n' ' ')"
  fi
  local bin
  if as_builder cargo test -q --locked -p openseat-exec --test podman_conformance --no-run \
    --message-format=json --manifest-path "$ROOT/Cargo.toml" > "$WORK/build.json" 2> "$WORK/build-suite.log"; then
    bin=$(grep -o '"executable":"[^"]*podman_conformance[^"]*"' "$WORK/build.json" | tail -n 1 | cut -d'"' -f4)
    [ -n "$bin" ] && install -m 0755 "$bin" "$SUITEBIN"
  fi
  if [ -x "$SUITEBIN" ]; then
    res BUILD-SUITE PASS "the conformance test is built"
  else
    res BUILD-SUITE FAIL "$(tail -n 3 "$WORK/build-suite.log" 2>/dev/null | tr '\n' ' ')"
  fi
  # The shim, static for musl as the release builds it: every container of
  # the kind binds it as its entrypoint.
  local src=${OPENSEAT_SHIM:-} target=$ARCH-unknown-linux-musl
  if [ -z "$src" ]; then
    local rustup
    rustup=$(dirname "$(cargo_bin)")/rustup
    [ -x "$rustup" ] && as_builder "$rustup" target add "$target" > /dev/null 2>&1
    as_builder cargo build -q --locked --profile shim --target "$target" -p openseat-shim --bin shim \
      --manifest-path "$ROOT/Cargo.toml" > "$WORK/build-shim.log" 2>&1 \
      && src=$ROOT/target/$target/shim/shim
  fi
  # A dynamic shim fails in images without its C library: refused here.
  if [ -n "$src" ] && [ -x "$src" ] && ! ldd "$src" > /dev/null 2>&1; then
    install -d -m 0755 "$(dirname "$SHIM_PATH")"
    install -m 0755 -o root -g root "$src" "$SHIM_PATH"
    res BUILD-SHIM PASS "the static shim at $SHIM_PATH"
  else
    res BUILD-SHIM FAIL "no static shim: $(tail -n 3 "$WORK/build-shim.log" 2>/dev/null | tr '\n' ' ')"
  fi
}

s_SETUP() {
  sec "SETUP: the host set-up as the Hub prints it"
  if [ ! -x "$HUBBIN" ]; then
    res SETUP FAIL "no Hub was built to print the set-up"
    return
  fi
  # Packages, users and the printed set-up, run twice; kept in place.
  OS_S0B_KEEP=1 OPENSEAT_HUB="$HUBBIN" "$ROOT/tests/research/podman-step0b.sh" V U Z
  if ! getent passwd "$RT" > /dev/null; then
    res SETUP FAIL "the set-up made no runtime user"
  elif ! [ -s /etc/openseat/podman-setup ]; then
    res SETUP FAIL "the set-up's record /etc/openseat/podman-setup is not there"
  elif ! runtime_up; then
    res SETUP FAIL "the runtime user's manager or the runtime's socket did not come up ($(systemctl is-active "user@$(ruid).service"); linger $(loginctl show-user "$RT" -p Linger --value 2>&1))"
  else
    res SETUP PASS "the runtime's socket is there; the runtime user's manager is active"
  fi
}

s_IMAGE() {
  sec "IMAGE: the test image as the runtime user"
  install -d -m 0755 "$WORK/image"
  install -m 0644 "$ROOT/tests/images/podman-test.Containerfile" "$WORK/image/Containerfile"
  install -m 0644 "$ROOT/tests/images/setuid-id.c" "$WORK/image/setuid-id.c"
  if ! runtime_up; then
    res IMAGE FAIL "the runtime user's manager is not up"
  elif pm build -q -t "$IMAGE" -f "$WORK/image/Containerfile" "$WORK/image" > "$WORK/image.log" 2>&1; then
    res IMAGE PASS "$(pm image inspect -f '{{.Id}}' "$IMAGE" | cut -c1-12)"
  else
    res IMAGE FAIL "$(tail -n 3 "$WORK/image.log" | tr '\n' ' ')"
  fi
}

# The conformance test as the Hub's user; its output in $WORK/$1.log.
suite() {
  local name=$1
  shift
  ashub env OPENSEAT_PODMAN_CONFIG="$CONFIG" "$SUITEBIN" --test-threads=1 "$@" > "$WORK/$name.log" 2>&1
}

s_SUITE() {
  sec "SUITE: the conformance suite on the podman kind"
  write_config
  if [ ! -x "$SUITEBIN" ]; then
    res SUITE FAIL "the test was not built"
    return
  fi
  if suite suite && ! grep -q '^skipped' "$WORK/suite.log"; then
    res SUITE PASS "$(grep 'test result' "$WORK/suite.log" | tail -n 1)"
  else
    res SUITE FAIL "$(grep -E '^skipped|panicked|test result' "$WORK/suite.log" | head -n 3 | tr '\n' ' ')"
  fi
}

# Probe containers started since $1 (a time Podman's events read).
probes_started() {
  pm events --since "$1" --until "$(date +%s)" --filter event=start --format '{{.Name}}' 2>/dev/null \
    | grep -c '^openseat-probe-'
}

s_RECORD() {
  sec "RECORD: a start with nothing changed takes the record"
  write_config
  if [ ! -x "$SUITEBIN" ]; then
    res RECORD FAIL "the test was not built"
  elif suite record a_start_with_nothing_changed_takes_the_record --exact \
    && grep -q '1 passed' "$WORK/record.log"; then
    res RECORD PASS "the second establishment took the record and ran no probe"
  else
    res RECORD FAIL "$(grep -E '^skipped|panicked|test result' "$WORK/record.log" | head -n 3 | tr '\n' ' ')"
  fi
  local since n
  since=$(date +%s)
  hub_check again --again
  local rc=$?
  n=$(probes_started "$since")
  if [ "$rc" = 2 ]; then
    res RECORD-AGAIN FAIL "check did not run: $(tail -n 2 "$WORK/again.log" | tr '\n' ' ')"
  elif grep -q 'stores nothing' "$WORK/again.log" && [ "$n" -gt 0 ]; then
    res RECORD-AGAIN PASS "check --again probed ($n probe containers) and says it stores nothing"
  else
    res RECORD-AGAIN FAIL "check --again: $n probe containers; $(grep -m1 'probed again' "$WORK/again.log")"
  fi
}

s_RESTART() {
  sec "RESTART: the runtime user's manager restarted"
  write_config
  local u
  u=$(ruid)
  systemctl restart "user@$u.service"
  runtime_up
  hub_check restart --again
  case $? in
    0) res RESTART PASS "check passes after the restart" ;;
    2) res RESTART FAIL "check did not run: $(tail -n 2 "$WORK/restart.log" | tr '\n' ' ')" ;;
    *)
      if grep -q 'containers recover --print' "$WORK/restart.log"; then
        res RESTART PASS "check names containers recover --print"
      else
        res RESTART FAIL "$(tail -n 3 "$WORK/restart.log" | tr '\n' ' ')"
      fi
      ;;
  esac
}

s_NET() {
  sec "NET: the address rules removed"
  write_config
  local u dropin
  u=$(ruid)
  dropin=$(grep -l 'IPAddressDeny' /etc/systemd/system/user@"$u".service.d/*.conf 2>/dev/null | head -n 1)
  if [ -z "$dropin" ]; then
    res NET FAIL "no drop-in with the address rules"
    return
  fi
  mv "$dropin" "$WORK/rules-saved"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
  runtime_up
  hub_check net --again
  local rc=$?
  if [ "$rc" = 2 ]; then
    res NET FAIL "check did not run: $(tail -n 2 "$WORK/net.log" | tr '\n' ' ')"
  elif grep -qF "\`allow\` is refused" "$WORK/net.log"; then
    res NET PASS "establishment found the reach and refuses allow"
  else
    res NET FAIL "$(protection_line net network_policy)"
  fi
  mv "$WORK/rules-saved" "$dropin"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
  runtime_up
}

s_DELEGATE() {
  sec "DELEGATE: the controllers not delegated"
  write_config
  local u dropin line
  u=$(ruid)
  dropin=$(grep -l '^Delegate=' /etc/systemd/system/user@"$u".service.d/*.conf 2>/dev/null | head -n 1)
  if [ -z "$dropin" ]; then
    res DELEGATE FAIL "no drop-in with Delegate="
    return
  fi
  mv "$dropin" "$WORK/delegate-saved"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
  runtime_up
  hub_check delegate --again
  local rc=$?
  line=$(protection_line delegate resource_limits)
  if [ "$rc" = 2 ]; then
    res DELEGATE FAIL "check did not run: $(tail -n 2 "$WORK/delegate.log" | tr '\n' ' ')"
  elif [ -z "$line" ]; then
    res DELEGATE FAIL "check names no resource_limits"
  elif echo "$line" | grep -q 'present (tested)'; then
    res DELEGATE FAIL "resource_limits still tested: $line"
  elif ! grep -qiE 'controller|delegat|cpu\.max' "$WORK/delegate.log"; then
    # Not tested for another reason than the controllers: not this check.
    res DELEGATE FAIL "resource_limits not tested, and the controllers are not named: $line"
  else
    res DELEGATE PASS "$line"
  fi
  mv "$WORK/delegate-saved" "$dropin"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
  runtime_up
}

s_READ() {
  sec "READ: the runtime user outside a container"
  write_config
  # Each first shown readable to the Hub's user: a refusal for the
  # runtime user then says something.
  if ! ashub ls "$DATA" > /dev/null 2>&1; then
    res READ FAIL "the Hub's user cannot list its own data directory either"
  elif asrt ls "$DATA" > /dev/null 2>&1; then
    res READ FAIL "the runtime user lists the Hub's data directory"
  else
    res READ PASS "the Hub's data directory is closed to the runtime user"
  fi
  if ! ashub cat "$CONFIG" > /dev/null 2>&1; then
    res READ-CONFIG FAIL "the Hub's user cannot read its configuration either"
  elif asrt cat "$CONFIG" > /dev/null 2>&1; then
    res READ-CONFIG FAIL "the runtime user reads the Hub's configuration"
  else
    res READ-CONFIG PASS "the Hub's configuration is closed to the runtime user"
  fi
}

sections=("$@")
if [ ${#sections[@]} = 0 ]; then
  sections=(IMAGE SUITE RECORD RESTART NET DELEGATE READ)
fi
s_BUILD
s_SETUP
for s in "${sections[@]}"; do
  case $s in BUILD | SETUP) continue ;; esac
  "s_$s"
done
rm -rf "$WORK"
exit "$FAILED"
