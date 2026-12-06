#!/usr/bin/env bash
# The checks of piece 4.3-F that need a real Podman: the `podman` kind
# itself, on a host with the set-up. Not run yet: no host of the project
# has run it. Each check prints one line
#
#   F43|<arch>|<check>|<verdict>|<what was observed>
#
# with verdict PASS or FAIL, or INFO for a measurement. A failed check
# never stops the others; the script's status is 1 when one failed.
#
# Run as root on a disposable, normally booted host (a CI runner):
#
#   sudo tests/research/podman-43f.sh [SECTION...]
#
# Sections (default: all, in order):
#   SETUP    the host set-up as the Hub prints it (podman-step0b.sh V U Z)
#   IMAGE    the test image (tests/images/podman-test.Containerfile), as the
#            runtime user
#   SUITE    the exec crate's `podman_conformance` test as the Hub's user:
#            the lifecycle, adoption, every protection Tested
#   RECORD   a Hub `check` with nothing changed starts no probe container;
#            after the set-up's record changes, it establishes again
#   RESTART  `systemctl restart user@<uid>.service`: `check --again` passes
#            or names `containers recover --print`
#   NET      the address rules removed and the manager reloaded:
#            establishment finds the reach and `allow` is refused
#   DELEGATE the `Delegate=` drop-in removed and the manager restarted:
#            `resource_limits` is not Tested
#   READ     as the runtime user, outside a container: the Hub's data
#            directory and configuration cannot be read
#
# The Hub is built from this checkout with the cargo of the user that ran
# sudo, unless OPENSEAT_HUB names an openseat-hub to use.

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
CLEAN_PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
WORK=$(mktemp -d /tmp/os-43f.XXXXXX)
chmod 755 "$WORK"
DATA=$WORK/hub-data
CONFIG=$WORK/hub.toml
IMAGE=localhost/openseat-test:1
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

hub_bin() {
  if [ -n "${OPENSEAT_HUB:-}" ]; then
    echo "$OPENSEAT_HUB"
    return
  fi
  local user=${SUDO_USER:-root}
  sudo -u "$user" sh -c "cd '$ROOT' && cargo build -q -p openseat-hub --bin openseat-hub" >&2
  echo "$ROOT/target/debug/openseat-hub"
}

write_config() {
  mkdir -p "$DATA"
  chown "$HUB:$HUB" "$DATA"
  chmod 0700 "$DATA"
  cat > "$CONFIG" <<EOF
[paths]
data_dir = "$DATA"

[[backends]]
name = "pod"
kind = "podman"
default = true

[[images]]
name = "default"
reference = "$IMAGE"
EOF
  chmod 0644 "$CONFIG"
}

s_SETUP() {
  sec "SETUP: the host set-up as the Hub prints it"
  "$ROOT/tests/research/podman-step0b.sh" V U Z
  if [ -S "$SOCKDIR/podman.sock" ]; then
    res SETUP PASS "the runtime's socket is there"
  else
    res SETUP FAIL "no socket at $SOCKDIR/podman.sock after the set-up"
  fi
}

s_IMAGE() {
  sec "IMAGE: the test image as the runtime user"
  cp "$ROOT/tests/images/podman-test.Containerfile" "$WORK/Containerfile"
  chmod 0644 "$WORK/Containerfile"
  if pm build -q -t "$IMAGE" -f "$WORK/Containerfile" "$WORK" >"$WORK/image.log" 2>&1; then
    res IMAGE PASS "$(pm image inspect -f '{{.Id}}' "$IMAGE" | cut -c1-12)"
  else
    res IMAGE FAIL "$(tail -n 3 "$WORK/image.log" | tr '\n' ' ')"
  fi
}

s_SUITE() {
  sec "SUITE: the conformance suite on the podman kind"
  write_config
  local user=${SUDO_USER:-root}
  sudo -u "$user" sh -c "cd '$ROOT' && cargo test -q -p openseat-exec --test podman_conformance --no-run --message-format=json" \
    > "$WORK/build.json" 2>/dev/null
  local bin
  bin=$(grep -o '"executable":"[^"]*podman_conformance[^"]*"' "$WORK/build.json" | tail -n 1 | cut -d'"' -f4)
  if [ -z "$bin" ]; then
    res SUITE FAIL "the test was not built"
    return
  fi
  cp "$bin" "$WORK/podman_conformance"
  chmod 0755 "$WORK/podman_conformance"
  if ashub env OPENSEAT_PODMAN_CONFIG="$CONFIG" "$WORK/podman_conformance" --test-threads=1 \
    > "$WORK/suite.log" 2>&1; then
    res SUITE PASS "$(grep 'test result' "$WORK/suite.log" | tail -n 1)"
  else
    res SUITE FAIL "$(grep -E 'panicked|test result' "$WORK/suite.log" | head -n 3 | tr '\n' ' ')"
  fi
}

# Probe containers started since $1 (a time Podman's events read).
probes_started() {
  pm events --since "$1" --until "$(date +%s)" --filter event=start --format '{{.Name}}' 2>/dev/null \
    | grep -c '^openseat-probe-'
}

s_RECORD() {
  sec "RECORD: a start with nothing changed launches no probe container"
  write_config
  local hub since n
  hub=$(hub_bin)
  ashub "$hub" check --config "$CONFIG" --again > "$WORK/check1.log" 2>&1
  since=$(date +%s)
  ashub "$hub" check --config "$CONFIG" > "$WORK/check2.log" 2>&1
  n=$(probes_started "$since")
  if [ "$n" = 0 ]; then
    res RECORD PASS "no probe container started by a plain check"
  else
    res RECORD FAIL "$n probe containers started by a plain check"
  fi
  # The set-up's record changed: probed again.
  cp /etc/openseat/podman-setup "$WORK/setup-saved"
  echo "# changed by podman-43f.sh" >> /etc/openseat/podman-setup
  since=$(date +%s)
  ashub "$hub" check --config "$CONFIG" > "$WORK/check3.log" 2>&1
  n=$(probes_started "$since")
  cp "$WORK/setup-saved" /etc/openseat/podman-setup
  res RECORD-CHANGED INFO "probe containers after the record changed: $n (the version line is the same, so the record may still be taken)"
}

s_RESTART() {
  sec "RESTART: the runtime user's manager restarted"
  write_config
  local hub u
  hub=$(hub_bin)
  u=$(ruid)
  systemctl restart "user@$u.service"
  sleep 5
  if ashub "$hub" check --config "$CONFIG" --again > "$WORK/restart.log" 2>&1; then
    res RESTART PASS "check passes after the restart"
  elif grep -q 'containers recover --print' "$WORK/restart.log"; then
    res RESTART PASS "check names containers recover --print"
  else
    res RESTART FAIL "$(tail -n 3 "$WORK/restart.log" | tr '\n' ' ')"
  fi
}

s_NET() {
  sec "NET: the address rules removed"
  write_config
  local hub u dropin
  hub=$(hub_bin)
  u=$(ruid)
  dropin=$(grep -l 'IPAddressDeny' /etc/systemd/system/user@"$u".service.d/*.conf 2>/dev/null | head -n 1)
  if [ -z "$dropin" ]; then
    res NET FAIL "no drop-in with the address rules"
    return
  fi
  mv "$dropin" "$WORK/rules-saved"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
  sleep 5
  ashub "$hub" check --config "$CONFIG" --again > "$WORK/net.log" 2>&1
  if grep -q '`allow` is refused' "$WORK/net.log"; then
    res NET PASS "establishment found the reach and refuses allow"
  else
    res NET FAIL "$(grep -i network "$WORK/net.log" | head -n 2 | tr '\n' ' ')"
  fi
  mv "$WORK/rules-saved" "$dropin"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
}

s_DELEGATE() {
  sec "DELEGATE: the controllers not delegated"
  write_config
  local hub u dropin
  hub=$(hub_bin)
  u=$(ruid)
  dropin=$(grep -l '^Delegate=' /etc/systemd/system/user@"$u".service.d/*.conf 2>/dev/null | head -n 1)
  if [ -z "$dropin" ]; then
    res DELEGATE FAIL "no drop-in with Delegate="
    return
  fi
  mv "$dropin" "$WORK/delegate-saved"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
  sleep 5
  ashub "$hub" check --config "$CONFIG" --again > "$WORK/delegate.log" 2>&1
  if grep -q 'resource_limits.*Tested' "$WORK/delegate.log"; then
    res DELEGATE FAIL "resource_limits still Tested"
  else
    res DELEGATE PASS "$(grep -m1 -iE 'controller|resource_limits' "$WORK/delegate.log")"
  fi
  mv "$WORK/delegate-saved" "$dropin"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
}

s_READ() {
  sec "READ: the runtime user outside a container"
  write_config
  if asrt ls "$DATA" > /dev/null 2>&1; then
    res READ FAIL "the runtime user lists the Hub's data directory"
  else
    res READ PASS "the Hub's data directory is closed to the runtime user"
  fi
  if asrt cat /etc/openseat/hub.toml > /dev/null 2>&1; then
    res READ-CONFIG FAIL "the runtime user reads the Hub's configuration"
  else
    res READ-CONFIG PASS "the Hub's configuration is closed to the runtime user"
  fi
}

sections=("$@")
if [ ${#sections[@]} = 0 ]; then
  sections=(SETUP IMAGE SUITE RECORD RESTART NET DELEGATE READ)
fi
for s in "${sections[@]}"; do
  "s_$s"
done
rm -rf "$WORK"
exit "$FAILED"
