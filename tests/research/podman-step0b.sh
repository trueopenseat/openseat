#!/usr/bin/env bash
# Research for stage 4, Step 0b: the experiments the second revision of the
# Podman design rests on. Not a test of the Hub: nothing of the Hub is built
# or run. The conventions are those of podman-step0.sh: every experiment
# prints its commands and their output, and one result line
#
#   S0R|<arch>|<experiment>|<verdict>|<what was observed>
#
# with verdict PASS or FAIL against the design's pass condition, or INFO for
# a measurement. A failed experiment never fails the job.
#
# Run as root on a disposable, normally booted host (a CI runner). It
# creates users, changes /etc/subuid, adds a network interface, changes
# the runtime user's manager and may install packages.
#
#   sudo tests/research/podman-step0b.sh [SECTION...]
#
# Sections: V U Z A CF RQ F8 S8 IMG B1 UNS OOM LOG LIV N6 R3 ZU
# (default: all, in order).
#
# Z applies the package's own tmpfiles file, then runs the set-up script
# that `openseat-hub containers setup --print` prints, twice. ZU runs the
# printed undo. Both compare every path of the package with what it was
# (the set-up's three new files in /etc/openseat aside). CF shows that
# Podman's API reads the set-up's containers.conf alone, with no hook,
# mount or proxy of the host (C113, C115(4)), each source checked first
# to take effect for the podman command (CF3, CF3u, CF5); RQ that the
# runtime root is a bounded tmpfs of its own (C115(2)), and what the Hub's
# own check reads of it (RQ5); N6 also that sessions, cron and at of the
# runtime user are covered (C115(5)), with a control for the session, an
# allow list on user.slice refused, and waiting cron and at jobs refused.
# N6 runs the printed `--network-rules`, R3 the printed `recover`. The Hub
# is built from this checkout with the cargo of the user that ran sudo,
# unless OPENSEAT_HUB names an openseat-hub to use. F8 does its file work
# with `shim maint`, as maintenance containers of the kind do (piece
# 4.3-M): the package's /usr/lib/openseat/shim, the shim OPENSEAT_SHIM
# names, or one built from this checkout for musl. OS_S0B_KEEP=1 skips
# the clean-up at the end (the set-up, the lingering and the runtime
# user's containers stay).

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
OTHER=os-other
SUB_START=1000000
SOCKDIR=/run/openseat-podman
# The design's two trees of the podman kind (C88 onward of the design).
P=/var/lib/openseat-podman
R=/run/openseat-ctr
WORK=$(mktemp -d /tmp/os-s0b.XXXXXX)
chmod 755 "$WORK"
ALPINE_TAG=docker.io/library/alpine:3.20
PYTHON_TAG=docker.io/library/python:3.13-alpine
API=v4.0.0
SHIM=/usr/lib/os-s0b/shim
FIXTURE=$ROOT/tests/research/fixtures/podman-create.json
# The Hub's system-call filter: Podman's default, with every user
# namespace refused: unshare(2) fails, clone(2) only without
# CLONE_NEWUSER, clone3(2) answers ENOSYS so that the C library falls back.
SECCOMP=/usr/lib/os-s0b/seccomp.json
# The Hub that prints the scripts, and a configuration for it.
HUBBIN=${OPENSEAT_HUB:-}
HUBCONF=$WORK/hub.toml
: > "$HUBCONF"
chmod 0644 "$HUBCONF"
# A Podman outside the tested line (4.9.x) on a test host: the exact
# version, named as `accept_version` of the configuration's `podman`
# entry, so that the printed set-up takes it. Unset, the configuration
# stays empty, as before.
ACCEPT_VERSION=${OPENSEAT_TEST_PODMAN_ACCEPT_VERSION:-}
if [ -n "$ACCEPT_VERSION" ]; then
  if ! [[ $ACCEPT_VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "OPENSEAT_TEST_PODMAN_ACCEPT_VERSION=$ACCEPT_VERSION is not a version as Podman writes it, such as 5.4.2" >&2
    exit 2
  fi
  printf '[[backends]]\nname = "pod"\nkind = "podman"\n\n[backends.podman]\naccept_version = "%s"\n' \
    "$ACCEPT_VERSION" > "$HUBCONF"
  echo "S0R|$ARCH|ACCEPT-VERSION|INFO|Podman $ACCEPT_VERSION is accepted by OPENSEAT_TEST_PODMAN_ACCEPT_VERSION (accept_version of the printing configuration); it is not a tested version (4.9.x)"
fi

res() { echo "S0R|$ARCH|$1|$2|$3"; }
# Whether this host's Podman is the version the switch accepts, and not
# one of the tested line (4.9.x).
accepted_version() {
  local v
  [ -n "$ACCEPT_VERSION" ] || return 1
  v=$(podman version -f '{{.Client.Version}}' 2>/dev/null)
  case $v in 4.9.*) return 1 ;; esac
  [ "$v" = "$ACCEPT_VERSION" ]
}
sec() { echo; echo "================ $* ================"; }
show() {
  echo "+ $*"
  timeout "${T:-90}" bash -c '"$@"' _ "$@" > "$WORK/out" 2>&1
  local rc=$?
  sed -n "1,${H:-40}p" "$WORK/out" | sed 's/^/  | /'
  echo "  = exit $rc"
  return $rc
}
out() { cat "$WORK/out"; }
one() { out | tr '\n' ' ' | cut -c1-"${1:-200}"; }

ruid() { id -u "$RT"; }
CLEAN_PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
asrt() {
  local u
  u=$(ruid)
  (cd / && sudo -u "$RT" env -i PATH="$CLEAN_PATH" HOME="/var/lib/$RT" USER="$RT" LOGNAME="$RT" \
    XDG_RUNTIME_DIR="/run/user/$u" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$u/bus" "$@")
}
# shellcheck disable=SC2086
pm() { asrt podman ${OS_S0_PODMAN_ARGS:-} "$@"; }
ashub() { (cd / && sudo -u "$HUB" env -i PATH="$CLEAN_PATH" HOME=/ "$@"); }
asother() { (cd / && sudo -u "$OTHER" env -i PATH="$CLEAN_PATH" HOME="/home/$OTHER" "$@"); }
usys() { env -i PATH="$CLEAN_PATH" systemctl --user -M "$RT@" "$@"; }
migrate() { pm system migrate >/dev/null 2>&1; }
rt_up() {
  local u
  u=$(ruid)
  systemctl start "user-runtime-dir@$u.service" "user@$u.service" >/dev/null 2>&1
  for _ in $(seq 1 30); do [ -S "/run/user/$u/bus" ] && break; sleep 1; done
  migrate
  # The API's socket, if the set-up was run.
  usys start podman.socket >/dev/null 2>&1
  for _ in $(seq 1 30); do [ -S "$SOCKDIR/podman.sock" ] && break; sleep 1; done
}
hostuid() { ps -o uid= -p "$1" 2>/dev/null | tr -d ' '; }
cpid() { pm inspect -f '{{.State.Pid}}' "$1" 2>/dev/null; }
# The host id of a container's id, under the runtime's single mapping:
# container 0 is the runtime, container n is SUB_START + n - 1.
hid() { echo $((SUB_START + $1 - 1)); }
# Maintenance: container root with the capabilities over mapped ids only.
M=(run --rm --network=none --user 0:0 --cap-drop=all --cap-add=CHOWN,DAC_OVERRIDE,FOWNER,FSETID --security-opt=no-new-privileges)

export RT HUB OTHER CLEAN_PATH
export -f ruid asrt pm ashub asother usys

# Connects to each target and says what happened. Targets: name=host:port
# ([v6]:port, %auto is the first interface that is not loopback),
# name=/path (a Unix socket), name=dns:<name> (a lookup only).
cat > "$WORK/probe.py" <<'EOF'
import os, socket, sys
def iface():
    for n in sorted(os.listdir("/sys/class/net")):
        if n != "lo":
            return n
    return "lo"
for t in sys.argv[1:]:
    name, _, rest = t.partition("=")
    try:
        if rest.startswith("dns:"):
            r = socket.getaddrinfo(rest[4:], 443, type=socket.SOCK_STREAM)
            print(f"{name} REACHED {r[0][4][0]}")
            continue
        if rest.startswith("/"):
            s = socket.socket(socket.AF_UNIX)
            s.settimeout(3)
            s.connect(rest)
        else:
            host, port = rest.rsplit(":", 1)
            host = host.strip("[]").replace("%auto", "%" + iface())
            if not host or host == "-":
                print(f"{name} SKIPPED no address")
                continue
            ai = socket.getaddrinfo(host, int(port), type=socket.SOCK_STREAM)[0]
            s = socket.socket(ai[0], ai[1])
            s.settimeout(3)
            s.connect(ai[4])
        print(f"{name} REACHED")
        s.close()
    except Exception as e:
        print(f"{name} REFUSED {type(e).__name__}: {e}")
EOF
# A Unix socket server that prints the peer's credentials of each
# connection, answers "hello", and runs until killed.
cat > "$WORK/userve.py" <<'EOF'
import os, socket, struct, sys
path, mode = sys.argv[1], int(sys.argv[2], 8)
try:
    os.unlink(path)
except FileNotFoundError:
    pass
s = socket.socket(socket.AF_UNIX)
s.bind(path)
if mode:
    os.chmod(path, mode)
s.listen(8)
print("listening", path, flush=True)
while True:
    c, _ = s.accept()
    pid, uid, gid = struct.unpack("3i", c.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    print(f"peer pid={pid} uid={uid} gid={gid}", flush=True)
    try:
        c.sendall(b"hello\n")
    except OSError:
        pass
    c.close()
EOF
# A forward proxy for CONNECT on a Unix socket: a stand-in for the Hub's.
cat > "$WORK/proxy.py" <<'EOF'
import os, socket, sys, threading
path = sys.argv[1]
def pipe(a, b):
    try:
        while True:
            d = a.recv(65536)
            if not d:
                break
            b.sendall(d)
    except OSError:
        pass
    finally:
        for x in (a, b):
            try:
                x.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
def handle(c):
    buf = b""
    while b"\r\n\r\n" not in buf:
        d = c.recv(4096)
        if not d:
            c.close(); return
        buf += d
    head, _, rest = buf.partition(b"\r\n\r\n")
    line = head.split(b"\r\n")[0].decode()
    meth, target, _ = line.split(" ", 2)
    if meth != "CONNECT":
        c.sendall(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n"); c.close(); return
    host, port = target.rsplit(":", 1)
    print("CONNECT", target, flush=True)
    try:
        u = socket.create_connection((host, int(port)), timeout=20)
    except OSError as e:
        c.sendall(b"HTTP/1.1 502 Bad Gateway\r\n\r\n"); c.close(); return
    c.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
    if rest:
        u.sendall(rest)
    threading.Thread(target=pipe, args=(c, u), daemon=True).start()
    pipe(u, c)
try:
    os.unlink(path)
except FileNotFoundError:
    pass
s = socket.socket(socket.AF_UNIX)
s.bind(path)
os.chmod(path, 0o600)
s.listen(64)
print("proxy listening", path, flush=True)
while True:
    c, _ = s.accept()
    threading.Thread(target=handle, args=(c,), daemon=True).start()
EOF
# The relay inside a build: TCP on loopback to the proxy's Unix socket. A
# stand-in for the shim's relay (moved from the helper's).
cat > "$WORK/relay.py" <<'EOF'
import socket, sys, threading
port, path = int(sys.argv[1]), sys.argv[2]
def pipe(a, b):
    try:
        while True:
            d = a.recv(65536)
            if not d:
                break
            b.sendall(d)
    except OSError:
        pass
    finally:
        for x in (a, b):
            try:
                x.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
l = socket.socket()
l.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
l.bind(("127.0.0.1", port))
l.listen(64)
print("relay listening", port, flush=True)
while True:
    c, _ = l.accept()
    u = socket.socket(socket.AF_UNIX)
    u.connect(path)
    threading.Thread(target=pipe, args=(c, u), daemon=True).start()
    threading.Thread(target=pipe, args=(u, c), daemon=True).start()
EOF
chmod 644 "$WORK"/*.py

########################################################################
s_V() {
  sec "V: versions and the host"
  show sh -c 'grep PRETTY_NAME /etc/os-release; uname -srm; systemctl --version | head -1'
  T=600 H=5 show sh -c 'DEBIAN_FRONTEND=noninteractive apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends podman uidmap slirp4netns passt crun systemd-container jq dbus-user-session gcc libc6-dev acl iproute2 >/dev/null; echo installed'
  local p
  for p in fuse-overlayfs catatonit netavark aardvark-dns; do
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends "$p" >/dev/null 2>&1 || echo "  | optional package $p not installed"
  done
  res V1 INFO "packages: $(dpkg-query -W -f='${Package}=${Version} ' podman crun conmon passt uidmap systemd acl 2>/dev/null)"
  install -d /usr/lib/os-s0b
  if [ -f /usr/share/containers/seccomp.json ]; then
    # The Hub's filter, made by the script that makes packaging/seccomp.json,
    # from this host's own copy of Podman's.
    "$ROOT/scripts/seccomp.sh" --source /usr/share/containers/seccomp.json --out "$SECCOMP"
    chmod 0644 "$SECCOMP"
    res V3 INFO "Podman's default filter: $(jq -r .defaultAction /usr/share/containers/seccomp.json), $(jq '.syscalls | length' /usr/share/containers/seccomp.json) rules, unshare listed in $(jq '[.syscalls[] | select(.names | index("unshare"))] | length' /usr/share/containers/seccomp.json); the Hub's: $(jq '.syscalls | length' "$SECCOMP") rules; package $(dpkg -S /usr/share/containers/seccomp.json 2>/dev/null | cut -d: -f1) $(dpkg-query -W -f='${Version}' golang-github-containers-common 2>/dev/null)"
    local host_sum pinned_sum
    host_sum=$(sha256sum /usr/share/containers/seccomp.json | cut -d' ' -f1)
    pinned_sum=$("$ROOT/scripts/seccomp.sh" --print-source 2>&1)
    if [ "$host_sum" = "$pinned_sum" ] && cmp -s "$SECCOMP" "$ROOT/packaging/seccomp.json"; then
      res V4 PASS "this host's Podman filter is the pinned source of scripts/seccomp.sh ($host_sum), and the filter made from it is packaging/seccomp.json"
    elif accepted_version; then
      # The pinned source is 4.9.x's; another version ships its own
      # default filter. The Hub installs packaging/seccomp.json, not the
      # host's, so this is the version's difference, not the Hub's.
      res V4 INFO "a difference of Podman $ACCEPT_VERSION (OPENSEAT_TEST_PODMAN_ACCEPT_VERSION), not checked: this host's Podman filter is $host_sum, the pinned 4.9.x source $pinned_sum; the filter made here $(cmp -s "$SECCOMP" "$ROOT/packaging/seccomp.json" && echo equals || echo differs from) packaging/seccomp.json, which the Hub installs"
    else
      res V4 FAIL "this host's Podman filter is $host_sum, the pinned source $pinned_sum; the filter made here $(cmp -s "$SECCOMP" "$ROOT/packaging/seccomp.json" && echo equals || echo differs from) packaging/seccomp.json"
    fi
  else
    res V3 INFO "no /usr/share/containers/seccomp.json"
  fi
  res V2 INFO "filesystems: /var/lib $(stat -fc %T /var/lib), /run $(stat -fc %T /run); tmpfs ACLs: $(grep -o 'CONFIG_TMPFS_POSIX_ACL=.' "/boot/config-$(uname -r)" 2>/dev/null || echo unknown)"
}

s_U() {
  sec "U: users, subordinate ids, lingering, images"
  getent passwd "$HUB" >/dev/null || useradd --system --no-create-home --home-dir /var/lib/openseat --shell /usr/sbin/nologin "$HUB"
  getent passwd "$OTHER" >/dev/null || useradd --create-home --shell /bin/bash "$OTHER"
  # The runner's /etc/environment gives every manager another user's
  # XDG_RUNTIME_DIR (U0); the set-up only clears it from the manager.
  sed -i -E '/^(XDG_|DBUS_)/d' /etc/environment
  # The runtime user is the set-up's (section Z). Here: the Hub that
  # prints the scripts.
  if [ -z "$HUBBIN" ]; then
    local home cargo
    home=$(getent passwd "${SUDO_USER:-root}" | cut -d: -f6)
    cargo=$home/.cargo/bin/cargo
    [ -x "$cargo" ] || cargo=$(command -v cargo || echo cargo)
    T=2400 H=20 show sudo -u "${SUDO_USER:-root}" -H env PATH="$(dirname "$cargo"):/usr/bin:/bin" CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 \
      "$cargo" build -q --locked -p openseat-hub --bin openseat-hub --manifest-path "$ROOT/Cargo.toml"
    HUBBIN=$ROOT/target/debug/openseat-hub
  fi
  res U0 INFO "the Hub that prints the scripts: $("$HUBBIN" --version 2>&1)"
}

# The Hub's printed scripts: containers setup --print [...], containers recover --print.
printed() { "$HUBBIN" containers "$@" --config "$HUBCONF"; }

# After the set-up: the runtime user and its images.
runtime_ready() {
  local u
  u=$(ruid)
  show sh -c "id $HUB; id $RT; id $OTHER; grep -H $RT /etc/subuid /etc/subgid; ls -ld /var/lib/$RT"
  # The range the set-up chose; container n is SUB_START + n - 1.
  SUB_START=$(awk -F: -v u="$RT" '$1 == u { print $2; exit }' /etc/subuid)
  res U1 INFO "users: $(id "$HUB" | cut -d' ' -f1) $(id "$RT" | cut -d' ' -f1); runtime home $(stat -c '%a %U' "/var/lib/$RT"); user manager: $(systemctl is-active "user@$u.service")"
  T=300 H=3 show pm pull -q "$ALPINE_TAG"
  T=300 H=3 show pm pull -q "$PYTHON_TAG"
  res U2 INFO "podman $(pm version -f '{{.Client.Version}}' 2>&1); network command $(pm info -f '{{.Host.RootlessNetworkCmd}}' 2>&1)"
}

s_A() {
  sec "A: the REST socket for the Hub's user, as the printed set-up made it"
  show sh -c "ls -ld $SOCKDIR $SOCKDIR/podman.sock; cat /var/lib/$RT/.config/systemd/user/podman.socket.d/openseat.conf"
  show ashub curl -sS --unix-socket "$SOCKDIR/podman.sock" "http://d/$API/libpod/_ping"
  res A1 INFO "the Hub's user pings the API: $(one 80)"
}

########################################################################
# C113, C115(4): with the set-up's drop-in, the API's Podman reads the
# set-up's containers.conf alone, runs no OCI hook of the host and adds no
# mount of a mounts.conf, passes no proxy variable on, and every container
# carries the set-up's annotation. Each source is planted on the host; the
# podman command, which reads them, shows that each works (the control);
# a container made through the API must have none of them.
CONF=/etc/openseat/podman-containers.conf
CF_SAVED=$WORK/cf-saved
# cf_plant PATH: PATH moved aside (if it is there) before the experiment
# writes it; cf_restore puts every one back.
cf_plant() {
  mkdir -p "$CF_SAVED" "$(dirname "$1")"
  if [ -e "$1" ]; then mv "$1" "$CF_SAVED/$(printf '%s' "$1" | tr / _)"; fi
  echo "$1" >> "$CF_SAVED/list"
}
cf_restore() {
  local p
  [ -f "$CF_SAVED/list" ] || return 0
  while read -r p; do
    rm -rf "$p"
    if [ -e "$CF_SAVED/$(printf '%s' "$p" | tr / _)" ]; then mv "$CF_SAVED/$(printf '%s' "$p" | tr / _)" "$p"; fi
  done < "$CF_SAVED/list"
  rm -f "$CF_SAVED/list"
}
s_CF() {
  sec "CF (C113, C115(4)): Podman's API reads the set-up's file alone, with no hook, mount or proxy of the host"
  local pid info probe u home
  u=$(ruid); home=/var/lib/$RT
  show sh -c "stat -c '%n %U:%G %a' $CONF /etc/openseat/podman-mounts.conf; cat $CONF; cat $home/.config/systemd/user/podman.service.d/openseat.conf"
  res CF1 INFO "the files and the drop-in: $(one 600)"
  show usys show --property=Environment --property=EnvironmentFiles --property=ExecStart podman.service
  res CF2 INFO "podman.service as systemd shows it: $(one 600)"
  # The sources, planted.
  asrt mkdir -p "$home/.config/containers"
  # Each file sets keys of its own: the user's file replaces arrays the
  # system's sets, so that both would show through the podman command.
  asrt sh -c 'cat > "$HOME/.config/containers/containers.conf"' <<'CEOF'
[containers]
default_ulimits = ["nofile=1234:1234"]
annotations = ["s0b.user-file=read"]
CEOF
  cf_plant /etc/containers/containers.conf
  printf '[containers]\nenv = ["S0B_SYSTEM_FILE=read"]\n' > /etc/containers/containers.conf
  cf_plant "$CONF.d"
  mkdir -p "$CONF.d"; printf '[containers]\nannotations = ["s0b.conf-d=read"]\n' > "$CONF.d/s0b.conf"
  cf_plant /etc/containers/mounts.conf
  mkdir -p /var/lib/os-s0b-mnt /var/lib/os-s0b-umnt; echo planted > /var/lib/os-s0b-mnt/secret; echo planted > /var/lib/os-s0b-umnt/secret
  chmod -R a+rX /var/lib/os-s0b-mnt /var/lib/os-s0b-umnt
  echo "/var/lib/os-s0b-mnt:/run/s0b-mnt" > /etc/containers/mounts.conf
  local hook
  for hook in /usr/share/containers/oci/hooks.d/s0b.json /etc/containers/oci/hooks.d/s0b.json; do
    cf_plant "$hook"
    printf '{"version":"1.0.0","hook":{"path":"/usr/bin/touch","args":["touch","/tmp/os-s0b-hook-ran"]},"when":{"always":true},"stages":["prestart"]}\n' > "$hook"
  done
  cf_plant "$home/.config/systemd/user/podman.service.d/zz-s0b-proxy.conf"
  printf '[Service]\nEnvironment=http_proxy=http://s0b-proxy.invalid:3128\n' > "$home/.config/systemd/user/podman.service.d/zz-s0b-proxy.conf"
  chown "$RT:$RT" "$home/.config/systemd/user/podman.service.d/zz-s0b-proxy.conf"
  probe='ulimits={{.HostConfig.Ulimits}} annotations={{.Config.Annotations}} env={{.Config.Env}}'
  pm rm -f s0b-cf-cli s0b-cf-api s0b-cf-cli2 s0b-cf-api2 >/dev/null 2>&1
  # Round 1. The control (E10): the podman command, which has no
  # CONTAINERS_CONF, takes each planted source. A source that does not
  # take effect even there shows nothing by its absence through the API.
  # $CONF.d has no such control: only a reader of CONTAINERS_CONF could
  # read it.
  rm -f /tmp/os-s0b-hook-ran
  show pm run -d --name s0b-cf-cli --network=none "$ALPINE_TAG" sleep 60
  sleep 1
  show pm inspect -f "$probe" s0b-cf-cli
  local cli; cli=$(one 900)
  show pm exec s0b-cf-cli sh -c 'cat /run/s0b-mnt/secret 2>&1'
  local climnt; climnt=$(one 200)
  local c_user=no c_sys=no c_mnt=no c_hook=no cf3
  if echo "$cli" | grep -q 1234 && echo "$cli" | grep -q s0b.user-file; then c_user=yes; fi
  if echo "$cli" | grep -q S0B_SYSTEM_FILE; then c_sys=yes; fi
  if echo "$climnt" | grep -q planted; then c_mnt=yes; fi
  if [ -e /tmp/os-s0b-hook-ran ]; then c_hook=yes; fi
  local controls="the user's containers.conf $c_user, the system's $c_sys, the system's mounts.conf $c_mnt, a hook $c_hook"
  if [ "$c_user$c_sys$c_mnt$c_hook" = yesyesyesyes ]; then
    cf3=PASS
    res CF3 PASS "the control: the podman command takes each planted source: $controls"
  else
    cf3=FAIL
    res CF3 FAIL "the control: a planted source does not take effect even for the podman command ($controls): inspect: $cli; mount: $climnt"
  fi
  # The API, started afresh so that it reads its configuration now.
  rm -f /tmp/os-s0b-hook-ran
  usys daemon-reload; usys stop podman.service >/dev/null 2>&1
  show ashub curl -sS --unix-socket "$SOCKDIR/podman.sock" -H 'Content-Type: application/json' \
    -d "{\"name\":\"s0b-cf-api\",\"image\":\"$ALPINE_TAG\",\"command\":[\"sleep\",\"60\"],\"netns\":{\"nsmode\":\"none\"}}" \
    "http://d/$API/libpod/containers/create"
  res CF4a INFO "create: $(one 300)"
  # The control of the proxy (E10): the drop-in's variable is in the
  # service's environment. Read at once: the service ends when idle.
  local proxy=unknown
  pid=$(usys show --property=MainPID --value podman.service 2>/dev/null)
  if [ -n "$pid" ] && [ "$pid" != 0 ] && [ -r "/proc/$pid/environ" ]; then
    local penv; penv=$(tr '\0' '\n' < "/proc/$pid/environ" | grep -e '^CONTAINERS_' -e proxy | tr '\n' ' ')
    if echo "$penv" | grep -q 'http_proxy=http://s0b-proxy.invalid'; then proxy=yes; else proxy=no; fi
    if [ "$proxy" = yes ]; then
      res CF5 PASS "the control: the proxy drop-in is in the API service's environment: $penv; command: $(tr '\0' ' ' < "/proc/$pid/cmdline")"
    else
      res CF5 FAIL "the control: the proxy drop-in is not in the API service's environment: $penv"
    fi
  else
    res CF5 INFO "the API's process had already exited: the proxy's control is not shown"
  fi
  show ashub curl -sS -o /dev/null -w '%{http_code}\n' --unix-socket "$SOCKDIR/podman.sock" -X POST "http://d/$API/libpod/containers/s0b-cf-api/start"
  sleep 1
  show pm inspect -f "$probe" s0b-cf-api
  local api; api=$(one 900)
  show pm exec s0b-cf-api sh -c 'cat /run/s0b-mnt/secret 2>&1; env | grep -i proxy || echo no-proxy'
  local apiin; apiin=$(one 300)
  local apihook=no; [ -e /tmp/os-s0b-hook-ran ] && apihook=yes
  local leaked=
  pm inspect s0b-cf-api >/dev/null 2>&1 || leaked="$leaked no-container-was-made"
  if echo "$api" | grep -q -e 1234 -e s0b.user-file; then leaked="$leaked the-user's-containers.conf"; fi
  if echo "$api" | grep -q S0B_SYSTEM_FILE; then leaked="$leaked the-system's-containers.conf"; fi
  if echo "$api" | grep -q s0b.conf-d; then leaked="$leaked $CONF.d"; fi
  if echo "$api" | grep -qi proxy || ! echo "$apiin" | grep -q no-proxy; then leaked="$leaked the-proxy"; fi
  if echo "$apiin" | grep -q planted; then leaked="$leaked the-system's-mounts.conf"; fi
  if [ "$apihook" = yes ]; then leaked="$leaked a-hook"; fi
  if [ -n "$leaked" ]; then
    res CF4 FAIL "through the API:$leaked; inspect: $api; inside: $apiin"
  elif [ "$cf3" = PASS ] && [ "$proxy" = yes ]; then
    res CF4 PASS "a container made through the API has nothing of the user's or the system's containers.conf, of $CONF.d, of the system's mounts.conf, of a hook or of the service's proxy, each of which the controls show working: $api; inside: $apiin"
  else
    res CF4 INFO "nothing planted reached the API's container, but not every control took effect (CF3 $cf3, proxy $proxy), so this is shown only for those that did: $api; inside: $apiin"
  fi
  if echo "$api" | grep -q 'io.openseat.containers-conf:1'; then
    res CF7 PASS "the set-up's annotation is on the container (4.3-F reads it back)"
  else
    res CF7 FAIL "the set-up's annotation is missing: $api"
  fi
  # Round 2 (E10): the runtime user's own mounts.conf, alone. Podman uses
  # the first mounts file that exists, the user's before the system's, so
  # each is tried by itself.
  rm -f /etc/containers/mounts.conf
  asrt sh -c 'echo "/var/lib/os-s0b-umnt:/run/s0b-umnt" > "$HOME/.config/containers/mounts.conf"'
  show pm run -d --name s0b-cf-cli2 --network=none "$ALPINE_TAG" sleep 60
  sleep 1
  show pm exec s0b-cf-cli2 sh -c 'cat /run/s0b-umnt/secret 2>&1'
  local c_umnt=no
  if out | grep -q planted; then c_umnt=yes; fi
  if [ "$c_umnt" = yes ]; then
    res CF3u PASS "the control: the podman command takes the runtime user's own mounts.conf"
  else
    res CF3u FAIL "the control: the runtime user's mounts.conf does not take effect even for the podman command: $(one 200)"
  fi
  usys stop podman.service >/dev/null 2>&1
  show ashub curl -sS --unix-socket "$SOCKDIR/podman.sock" -H 'Content-Type: application/json' \
    -d "{\"name\":\"s0b-cf-api2\",\"image\":\"$ALPINE_TAG\",\"command\":[\"sleep\",\"60\"],\"netns\":{\"nsmode\":\"none\"}}" \
    "http://d/$API/libpod/containers/create"
  show ashub curl -sS -o /dev/null -w '%{http_code}\n' --unix-socket "$SOCKDIR/podman.sock" -X POST "http://d/$API/libpod/containers/s0b-cf-api2/start"
  sleep 1
  show pm exec s0b-cf-api2 sh -c 'cat /run/s0b-umnt/secret 2>&1 || true; echo exec-ran'
  if ! out | grep -q exec-ran; then
    res CF4u FAIL "no container could be run through the API: $(one 200)"
  elif out | grep -q planted; then
    res CF4u FAIL "a container made through the API has the mount of the runtime user's mounts.conf: $(one 200)"
  elif [ "$c_umnt" = yes ]; then
    res CF4u PASS "a container made through the API has no mount of the runtime user's mounts.conf, which the control shows working"
  else
    res CF4u INFO "no mount of the runtime user's mounts.conf through the API, but its control did not take effect"
  fi
  # Does info name the file? (4.3-F would compare it.)
  info=$(ashub curl -sS --unix-socket "$SOCKDIR/podman.sock" "http://d/$API/libpod/info" 2>&1)
  echo "$info" > "$WORK/info.json"
  if grep -q "$CONF" "$WORK/info.json"; then
    res CF6 INFO "info names $CONF at: $(jq -c "paths(type == \"string\" and . == \"$CONF\")" "$WORK/info.json" 2>&1 | tr '\n' ' ')"
  else
    res CF6 INFO "info does not name $CONF; the paths of files it names: $(jq -c '[paths(type == "string" and test("\\.conf$"))]' "$WORK/info.json" 2>&1 | cut -c1-300)"
  fi
  # The printed set-up's check refuses the proxy drop-in (M6).
  printed setup --print > "$WORK/setup-cf.sh"
  T=600 H=30 show bash "$WORK/setup-cf.sh"
  local rc=$?
  if [ "$rc" != 0 ] && out | grep -q 'sets http_proxy'; then
    res CF8 PASS "the printed set-up refuses a drop-in that adds a variable to podman.service: $(out | tail -n 1)"
  else
    res CF8 FAIL "the printed set-up with the proxy drop-in: exit $rc: $(out | tail -n 2 | tr '\n' ' ')"
  fi
  pm rm -f s0b-cf-cli s0b-cf-api s0b-cf-cli2 s0b-cf-api2 >/dev/null 2>&1
  cf_restore
  asrt rm -f "$home/.config/containers/containers.conf" "$home/.config/containers/mounts.conf"
  rm -rf /var/lib/os-s0b-mnt /var/lib/os-s0b-umnt /tmp/os-s0b-hook-ran
  usys daemon-reload; usys stop podman.service >/dev/null 2>&1
  # Put back as the set-up leaves it.
  T=600 H=10 show bash "$WORK/setup-cf.sh"
  local rc9=$?
  if [ "$rc9" = 0 ]; then
    res CF9 PASS "the printed set-up runs again to its end after the experiment"
  else
    res CF9 FAIL "the printed set-up after the experiment: exit $rc9: $(out | tail -n 2 | tr '\n' ' ')"
  fi
}

########################################################################
# C115(2): the runtime root is a tmpfs of its own. A container fills its
# runtime directory; the write stops at a limit, and the host's /run keeps
# its free space. With user quotas, another user can still write.
s_RQ() {
  sec "RQ (C115(2)): the runtime root is a bounded tmpfs of its own"
  local s1 s2 before after quota
  s1=$(hid 10001); s2=$(hid 10002)
  show sh -c "findmnt -o TARGET,FSTYPE,OPTIONS $R; grep ' $R ' /proc/self/mountinfo; systemctl is-enabled 'run-openseat\\x2dctr.mount'; uname -r"
  res RQ1 INFO "the mount: $(one 400)"
  quota=no; grep " $R " /proc/self/mountinfo | grep -q usrquota && quota=yes
  # The Hub's own reading of it (E7, E10): what 4.3-F will check at start.
  # F9: its reading of the user quotas must agree with the mount's.
  show "$HUBBIN" containers check-run-root
  local hubq=none
  if out | grep -q "a tmpfs of its own, .* with user quotas"; then hubq=yes
  elif out | grep -q "a tmpfs of its own, .* WITHOUT user quotas"; then hubq=no; fi
  if [ "$hubq" = "$quota" ]; then
    res RQ5 PASS "the Hub's check of the mount agrees with it (user quotas: $quota): $(one 200)"
  else
    res RQ5 FAIL "the Hub's check of the mount (user quotas: $hubq) and the mount (usrquota: $quota) differ: $(one 300)"
  fi
  install -d -m 0700 -o "$s1" -g "$s1" "$R/i/rq1"
  install -d -m 0700 -o "$s2" -g "$s2" "$R/i/rq2"
  before=$(df --output=avail -B1 /run | tail -n 1)
  T=300 show pm run --rm --network=none --user 10001:10001 -v "$R/i/rq1:/r" "$ALPINE_TAG" sh -c '
    dd if=/dev/zero of=/r/fill bs=1M 2>&1 | grep -m 1 -i -e "no space" -e "quota" || echo "dd: no error line"
    ls -l /r/fill; i=0
    while [ $i -lt 200000 ] && : > /r/n$i 2>/dev/null; do i=$((i + 1)); done
    echo "files: $i"; { : > /r/n$i; } 2>&1 | head -n 1'
  local fill; fill=$(one 400)
  after=$(df --output=avail -B1 /run | tail -n 1)
  show sh -c "df -B1 $R /run; du -sh $R/i/rq1"
  res RQ2 INFO "the fill: $fill; df: $(one 300)"
  if echo "$fill" | grep -q -i -e 'No space left' -e 'quota exceeded' && [ "$((before - after))" -lt $((16 * 1024 * 1024)) ]; then
    res RQ3 PASS "the fill stopped at a limit ($(echo "$fill" | grep -o -i -e 'No space left on device' -e 'Disk quota exceeded' | head -1)); the host's /run kept its free space ($before -> $after bytes)"
  else
    res RQ3 FAIL "the fill: $fill; the host's /run: $before -> $after bytes"
  fi
  T=120 show pm run --rm --network=none --user 10002:10002 -v "$R/i/rq2:/r" "$ALPINE_TAG" sh -c 'dd if=/dev/zero of=/r/f bs=1M count=1 2>&1 | tail -n 1 && : > /r/g && echo second-wrote'
  if [ "$quota" = yes ]; then
    # E10: shown only when the first user did reach its own limit.
    if ! echo "$fill" | grep -q -i 'quota exceeded'; then
      res RQ4 INFO "the first user did not reach its quota (the fill: $fill), so the second user's write shows nothing: $(one 200)"
    elif out | grep -q second-wrote; then
      res RQ4 PASS "with user quotas, a second user still writes after the first is at its limit"
    else
      res RQ4 FAIL "with user quotas, a second user could not write: $(one 300)"
    fi
  else
    res RQ4 INFO "this kernel's tmpfs has no user quotas (only the total bound): the second user: $(one 200)"
  fi
  rm -rf "$R/i/rq1" "$R/i/rq2"
}

########################################################################
# Every path the package and the helper make, with owner, group, mode
# and ACL.
snapshot() {
  local p
  for p in /etc/openseat /var/lib/openseat /run/openseat /run/openseat-helper /run/openseat-pam /run/openseat-netns /run/userdb /var/lib /run; do
    [ -e "$p" ] || { echo "$p absent"; continue; }
    find "$p" -maxdepth "$([ "$p" = /var/lib ] || [ "$p" = /run ] && echo 0 || echo 6)" -printf '%p %u:%g %m %y\n'
  done | grep -v -e '^/etc/openseat/podman-setup ' -e '^/etc/openseat/podman-setup.state ' -e '^/etc/openseat/podman-containers.conf ' -e '^/etc/openseat/podman-mounts.conf ' | sort
  getfacl -R -p -s /var/lib/openseat /run/openseat 2>/dev/null
}

s_Z() {
  sec "Z: the package as it installs today, then the set-up script"
  # The package: its tmpfiles file, as postinst runs it.
  show systemd-tmpfiles --create "$ROOT/packaging/openseat.tmpfiles"
  # What the helper and the Hub make at run time on the systemd kind:
  # the probes' directory, the Hub's socket directories, a systemd
  # space's bundle.
  install -d -m 0711 -o root -g root /run/openseat/p
  install -d -m 0700 -o "$HUB" -g "$HUB" /run/openseat/h /run/openseat/h/u1
  install -d -m 0700 -o "$HUB" -g "$HUB" /var/lib/openseat/bundles/sysd1
  install -d -m 0555 -o "$HUB" -g "$HUB" /var/lib/openseat/bundles/sysd1/b1
  echo 'print("a systemd bundle")' > /var/lib/openseat/bundles/sysd1/b1/app.py
  chown "$HUB:$HUB" /var/lib/openseat/bundles/sysd1/b1/app.py; chmod 0444 /var/lib/openseat/bundles/sysd1/b1/app.py
  install -d -m 0700 -o "$HUB" -g "$HUB" /var/lib/openseat/spaces/sysd1
  echo secret > /var/lib/openseat/spaces/sysd1/f; chown "$HUB:$HUB" /var/lib/openseat/spaces/sysd1/f
  snapshot > "$WORK/before"
  # The set-up as the Hub prints it, run as the operator would run it, and
  # then once more: it must be safe to run twice.
  printed setup --print > "$WORK/setup.sh"
  H=400 show cat "$WORK/setup.sh"
  T=600 H=60 show bash "$WORK/setup.sh"
  local rc1=$?
  T=600 H=60 show bash "$WORK/setup.sh"
  local rc2=$?
  if [ "$rc1" = 0 ] && [ "$rc2" = 0 ]; then
    res Z3 PASS "the printed set-up ran, and ran again, with exit 0"
  else
    res Z3 FAIL "the printed set-up: exit $rc1, then $rc2: $(one 300)"
  fi
  show sh -c "ls -ld $P $P/* $R $R/* $SOCKDIR; cat /etc/tmpfiles.d/openseat-podman.conf /etc/openseat/podman-setup; ls /etc/systemd/system/user@$(ruid).service.d"
  snapshot > "$WORK/after"
  if diff "$WORK/before" "$WORK/after" > "$WORK/zdiff"; then
    res Z1 PASS "the set-up changed no path the package or the helper makes (owner, group, mode, ACL compared on $(wc -l < "$WORK/before") lines)"
  else
    res Z1 FAIL "the set-up changed: $(tr '\n' ' ' < "$WORK/zdiff" | cut -c1-300)"
  fi
  res Z2 INFO "the set-up's tree: $(stat -c '%n %U:%G %a' $SOCKDIR $P $P/data $P/transfer $P/logs $R $R/i $R/h $R/b | tr '\n' ';')"
  runtime_ready
}

########################################################################
# The shim that section F8 drives (`shim maint`, piece 4.3-M): the
# package's, a build named by OPENSEAT_SHIM, or one built here from this
# checkout (static, for musl, as the release builds it).
MSHIM=/usr/lib/os-s0b/maint-shim
f8_shim() {
  local src=${OPENSEAT_SHIM:-}
  if [ -z "$src" ] && [ -x /usr/lib/openseat/shim ]; then src=/usr/lib/openseat/shim; fi
  if [ -z "$src" ]; then
    local home cargo rustup target
    home=$(getent passwd "${SUDO_USER:-root}" | cut -d: -f6)
    cargo=$home/.cargo/bin/cargo
    [ -x "$cargo" ] || cargo=$(command -v cargo || echo cargo)
    rustup=$(dirname "$cargo")/rustup
    target=$ARCH-unknown-linux-musl
    [ -x "$rustup" ] && sudo -u "${SUDO_USER:-root}" -H "$rustup" target add "$target" >/dev/null 2>&1
    T=2400 H=20 show sudo -u "${SUDO_USER:-root}" -H env PATH="$(dirname "$cargo"):/usr/bin:/bin" CARGO_INCREMENTAL=0 \
      "$cargo" build -q --locked --profile shim --target "$target" -p openseat-shim --bin shim --manifest-path "$ROOT/Cargo.toml"
    src=$ROOT/target/$target/shim/shim
  fi
  [ -x "$src" ] || return 1
  install -d -m 0755 "$(dirname "$MSHIM")"
  install -m 0755 "$src" "$MSHIM"
}

# Maintenance as the kind runs it: `shim maint` as the entrypoint, id 0 of
# the mapping with the four capabilities, no network, a read-only root;
# both roots of the kind's trees first a fresh, empty, read-only tmpfs of
# the container (C116(1), unless F8_MASKS=0), then each bind at the same
# path inside as outside. As the kind's body (`read_only_tmpfs: false`),
# Podman adds no tmpfs of its own (`/run`, `/tmp`, `/var/tmp`) to the
# read-only root; `/tmp` is the body's. Usage: mt BIND... -- OPERATION
# ARGS..., a BIND ending in :ro is read-only.
F8_MASKS=1
mt() {
  local -a v=() masks=()
  while [ $# -gt 0 ] && [ "$1" != -- ]; do
    case $1 in
      *:ro) v+=(-v "${1%:ro}:${1%:ro}:ro,nosuid,nodev") ;;
      *) v+=(-v "$1:$1:rw,nosuid,nodev") ;;
    esac
    shift
  done
  shift
  if [ "$F8_MASKS" = 1 ]; then
    masks=(--tmpfs "$P:ro,nosuid,nodev,noexec,notmpcopyup,mode=0755,size=65536"
           --tmpfs "$R:ro,nosuid,nodev,noexec,notmpcopyup,mode=0755,size=65536")
  fi
  pm run --rm --network=none --user 0:0 --cap-drop=all --cap-add=CHOWN,DAC_OVERRIDE,FOWNER,FSETID \
    --security-opt=no-new-privileges --read-only --read-only-tmpfs=false \
    --tmpfs /tmp:rw,nosuid,nodev,size=1048576 \
    -v "$MSHIM:/usr/lib/openseat/shim:ro" --entrypoint /usr/lib/openseat/shim \
    "${masks[@]}" "${v[@]}" "$ALPINE_TAG" maint "$@"
}
export MSHIM P R ALPINE_TAG F8_MASKS
export -f mt

s_F8() {
  sec "F8 (S0b-7 extended): the file model under the final modes, driven by shim maint"
  local s1 s2
  s1=$(hid 10001); s2=$(hid 10002)
  local DATA=$P/data
  if ! f8_shim; then
    res F8-0 FAIL "no shim to drive maintenance with: set OPENSEAT_SHIM, install the package, or install the musl target"
    return
  fi
  res F8-0 INFO "maintenance runs the shim $MSHIM ($(stat -c %s "$MSHIM") bytes)"
  # 0. C116(1): both roots a read-only tmpfs of the container, the binds
  # beneath them. Without that, the rest runs unmasked and says so.
  show mt "$DATA" -- mkdir "$DATA/spaces" 0 0 0700
  if [ -d "$DATA/spaces" ]; then
    res F8-15 PASS "maintenance ran with both roots a fresh, empty, read-only tmpfs and the binds beneath them (C116(1))"
  else
    res F8-15 FAIL "with both roots a read-only tmpfs: $(one)"
    F8_MASKS=0; export F8_MASKS
    show mt "$DATA" -- mkdir "$DATA/spaces" 0 0 0700
  fi
  # 1. Maintenance makes the category directories (`data` mounted), then
  # the spaces' directories (only the category mounted, C116(2)).
  local c
  for c in bundles envs runs; do show mt "$DATA" -- mkdir "$DATA/$c" 0 0 0700; done
  show mt "$DATA/spaces" -- mkdir "$DATA/spaces/sp1" 10001 10001 0700
  show mt "$DATA/spaces" -- mkdir "$DATA/spaces/sp2" 10002 10002 0700
  res F8-1 INFO "maintenance made the spaces: $(stat -c '%n %u %a' $DATA/spaces/sp1 $DATA/spaces/sp2 2>&1 | tr '\n' ';') (expected hosts ids $s1, $s2)"
  # 2. A bundle crosses in: the Hub writes an archive (ustar) into a
  # directory of its own under transfer; maintenance unpacks it into the
  # runtime's tree and makes it read-only.
  mkdir -p "$WORK/bsrc/sub"; echo 'print("bundle")' > "$WORK/bsrc/app.py"; echo data > "$WORK/bsrc/sub/x"
  tar -C "$WORK/bsrc" --format=ustar -cf "$WORK/b1.tar" app.py sub
  chmod 644 "$WORK/b1.tar"
  show ashub sh -c "umask 077; mkdir $P/transfer/op1 && chmod 0770 $P/transfer/op1 && cp $WORK/b1.tar $P/transfer/op1/in.tar && chmod 0644 $P/transfer/op1/in.tar && stat -c '%n %U:%G %a' $P/transfer/op1 $P/transfer/op1/in.tar"
  res F8-2 INFO "the Hub's operation directory and archive: $(one)"
  local ok=1
  show mt "$DATA/bundles" -- mkdir "$DATA/bundles/sp1" 0 0 0700 || ok=0
  show mt "$DATA/bundles/sp1" -- mkdir "$DATA/bundles/sp1/b1" 0 0 0700 || ok=0
  show mt "$DATA/bundles/sp1/b1" "$P/transfer/op1:ro" -- unpack "$P/transfer/op1/in.tar" "$DATA/bundles/sp1/b1" 0 0 || ok=0
  show mt "$DATA/bundles/sp1/b1" -- finish-build "$DATA/bundles/sp1/b1" || ok=0
  if [ $ok = 1 ] && [ "$(stat -c %a "$DATA/bundles/sp1/b1/app.py")" = 444 ]; then
    res F8-3 PASS "maintenance read the Hub's archive through transfer, unpacked it and made it read-only: $(stat -c '%n %u %a' "$DATA/bundles/sp1/b1" "$DATA/bundles/sp1/b1/sub" "$DATA/bundles/sp1/b1/app.py" | tr '\n' ';')"
  else
    res F8-3 FAIL "unpacking: $(one)"
  fi
  show ashub sh -c "rm $P/transfer/op1/in.tar && rmdir $P/transfer/op1 && echo hub-removed"
  if out | grep -q hub-removed; then res F8-4 PASS "the Hub removed its operation directory"; else res F8-4 FAIL "$(one)"; fi
  # 3. The log file: the Hub's, in the set-up's log directory.
  ashub sh -c "umask 077; : > $P/logs/i1.log; chmod 0622 $P/logs/i1.log"
  ashub ln -s "$P/logs/i1.log" /var/lib/openseat/logs/instances/i1.log
  # 4. The instance of space 1.
  show pm run --rm --network=none --user 10001:10001 --read-only --cap-drop=all --security-opt=no-new-privileges \
    -v "$DATA/spaces/sp1:/data" -v "$DATA/bundles/sp1/b1:/bundle:ro" -v "$P/logs/i1.log:/log/out" "$ALPINE_TAG" sh -c '
    umask 077; cd /data; echo data > f; mkdir d; echo inner > d/g; ln -s /var/lib/openseat/spaces/sysd1/f d/vlink
    cat /bundle/app.py; echo x > /bundle/w 2>/dev/null && echo bundle-WRITABLE || echo bundle-refused
    echo "line from the instance" >> /log/out && echo log-written
    rm -f /log/out 2>/dev/null && echo log-REMOVED || echo log-not-removed'
  local o; o=$(one)
  if echo "$o" | grep -q bundle-refused && echo "$o" | grep -q log-written && echo "$o" | grep -q log-not-removed && echo "$o" | grep -q 'print("bundle")'; then
    res F8-5 PASS "space 1's container wrote its data, read its bundle and not wrote it, appended to the Hub's log and could not remove it"
  else
    res F8-5 FAIL "space 1's container: $o"
  fi
  show ashub cat /var/lib/openseat/logs/instances/i1.log
  if out | grep -q 'line from the instance'; then res F8-6 PASS "the Hub reads the log through its own path (a link to the set-up's log directory)"; else res F8-6 FAIL "$(one)"; fi
  # 5. Space 2's container, given space 1's directory by mistake.
  show pm run --rm --network=none --user 10002:10002 --cap-drop=all --security-opt=no-new-privileges -v "$DATA/spaces/sp1:/other" "$ALPINE_TAG" sh -c '
    ls /other 2>&1 | head -1; cat /other/f 2>&1 | head -1; echo x > /other/new 2>&1 | head -1; echo x >> /other/f 2>&1 | head -1'
  if ! out | grep -qE '^data$' && [ ! -e "$DATA/spaces/sp1/new" ] && [ "$(cat "$DATA/spaces/sp1/f")" = data ]; then
    res F8-7 PASS "space 2's container, even with space 1's directory mounted, was refused read and write: $(one 160)"
  else
    res F8-7 FAIL "space 2's container: $(one)"
  fi
  # 6. A run's output crosses out: maintenance archives it into an
  # operation directory of the Hub's; the Hub reads it and removes both.
  # The output holds a link leading out and a fifo: the archive keeps the
  # link as a link and refuses the fifo, naming it.
  show mt "$DATA/runs" -- mkdir "$DATA/runs/r1" 0 0 0700
  show mt "$DATA/runs/r1" -- mkdir "$DATA/runs/r1/output" 10001 10001 0700
  show pm run --rm --network=none --user 10001:10001 -v "$DATA/runs/r1/output:/output" "$ALPINE_TAG" sh -c 'umask 077; mkdir /output/sub; echo result > /output/sub/report.html; ln -s /etc/shadow /output/evil; mkfifo /output/p'
  ashub sh -c "umask 077; mkdir $P/transfer/op2 && chmod 0770 $P/transfer/op2"
  show mt "$DATA/runs/r1/output:ro" "$P/transfer/op2" -- pack "$DATA/runs/r1/output" "$P/transfer/op2/out.tar"
  local refused_fifo=0
  out | grep -q '`p`' && [ ! -e "$P/transfer/op2/out.tar" ] && refused_fifo=1
  show mt "$DATA/runs/r1/output" -- remove "$DATA/runs/r1/output" p
  show mt "$DATA/runs/r1/output:ro" "$P/transfer/op2" -- pack "$DATA/runs/r1/output" "$P/transfer/op2/out.tar"
  res F8-8 INFO "maintenance archived the output (the fifo refused first: $refused_fifo): $(stat -c '%n %U:%G %a' "$P/transfer/op2/out.tar" 2>&1)"
  show ashub sh -c "cd /; tar -tvf $P/transfer/op2/out.tar; tar -xOf $P/transfer/op2/out.tar sub/report.html; rm $P/transfer/op2/out.tar && rmdir $P/transfer/op2 && echo hub-removed"
  if out | grep -q '^result' && out | grep -q hub-removed && [ $refused_fifo = 1 ]; then res F8-9 PASS "the Hub read the run's output from the archive and removed it; the fifo was refused by name: $(one 200)"; else res F8-9 FAIL "fifo refused: $refused_fifo; $(one)"; fi
  # 6b. An environment: built by a build's id, then made id 0's and
  # read-only by maintenance; any space whose key matches reads it.
  show mt "$DATA/envs" -- mkdir "$DATA/envs/k1" 10003 10003 0700
  show pm run --rm --network=none --user 10003:10003 -v "$DATA/envs/k1:/env" "$ALPINE_TAG" sh -c 'umask 077; mkdir /env/lib; echo pkg > /env/lib/mod.py; echo built'
  show mt "$DATA/envs/k1" -- finish-build "$DATA/envs/k1"
  show pm run --rm --network=none --user 10001:10001 -v "$DATA/envs/k1:/env:ro" "$ALPINE_TAG" sh -c 'cat /env/lib/mod.py; echo x > /env/lib/w 2>/dev/null && echo env-WRITABLE || echo env-refused'
  if out | grep -q '^pkg' && out | grep -q env-refused; then res F8-14 PASS "an environment built by a build id, finished by maintenance, read and not written by a space's container"; else res F8-14 FAIL "$(one)"; fi
  show mt "$DATA/envs" -- remove "$DATA/envs" k1
  # 7. Refusals.
  show asother sh -c "ls $P/data; ls $P/transfer; cat $P/logs/i1.log; ls $R; echo x >> $P/logs/i1.log"
  local refused; refused=$(out | grep -c 'Permission denied')
  if [ "$refused" -ge 5 ]; then res F8-10 PASS "a third local user is refused at every part of the set-up's trees ($refused refusals)"; else res F8-10 FAIL "third user: $(one 300)"; fi
  show asrt sh -c 'ls /var/lib/openseat; cat /var/lib/openseat/bundles/sysd1/b1/app.py; cat /var/lib/openseat/spaces/sysd1/f; ls /run/openseat/h; ls /run/openseat/p'
  refused=$(out | grep -c 'Permission denied')
  if [ "$refused" -ge 5 ]; then res F8-11 PASS "the runtime user is refused on the Hub's tree, a systemd space's bundle and data, the Hub's socket directories and the probes' directory ($refused refusals)"; else res F8-11 FAIL "runtime user: $(one 300)"; fi
  show pm "${M[@]}" -v /var/lib/openseat/bundles/sysd1:/b:ro "$ALPINE_TAG" cat /b/b1/app.py
  if out | grep -q 'systemd bundle'; then res F8-12 FAIL "a maintenance container read a systemd space's bundle"; else res F8-12 PASS "a maintenance container cannot even mount a systemd space's bundle: $(one 160)"; fi
  # 8. Removal, the planned way: maintenance removes the space's trees,
  # each with only its category mounted, following no link.
  show mt "$DATA/spaces" -- remove "$DATA/spaces" sp1
  show mt "$DATA/spaces" -- remove "$DATA/spaces" sp2
  show mt "$DATA/bundles" -- remove "$DATA/bundles" sp1
  show mt "$DATA/runs" -- remove "$DATA/runs" r1
  ashub rm -f /var/lib/openseat/logs/instances/i1.log "$P/logs/i1.log"
  local left; left=$(find "$DATA" "$P/transfer" "$P/logs" -mindepth 1 ! -path "$DATA/spaces" ! -path "$DATA/bundles" ! -path "$DATA/envs" ! -path "$DATA/runs" | head -5)
  if [ -z "$left" ] && [ "$(cat /var/lib/openseat/spaces/sysd1/f)" = secret ]; then
    res F8-13 PASS "everything removed the planned way, nothing left; the link's target outside untouched"
  else
    res F8-13 FAIL "left: $left"
  fi
  # 9. A runtime directory with an entry its owner cannot enter (C94,
  # S8-12): maintenance with only that directory mounted empties it.
  install -d -m 0700 -o "$HUB" -g "$HUB" "$R/i/m1"
  setfacl -m "u:$(ruid):rwx,u:$s1:rwx" "$R/i/m1" || res F8-16 INFO "setfacl failed: the entries of C91 are missing"
  show pm run --rm --network=none --user 10001:10001 -v "$R/i/m1:/w" "$ALPINE_TAG" sh -c 'mkdir /w/d && echo x > /w/d/f && chmod 0700 /w/d && echo made'
  show mt "$R/i/m1" -- clear "$R/i/m1"
  if [ -d "$R/i/m1" ] && [ -z "$(ls -A "$R/i/m1")" ]; then
    res F8-16 PASS "maintenance emptied a runtime directory with only that directory mounted"
  else
    res F8-16 FAIL "the runtime directory still holds: $(ls -A "$R/i/m1" 2>&1 | tr '\n' ' ')"
  fi
  rm -rf "$R/i/m1"
}

########################################################################
s_S8() {
  sec "S8 (S0b-8): the Hub's socket, the instance's socket, the environment file"
  local s1 s2 rtu
  s1=$(hid 10001); s2=$(hid 10002); rtu=$(ruid)
  # The Hub's socket of instance i1: a directory of the Hub's, closed, with
  # entries for the runtime (to mount it) and for the space's id; the
  # socket 0600 with an entry for the space's id.
  ashub sh -c "umask 077; mkdir $R/h/i1 $R/h/i2 && setfacl -m u:$rtu:x,u:$s1:x $R/h/i1 && setfacl -m u:$rtu:x,u:$s2:x $R/h/i2"
  ashub python3 "$WORK/userve.py" "$R/h/i1/hub.sock" 600 > "$WORK/hub1.log" 2>&1 &
  local hp=$!
  sleep 1
  show ashub setfacl -m "u:$s1:rw" "$R/h/i1/hub.sock"
  res S8-0 INFO "the Hub set an ACL on its own socket: $(one 100); $(getfacl -p -c "$R/h/i1/hub.sock" 2>&1 | tr '\n' ' ')"
  show pm run --rm --network=none --user 10001:10001 --cap-drop=all --security-opt=no-new-privileges -v "$R/h/i1:/run/openseat-hub" -v "$WORK:$WORK:ro" "$PYTHON_TAG" python3 "$WORK/probe.py" hub=/run/openseat-hub/hub.sock
  sleep 1
  if out | grep -q 'hub REACHED' && grep -q "uid=$s1 " "$WORK/hub1.log"; then
    res S8-1 PASS "space 1's workload reached the Hub's socket and was identified as host id $s1: $(grep peer "$WORK/hub1.log" | tail -1)"
  else
    res S8-1 FAIL "workload: $(one 100); Hub saw: $(tr '\n' ' ' < "$WORK/hub1.log")"
  fi
  show pm run --rm --network=none --user 10002:10002 --cap-drop=all --security-opt=no-new-privileges -v "$R/h/i1:/run/openseat-hub" -v "$WORK:$WORK:ro" "$PYTHON_TAG" python3 "$WORK/probe.py" hub=/run/openseat-hub/hub.sock
  if out | grep -q 'hub REFUSED'; then res S8-2 PASS "space 2's container, given space 1's Hub socket directory, is refused: $(one 120)"; else res S8-2 FAIL "$(one)"; fi
  show asrt python3 "$WORK/probe.py" hub="$R/h/i1/hub.sock"
  if out | grep -q 'hub REFUSED'; then res S8-3 PASS "the runtime user outside any container is refused the Hub's socket: $(one 120)"; else res S8-3 FAIL "the runtime user reached the Hub's socket: $(one)"; fi
  show asother python3 "$WORK/probe.py" hub="$R/h/i1/hub.sock"
  if out | grep -q 'hub REFUSED'; then res S8-4 PASS "a third user is refused: $(one 120)"; else res S8-4 FAIL "$(one)"; fi
  # Honestly: the runtime user owns the containers and can act as the
  # workload inside one.
  pm run -d --name s0b-i1 --network=none --user 10001:10001 -v "$R/h/i1:/run/openseat-hub" -v "$WORK:$WORK:ro" "$PYTHON_TAG" sleep 120 >/dev/null 2>&1
  show pm exec s0b-i1 python3 "$WORK/probe.py" hub=/run/openseat-hub/hub.sock
  res S8-5 INFO "the runtime user through podman exec into space 1's container: $(one 120)"
  pm rm -f s0b-i1 >/dev/null 2>&1
  kill $hp 2>/dev/null; pkill -u "$HUB" -f userve.py 2>/dev/null
  # The reverse path: the instance's own socket, which the Hub (and its
  # proxy) connects to. The instance's directory is the Hub's, with
  # entries for the runtime and the space's id, and a default entry so
  # that whatever the workload makes there the Hub may use.
  show ashub sh -c "umask 077; mkdir $R/i/i1 && setfacl -m u:$rtu:rwx,u:$s1:rwx $R/i/i1 && setfacl -d -m u::rwx,g::-,o::-,u:$HUB:rwx,m::rwx $R/i/i1 && getfacl -p $R/i/i1"
  res S8-6 INFO "the instance directory's ACL: $(out | grep -vE '^#|^$' | tr '\n' ' ')"
  # The environment file: 0600 with an entry for the space's id.
  ashub sh -c "umask 077; printf 'OPENSEAT_SECRET=s3\n' > $R/i/i1/env && setfacl -m u:$s1:r $R/i/i1/env"
  pm run -d --name s0b-w1 --network=none --user 10001:10001 --cap-drop=all --security-opt=no-new-privileges -v "$R/i/i1:/run/openseat" -v "$WORK:$WORK:ro" "$PYTHON_TAG" sh -c '
    umask 007; { cat /run/openseat/env && rm /run/openseat/env && echo env-read-and-removed; } > /run/openseat/seen 2>&1
    umask 077; mkdir -p /run/openseat/junk/deep && echo j > /run/openseat/junk/deep/f && chmod 0700 /run/openseat/junk/deep
    umask 077; python3 '"$WORK"'/userve.py /run/openseat/s 0 &
    umask 007; exec python3 '"$WORK"'/userve.py /run/openseat/s7 0' >/dev/null 2>&1
  sleep 3
  show bash -c "pm logs s0b-w1 2>&1 | head -5; ls -la $R/i/i1; getfacl -p $R/i/i1/s $R/i/i1/s7"
  res S8-7 INFO "the workload read and removed its environment file: $(ashub cat "$R/i/i1/seen" 2>&1 | tr '\n' ' '); file on the host now: $([ -e "$R/i/i1/env" ] && echo present || echo gone); the socket: $(stat -c '%U %a' "$R/i/i1/s" 2>&1), $(getfacl -p -c "$R/i/i1/s" 2>/dev/null | tr '\n' ' ')"
  show ashub python3 "$WORK/probe.py" inst="$R/i/i1/s" inst7="$R/i/i1/s7"
  if out | grep -q 'inst REACHED'; then res S8-8 PASS "the Hub reached the instance's socket made under umask 077, by the default entry"
  elif out | grep -q 'inst7 REACHED'; then res S8-8 PASS "the Hub reached the instance's socket made under umask 007 (not under 077: the umask masks the default entry): $(one 160)"
  else res S8-8 FAIL "the Hub: $(one)"; fi
  show asrt python3 "$WORK/probe.py" inst="$R/i/i1/s"
  res S8-9 INFO "the runtime user outside any container, to the instance's socket: $(one 120)"
  show asother python3 "$WORK/probe.py" inst="$R/i/i1/s"
  if out | grep -q 'inst REFUSED'; then res S8-10 PASS "a third user is refused the instance's socket: $(one 100)"; else res S8-10 FAIL "$(one)"; fi
  show pm run --rm --network=none --user 10002:10002 -v "$R/i/i1:/run/openseat" -v "$WORK:$WORK:ro" "$PYTHON_TAG" python3 "$WORK/probe.py" inst=/run/openseat/s
  if out | grep -q 'inst REFUSED'; then res S8-11 PASS "space 2's container, given space 1's instance directory, is refused: $(one 100)"; else res S8-11 FAIL "$(one)"; fi
  pm rm -f s0b-w1 >/dev/null 2>&1
  # Leftovers: the Hub removes what it can; what it cannot, maintenance
  # removes, then the Hub removes the directory.
  show ashub rm -rf "$R/i/i1"
  local left1; left1=$(find "$R/i/i1" 2>/dev/null | tr '\n' ' ')
  res S8-12 INFO "the Hub removing the instance directory alone left: ${left1:-nothing}"
  if [ -n "$left1" ]; then
    show pm "${M[@]}" -v "$R/i/i1:/r" "$ALPINE_TAG" sh -c 'rm -rf /r/* /r/.[!.]* 2>/dev/null; ls -la /r'
    show ashub rm -rf "$R/i/i1"
    if [ ! -e "$R/i/i1" ]; then res S8-13 PASS "maintenance emptied the directory and the Hub removed it"; else res S8-13 FAIL "left: $(find "$R/i/i1" | tr '\n' ' ')"; fi
  fi
  ashub rm -rf "$R/h/i1" "$R/h/i2"
}

########################################################################
s_IMG() {
  sec "IMG: the create call against an image with everything set"
  cat > "$WORK/Containerfile" <<EOF
FROM $ALPINE_TAG
ENV IMG_VAR=from-image PATH=/img/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
RUN mkdir -p /imgwd /vol && echo image > /vol/seed
WORKDIR /imgwd
VOLUME /vol
EXPOSE 8080
LABEL org.example.from-image=yes
STOPSIGNAL SIGUSR1
HEALTHCHECK --interval=5s CMD echo health-ran >> /tmp/health
ONBUILD RUN echo onbuild
USER 4242
ENTRYPOINT ["/bin/sh", "-c", "echo IMAGE-ENTRYPOINT-RAN; exec \"\$@\"", "--"]
CMD ["echo", "IMAGE-CMD-RAN"]
EOF
  chmod 644 "$WORK/Containerfile"
  T=300 H=10 show pm build --format docker -t localhost/s0b-everything:1 -f "$WORK/Containerfile" "$WORK"
  show pm image inspect -f '{{json .Config}}' localhost/s0b-everything:1
  res IMG0 INFO "the image's config: $(one 400)"
  # A shim stand-in: prints what it was started with, then execs.
  cat > "$WORK/shim.c" <<'CEOF'
#include <stdio.h>
#include <unistd.h>
#include <sys/stat.h>
extern char **environ;
int main(int argc, char **argv) {
  char cwd[256]; mode_t m = umask(0); umask(m);
  printf("SHIM uid=%d gid=%d cwd=%s umask=%03o argv1=%s\n", (int)getuid(), (int)getgid(), getcwd(cwd, sizeof cwd) ? cwd : "?", (unsigned)m, argc > 1 ? argv[1] : "-");
  for (char **e = environ; *e; e++) printf("SHIM env %s\n", *e);
  fflush(stdout);
  int i = 1; if (argc > 1 && argv[1][0] == 'e') i = 3; /* "exec --" */
  if (i < argc) { execv(argv[i], argv + i); perror("exec"); return 127; }
  return 0;
}
CEOF
  gcc -static -O2 -o "$SHIM" "$WORK/shim.c" 2>"$WORK/gcc.err" || { res IMG1 INFO "no shim: $(head -1 "$WORK/gcc.err")"; return; }
  chmod 0755 "$SHIM"
  local vols0; vols0=$(pm volume ls -q | wc -l)
  sed -e "s|@NAME@|s0b-img|" -e "s|@IMAGE@|localhost/s0b-everything:1|" -e "s|@SHIM@|$SHIM|" -e "s|@SECCOMP@|$SECCOMP|" \
      -e 's|@CMD@|echo WORKLOAD id=$(id -u):$(id -g) pwd=$(pwd) IMG_VAR=${IMG_VAR:-unset} PATH=$PATH; ls /vol 2>\&1; unshare -U true 2>\&1 \&\& echo UNSHARE-ALLOWED \|\| echo unshare-refused; sleep 2|' \
      "$FIXTURE" > "$WORK/body.json"
  chmod 644 "$WORK/body.json"
  show cat "$WORK/body.json"
  show ashub curl -sS --unix-socket "$SOCKDIR/podman.sock" -H 'Content-Type: application/json' --data-binary "@$WORK/body.json" "http://d/$API/libpod/containers/create"
  res IMG1 INFO "create: $(one 300)"
  show ashub curl -sS -o /dev/null -w '%{http_code}\n' --unix-socket "$SOCKDIR/podman.sock" -X POST "http://d/$API/libpod/containers/s0b-img/start"
  sleep 1
  show bash -c "pm inspect s0b-img | jq -c '.[0] | {ep:.Config.Entrypoint, cmd:.Config.Cmd, user:.Config.User, wd:.Config.WorkingDir, stop:.Config.StopSignal, health:.Config.Healthcheck, hstate:.State.Health, labels:.Config.Labels, annotations:.Config.Annotations, mounts:[.Mounts[]? | {Type, Destination, Source}], env:.Config.Env, ports:.Config.ExposedPorts, ro:.HostConfig.ReadonlyRootfs, caps:.EffectiveCaps, log:.HostConfig.LogConfig.Type, umask:.Config.Umask, timeout:.Config.StopTimeout}'"
  res IMG2 INFO "inspect while running: $(one 900)"
  show bash -c "systemctl --user -M $RT@ list-timers --all --no-pager 2>/dev/null | grep -c -i health || true"
  res IMG3 INFO "health-check timers of the runtime's manager: $(out | head -1)"
  sleep 3
  show pm logs s0b-img
  local lg; lg=$(one 700)
  res IMG4 INFO "the container's output (log driver none, so via podman exec below if empty): $lg"
  show pm start -a s0b-img
  local o; o=$(one 900)
  res IMG5 INFO "started again attached: $o"
  local vols1; vols1=$(pm volume ls -q | wc -l)
  if ! echo "$o" | grep -q IMAGE-ENTRYPOINT-RAN && ! echo "$o" | grep -q IMAGE-CMD-RAN && ! echo "$o" | grep -q 'IMG_VAR=from-image' && echo "$o" | grep -q 'WORKLOAD id=10001:10001 pwd=/ ' && [ "$vols0" = "$vols1" ]; then
    res IMG6 PASS "the planned body: the shim is the entrypoint, the image's command, environment, user and workdir are not in force, no anonymous volume (volumes $vols0 -> $vols1)"
  else
    res IMG6 FAIL "volumes $vols0 -> $vols1; output: $o"
  fi
  pm rm -f s0b-img >/dev/null 2>&1
  # The same image through a plain create, to see what the defaults would
  # have done.
  pm rm -f s0b-img2 >/dev/null 2>&1
  show ashub curl -sS --unix-socket "$SOCKDIR/podman.sock" -H 'Content-Type: application/json' -d '{"name":"s0b-img2","image":"localhost/s0b-everything:1","netns":{"nsmode":"none"}}' "http://d/$API/libpod/containers/create"
  show bash -c "pm inspect s0b-img2 | jq -c '.[0] | {ep:.Config.Entrypoint, cmd:.Config.Cmd, user:.Config.User, wd:.Config.WorkingDir, stop:.Config.StopSignal, health:.Config.Healthcheck, labels:.Config.Labels, mounts:[.Mounts[]? | {Type, Destination}], env:.Config.Env}'"
  res IMG7 INFO "a create with the defaults keeps: $(one 600); volumes now $(pm volume ls -q | wc -l)"
  pm rm -f -v s0b-img2 >/dev/null 2>&1
}

########################################################################
s_B1() {
  sec "B1 (S0b-1): a build restores through the relay with no network"
  local b; b=$(hid 10003)
  local rtu; rtu=$(ruid)
  ashub sh -c "umask 077; mkdir $R/b/bd1 && setfacl -m u:$rtu:x,u:$b:x $R/b/bd1"
  ashub python3 -u "$WORK/proxy.py" "$R/b/bd1/proxy.sock" > "$WORK/proxy.log" 2>&1 &
  local pp=$!
  sleep 1
  ashub setfacl -m "u:$b:rw" "$R/b/bd1/proxy.sock"
  mkdir -p "$WORK/proj"
  cat > "$WORK/proj/pyproject.toml" <<'EOF'
[project]
name = "s0b-fixture"
version = "0.1.0"
requires-python = ">=3.11"
dependencies = ["six==1.16.0", "idna==3.7"]
EOF
  chmod -R a+rX "$WORK/proj"
  T=600 H=60 show pm run --rm --network=none --user 10003:10003 --cap-drop=all --security-opt=no-new-privileges \
    -v "$R/b/bd1:/run/openseat-proxy" -v "$WORK:$WORK:ro" --tmpfs /work:rw,exec,size=1g,mode=1777 -e HOME=/work "$PYTHON_TAG" sh -c '
    python3 '"$WORK"'/relay.py 3128 /run/openseat-proxy/proxy.sock & sleep 1
    export HTTPS_PROXY=http://127.0.0.1:3128 HTTP_PROXY=http://127.0.0.1:3128
    cd /work && cp '"$WORK"'/proj/pyproject.toml . &&
    pip install --no-cache-dir --target /work/uvp uv >/work/pip.log 2>&1 && echo uv-installed || tail -3 /work/pip.log
    /work/uvp/bin/uv --version
    UV_CACHE_DIR=/work/cache /work/uvp/bin/uv sync --python /usr/local/bin/python3 2>&1 | tail -5
    /work/.venv/bin/python -c "import six, idna; print(\"RESTORED\", six.__version__, idna.__version__)"
    unset HTTPS_PROXY HTTP_PROXY
    python3 '"$WORK"'/probe.py direct=1.1.1.1:443 dnsname=dns:pypi.org'
  local o; o=$(one 900)
  if echo "$o" | grep -q 'RESTORED 1.16.0 3.7' && echo "$o" | grep -q 'direct REFUSED' && echo "$o" | grep -q 'dnsname REFUSED'; then
    res B1 PASS "uv sync restored through the relay and the Unix-socket proxy in a container with no network; the direct connection and DNS failed; proxy saw $(grep -c CONNECT "$WORK/proxy.log") CONNECTs"
  else
    res B1 FAIL "$o; proxy: $(head -5 "$WORK/proxy.log" | tr '\n' ' ')"
  fi
  show asrt python3 "$WORK/probe.py" proxy="$R/b/bd1/proxy.sock"
  res B1b INFO "the runtime user outside any container, to the build's proxy socket: $(one 120)"
  show asother python3 "$WORK/probe.py" proxy="$R/b/bd1/proxy.sock"
  res B1c INFO "a third user, to the build's proxy socket: $(one 120)"
  kill $pp 2>/dev/null; pkill -u "$HUB" -f proxy.py 2>/dev/null
  ashub rm -rf "$R/b/bd1"
}

########################################################################
s_UNS() {
  sec "UNS: can content create user namespaces inside a container"
  local f
  for f in "--cap-drop=all --security-opt=no-new-privileges" "" "--cap-drop=all --security-opt=no-new-privileges --security-opt=seccomp=$SECCOMP"; do
    # shellcheck disable=SC2086
    show pm run --rm --network=none --user 10001:10001 $f "$PYTHON_TAG" python3 -c '
import os
for name, flags in (("user", os.CLONE_NEWUSER), ("user+net", os.CLONE_NEWUSER | os.CLONE_NEWNET), ("user+mount", os.CLONE_NEWUSER | os.CLONE_NEWNS)):
    pid = os.fork()
    if pid == 0:
        try:
            os.unshare(flags); print(name, "CREATED", open("/proc/self/uid_map").read().strip() or "(no map)", flush=True)
        except OSError as e:
            print(name, "REFUSED", e, flush=True)
        os._exit(0)
    os.waitpid(pid, 0)'
    res "UNS[${f:-default flags}]" INFO "$(one 300)"
  done
  # What the Hub's filter must not break: threads, processes, a pipeline.
  show pm run --rm --network=none --user 10001:10001 --cap-drop=all --security-opt=no-new-privileges --security-opt=seccomp="$SECCOMP" "$PYTHON_TAG" sh -c '
    python3 -c "
import threading, subprocess, concurrent.futures as f
with f.ThreadPoolExecutor(8) as ex: print(\"threads\", sum(ex.map(lambda i: i, range(100))))
print(\"subprocess\", subprocess.run([\"sh\", \"-c\", \"echo a | tr a b\"], capture_output=True, text=True).stdout.strip())
import multiprocessing as m
with m.Pool(2) as p: print(\"pool\", sum(p.map(abs, range(10))))
"; echo sh-pipeline $(echo x | wc -c)'
  if out | grep -q 'threads 4950' && out | grep -q 'subprocess b' && out | grep -q 'pool 45' && out | grep -q 'sh-pipeline 2'; then
    res UNS3 PASS "under the Hub's filter threads, processes, a process pool and a pipeline work"
  else
    res UNS3 FAIL "$(one 400)"
  fi
  res UNS2 INFO "host: user.max_user_namespaces=$(sysctl -n user.max_user_namespaces) apparmor_restrict_unprivileged_userns=$(sysctl -n kernel.apparmor_restrict_unprivileged_userns 2>/dev/null || echo absent)"
}

########################################################################
s_OOM() {
  sec "OOM (S0b-2): the first process reads that its child was killed for memory"
  show pm run --rm --network=none --user 10001:10001 --memory=64m --memory-swap=64m "$PYTHON_TAG" sh -c '
    echo before: $(grep oom_kill /sys/fs/cgroup/memory.events)
    python3 -c "a = bytearray(256 << 20); print(len(a))"; echo child-exit=$?
    echo after: $(grep oom_kill /sys/fs/cgroup/memory.events)'
  local o; o=$(one 300)
  local b a
  b=$(echo "$o" | sed -n 's/.*before: oom_kill \([0-9]*\).*/\1/p'); a=$(echo "$o" | sed -n 's/.*after: oom_kill \([0-9]*\).*/\1/p')
  if [ -n "$b" ] && [ -n "$a" ] && [ "$a" -gt "$b" ] && echo "$o" | grep -q 'child-exit=137'; then
    res OOM1 PASS "the first process survived and read oom_kill $b -> $a; child exit 137"
  else
    res OOM1 FAIL "$o"
  fi
}

########################################################################
s_LOG() {
  sec "LOG (S0b-5): the Hub's file under a writing container and rotation"
  ashub sh -c "umask 077; : > $P/logs/r5.log; chmod 0622 $P/logs/r5.log"
  pm rm -f s0b-log >/dev/null 2>&1
  pm run -d --name s0b-log --network=none --user 10001:10001 -v "$P/logs/r5.log:/log/out" "$PYTHON_TAG" python3 -c '
import os, time
fd = os.open("/log/out", os.O_WRONLY | os.O_APPEND)
for i in range(1, 20001):
    os.write(fd, b"line %d\n" % i)
    if i % 50 == 0:
        time.sleep(0.02)
os.write(fd, b"END\n")' >/dev/null 2>&1
  local g
  for g in 1 2 3; do
    sleep 2
    # What logs::rotate does: copy, then truncate.
    ashub sh -c "cp $P/logs/r5.log /tmp/os-s0b-g$g.log && truncate -s 0 $P/logs/r5.log"
  done
  pm wait s0b-log >/dev/null 2>&1
  show pm run --rm --network=none --user 10001:10001 -v "$P/logs/r5.log:/log/out" "$ALPINE_TAG" sh -c 'rm /log/out; mv /log/out /log/x; echo tried'
  res LOG0 INFO "the container removing or renaming the file: $(one 200)"
  cat /tmp/os-s0b-g1.log /tmp/os-s0b-g2.log /tmp/os-s0b-g3.log "$P/logs/r5.log" 2>/dev/null > "$WORK/all.log"
  local nul lines missing dup order
  nul=$(tr -cd '\000' < "$WORK/all.log" | wc -c)
  lines=$(grep -c '^line ' "$WORK/all.log")
  missing=$(awk '/^line /{s[$2]=1} END{m=0; for(i=1;i<=20000;i++) if(!(i in s)) m++; print m}' "$WORK/all.log")
  dup=$(grep '^line ' "$WORK/all.log" | sort | uniq -d | wc -l)
  order=$(awk '/^line /{if ($2 < last) bad++; last=$2} END{print bad+0}' "$WORK/all.log")
  local sizes; sizes=$(wc -c /tmp/os-s0b-g*.log "$P/logs/r5.log" 2>/dev/null | head -4 | awk '{print $1}' | tr '\n' ' ')
  if [ "$nul" = 0 ] && [ "$order" = 0 ] && [ "$dup" = 0 ] && grep -q '^END' "$WORK/all.log"; then
    res LOG1 PASS "no zero bytes, no line twice, none out of order; $missing of 20000 lines lost in the copy-then-truncate window ($lines kept); generation sizes $sizes"
  else
    res LOG1 FAIL "zero bytes $nul, duplicates $dup, out of order $order, missing $missing, lines $lines; sizes $sizes"
  fi
  pm rm -f s0b-log >/dev/null 2>&1
  rm -f /tmp/os-s0b-g*.log; ashub rm -f "$P/logs/r5.log"
  # Content that does not append: a write at 1 TiB makes a sparse file.
  ashub sh -c "umask 077; : > $P/logs/r6.log; chmod 0622 $P/logs/r6.log"
  show pm run --rm --network=none --user 10001:10001 -v "$P/logs/r6.log:/log/out" "$PYTHON_TAG" python3 -c '
import os
fd = os.open("/log/out", os.O_WRONLY)
os.pwrite(fd, b"far\n", 1 << 40)
print("pwrite-done")'
  local sz bl
  sz=$(stat -c %s "$P/logs/r6.log"); bl=$(stat -c %b "$P/logs/r6.log")
  show ashub python3 -c "
import os
fd = os.open('$P/logs/r6.log', os.O_RDONLY)
d = os.lseek(fd, 0, os.SEEK_DATA)
print('first data at', d, 'bytes there:', os.pread(fd, 16, d))"
  local sd; sd=$(one 160)
  show ashub truncate -s 0 "$P/logs/r6.log"
  res LOG2 INFO "content wrote at 1 TiB without O_APPEND: size $sz, blocks $bl; the Hub's SEEK_DATA: $sd; truncation by the Hub: exit $(out | head -1)$(stat -c ' size after %s' "$P/logs/r6.log")"
  ashub rm -f "$P/logs/r6.log"
}

########################################################################
s_LIV() {
  sec "LIV (S0b-3, liveness): what the Hub's user can see of a container, and what removal does"
  pm rm -f s0b-liv >/dev/null 2>&1
  pm run -d --name s0b-liv --network=none --user 10001:10001 "$ALPINE_TAG" sleep 600 >/dev/null 2>&1
  sleep 1
  local cp wp cg scope
  cp=$(pm inspect -f '{{.State.ConmonPid}}' s0b-liv 2>/dev/null); wp=$(cpid s0b-liv)
  cg=$(sed -n 's/^0:://p' "/proc/$wp/cgroup")
  scope=$cg
  case $scope in */container) scope=${scope%/container} ;; esac
  show ashub sh -c "cat /proc/$cp/comm; cut -d' ' -f22 /proc/$cp/stat; cat /sys/fs/cgroup$scope/cgroup.events; cat /sys/fs/cgroup$cg/cgroup.events"
  res LIV1 INFO "conmon $cp, workload $wp, cgroup $cg; the Hub's user reads: $(one 300)"
  show sh -c "mount | grep ' /proc ' "
  res LIV1b INFO "proc mount options: $(one 160)"
  kill -9 "$cp"
  sleep 2
  res LIV2 INFO "conmon killed: workload $(kill -0 "$wp" 2>/dev/null && echo alive || echo dead); podman says $(pm inspect -f '{{.State.Status}}' s0b-liv 2>&1); scope $(tr '\n' ' ' < "/sys/fs/cgroup$scope/cgroup.events" 2>&1)"
  show pm rm -f s0b-liv
  sleep 1
  res LIV3 INFO "after delete with force: workload $(kill -0 "$wp" 2>/dev/null && echo ALIVE || echo dead); scope $( [ -e "/sys/fs/cgroup$scope" ] && tr '\n' ' ' < "/sys/fs/cgroup$scope/cgroup.events" || echo removed)"
  # The API down: a container keeps running, and inspect fails.
  pm run -d --name s0b-liv2 --network=none "$ALPINE_TAG" sleep 600 >/dev/null 2>&1
  usys stop podman.socket podman.service
  show ashub curl -sS -m 5 --unix-socket "$SOCKDIR/podman.sock" "http://d/$API/libpod/containers/s0b-liv2/json"
  res LIV4 INFO "API stopped: inspect answers $(one 120); the container's process $(kill -0 "$(cpid s0b-liv2)" 2>/dev/null && echo alive || echo dead)"
  usys start podman.socket; sleep 2
  pm rm -f s0b-liv2 >/dev/null 2>&1
}

########################################################################
s_N6() {
  sec "N6 (S0b-6 extended): what pasta reaches, and the address rules on the runtime's manager"
  local u lan gw lan6
  u=$(ruid)
  lan=$(ip -4 -o addr show dev "$(ip -4 route show default | awk '{print $5; exit}')" | awk '{sub("/.*","",$4); print $4; exit}')
  gw=$(ip -4 route show default | awk '{print $3; exit}')
  lan6=$(ip -6 -o addr show scope global 2>/dev/null | awk '{sub("/.*","",$4); print $4; exit}')
  show sh -c 'cat /etc/resolv.conf | grep -v "^#"; ip -o addr; sysctl net.ipv6.conf.all.disable_ipv6'
  # Targets on this host that an instance must not reach: a secondary
  # address, a link-local address of each family and a unique local one,
  # all on a dummy interface, with listeners; the cloud's metadata address.
  ip link add os0b type dummy 2>/dev/null; ip link set os0b up
  ip addr add 10.250.7.1/24 dev os0b; ip addr add 169.254.77.1/16 dev os0b
  ip -6 addr add fe80::7:1/64 dev os0b nodad 2>/dev/null; ip -6 addr add fd00:7::1/64 dev os0b nodad 2>/dev/null
  cat > "$WORK/listen.py" <<'EOF'
import socket, select, time
socks = []
for fam, addr in ((socket.AF_INET, ("0.0.0.0", 18180)), (socket.AF_INET, ("127.0.0.1", 18181)), (socket.AF_INET6, ("::", 18180))):
    try:
        s = socket.socket(fam); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        if fam == socket.AF_INET6:
            s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        s.bind(addr); s.listen(16); socks.append(s)
    except OSError as e:
        print("no listener", addr, e, flush=True)
end = time.time() + 3600
while time.time() < end:
    r, _, _ = select.select(socks, [], [], 1)
    for s in r:
        c, a = s.accept(); print("accepted from", a, flush=True); c.close()
EOF
  local lp=
  # The listeners, started afresh before each check that needs them (E10).
  listen_start() {
    if [ -n "$lp" ]; then kill "$lp" 2>/dev/null; wait "$lp" 2>/dev/null; fi
    python3 "$WORK/listen.py" >> "$WORK/listen.log" 2>&1 &
    lp=$!
    sleep 1
  }
  listen_start
  local TARGETS="imds=169.254.169.254:80 ll4=169.254.77.1:18180 ll6=[fe80::7:1%auto]:18180 sec4=10.250.7.1:18180 ula6=[fd00:7::1]:18180 lan=$lan:18180 lan6=[${lan6:--}]:18180 host_lo=127.0.0.1:18181 gw=$gw:18180 docker0=172.17.0.1:18180 peer=$lan:18099 out4=1.1.1.1:443 out_name=pypi.org:443 dns=dns:pypi.org"
  show python3 "$WORK/probe.py" $TARGETS
  res N6-0 INFO "from the host itself: $(out | awk '{print $1"="$2}' | tr '\n' ' ')"
  local NET="pasta:-t,none,-u,none,-T,none,-U,none,--no-map-gw,--dns-forward,169.254.1.1"
  probe_round() {
    local label=$1
    pm rm -f s0b-peer s0b-probe >/dev/null 2>&1
    pm run -d --name s0b-peer --network="$NET" "$PYTHON_TAG" python3 -m http.server 18099 >/dev/null 2>&1
    pm run -d --name s0b-probe --network="$NET" --dns=169.254.1.1 -v "$WORK:$WORK:ro" "$PYTHON_TAG" sleep 120 >/dev/null 2>&1
    sleep 2
    show sh -c "ps -o args= -u $u | grep '^/usr/bin/pasta\|^pasta' | head -2"
    res "N6-$label-pasta" INFO "$(one 400)"
    T=120 show pm exec s0b-probe sh -c "cat /etc/resolv.conf | grep -v '^#'; python3 $WORK/probe.py $TARGETS"
    res "N6-$label" INFO "$(out | grep -E 'REACHED|REFUSED|SKIPPED' | awk '{print $1"="$2}' | tr '\n' ' ')"
    pm rm -f s0b-peer s0b-probe >/dev/null 2>&1
  }
  # Without the rules: the set-up's drop-in moved away, the manager
  # restarted.
  local rules=/etc/systemd/system/user@$u.service.d/openseat-network.conf
  local srules=/etc/systemd/system/user-$u.slice.d/openseat-network.conf
  mv "$rules" "$WORK/network-rules.saved"
  mv "$srules" "$WORK/slice-rules.saved"
  systemctl daemon-reload; systemctl restart "user@$u.service"; rt_up
  probe_round a
  # The control of N6-session (E10): without the rules, a session of the
  # runtime user reaches the targets.
  listen_start
  # The metadata address is tried too (C123(9)): only where it answers
  # without the rules can a time-out under them be read as the rules'.
  local imds_answers=no
  T=60 show su -s /bin/sh "$RT" -c "cat /proc/self/cgroup; python3 $WORK/probe.py sec4=10.250.7.1:18180 lan=$lan:18180 imds=169.254.169.254:80"
  if out | grep -q 'imds REACHED'; then imds_answers=yes; fi
  res N6-session-control-imds INFO "without the rules a session of $RT reaches the metadata address: $imds_answers"
  if out | grep -q 'sec4 REACHED' && out | grep -q 'lan REACHED'; then
    res N6-session-control PASS "without the rules a session of $RT reaches this host's addresses: $(out | grep -E 'REACHED|REFUSED' | awk '{print $1"="$2}' | tr '\n' ' ')"
  else
    res N6-session-control FAIL "without the rules a session of $RT did not reach this host's addresses, so N6-session shows nothing: $(one 300)"
  fi
  # The address rules as the Hub prints them for the host's addresses of
  # the moment, the dummy interface's included, run as printed.
  printed setup --print --network-rules > "$WORK/rules.sh"
  show cat "$WORK/rules.sh"
  show bash "$WORK/rules.sh"
  res N6-printed INFO "the printed --network-rules: $(one 200)"
  show cat "$rules"
  show sh -c "systemctl show user@$u.service -p IPAddressDeny -p IPAddressAllow; systemctl show user-$u.slice -p IPAddressDeny -p IPAddressAllow"
  res N6-rules INFO "$(one 600)"
  probe_round b-reload-only
  systemctl restart "user@$u.service"; rt_up
  probe_round c-restarted
  T=300 H=3 show pm pull -q docker.io/library/busybox:1.37
  res N6-pull INFO "a pull under the rules: $(one 120)"
  show pm run --rm --network=none -v "$WORK:$WORK:ro" "$PYTHON_TAG" python3 "$WORK/probe.py" $TARGETS
  res N6-deny INFO "network=none: $(out | awk '{print $1"="$2}' | tr '\n' ' ')"
  # C115(5): processes of the runtime user outside its manager. A session
  # (su opens one through pam_systemd) lies in its slice, which has the
  # rules; cron and at refuse the user. A system unit that root starts
  # as that user lies in system.slice and is not covered: only root can
  # start one, and root is not who the rules guard against.
  local cg imds_ok=no
  listen_start
  T=60 show su -s /bin/sh "$RT" -c "cat /proc/self/cgroup; python3 $WORK/probe.py sec4=10.250.7.1:18180 lan=$lan:18180 imds=169.254.169.254:80 meta6=[fd00:ec2::254]:80"
  cg=$(out | grep '^0::' | head -n 1)
  # E10: only what the address rules give counts: EPERM, or a connection
  # that times out because the kernel drops its packets on the way out
  # (what a real host showed for TCP, with the control just before
  # reaching the same listener). A listener that is gone (a refused
  # connection) or a probe that did not run is no pass. F9: on
  # a host with no route to the metadata address the kernel answers
  # ENETUNREACH before any rule is asked: its own result, not a FAIL.
  # C123(9), C2 of the review: a time-out of the metadata address counts
  # as denied only with a control for it: the control above reached it
  # without the rules (so something answers there), and in this same
  # session a denied address known to answer (sec4, reached by the
  # control) also timed out (so a time-out is what a denied address gives
  # here). EPERM is the rules' own answer and needs no control. Without
  # the control the metadata address is not shown either way
  # (N6-session-imds INFO), and N6-session rests on sec4 and lan alone.
  local denied='REFUSED (PermissionError|TimeoutError)'
  if out | grep -q 'imds REFUSED PermissionError'; then
    imds_ok=yes
  elif out | grep -q 'imds REFUSED TimeoutError'; then
    if [ "$imds_answers" = yes ] && out | grep -q 'sec4 REFUSED TimeoutError'; then
      imds_ok=yes
      res N6-session-imds PASS "the metadata address timed out under the rules; without them it answered, and the denied sec4 timed out alike in this session"
    else
      imds_ok=unshown
      res N6-session-imds INFO "the metadata address timed out, but no control shows that a time-out there is the rules' (answered without the rules: $imds_answers; sec4 timed out here: $(out | grep -q 'sec4 REFUSED TimeoutError' && echo yes || echo no)): not counted either way"
    fi
  elif ! ip route get 169.254.169.254 >/dev/null 2>&1 && out | grep -q 'imds REFUSED OSError: \[Errno 101\]'; then
    imds_ok=unshown
    res N6-session-noroute INFO "no route to 169.254.169.254 on this host: the rules for it are not shown by a session"
  fi
  if echo "$cg" | grep -q "user-$u.slice" && out | grep -Eq "sec4 $denied" &&
    out | grep -Eq "lan $denied" && [ "$imds_ok" != no ]; then
    res N6-session PASS "a session of $RT ($cg) reaches no denied address (refused or dropped; the metadata address $([ "$imds_ok" = yes ] && echo included || echo "not shown, see N6-session-imds or N6-session-noroute")): $(out | grep -E 'REACHED|REFUSED|SKIPPED' | awk '{print $1"="$2"="$3}' | tr '\n' ' ')"
  elif echo "$cg" | grep -q "user-$u.slice"; then
    res N6-session FAIL "a session of $RT ($cg): $(one 400)"
  else
    res N6-session INFO "su opened no session of its own here ($cg): $(one 300)"
  fi
  T=60 show systemd-run --quiet --wait --pipe --collect --uid="$RT" sh -c "cat /proc/self/cgroup; python3 $WORK/probe.py sec4=10.250.7.1:18180 imds=169.254.169.254:80"
  res N6-sysunit INFO "a system unit root starts as $RT (not covered; out of scope): $(one 300)"
  # E2: an allow list on user.slice opens what the deny lists of the
  # runtime user's units hold (systemd.resource-control(5)); the printed
  # rules refuse to finish while it is there.
  mkdir -p /etc/systemd/system/user.slice.d
  printf '[Slice]\nIPAddressAllow=10.250.7.0/24\n' > /etc/systemd/system/user.slice.d/zz-s0b-allow.conf
  systemctl daemon-reload
  listen_start
  T=60 show su -s /bin/sh "$RT" -c "python3 $WORK/probe.py sec4=10.250.7.1:18180 lan=$lan:18180"
  # F9: C118(4)'s premise, that such an allow opens the deny lists.
  if out | grep -q 'sec4 REACHED'; then
    res N6-allow-reach PASS "an allow on user.slice opens 10.250.7.1 for a session of $RT despite the deny lists: $(one 200)"
  elif out | grep -q 'sec4 REFUSED PermissionError'; then
    res N6-allow-reach FAIL "an allow on user.slice did not open 10.250.7.1: the deny lists held (the set-up's refusal is then stricter than needed): $(one 200)"
  else
    res N6-allow-reach INFO "the probe showed neither: $(one 200)"
  fi
  T=120 show bash "$WORK/rules.sh"
  local arc=$?
  if [ "$arc" != 0 ] && out | grep -q 'user.slice allows 10.250.7.0/24'; then
    res N6-allow-refused PASS "the printed rules refuse an allow list on user.slice that holds a denied address: $(out | tail -n 1)"
  else
    res N6-allow-refused FAIL "the printed rules with an allow list on user.slice: exit $arc: $(one 300)"
  fi
  rm -f /etc/systemd/system/user.slice.d/zz-s0b-allow.conf
  rmdir /etc/systemd/system/user.slice.d 2>/dev/null
  systemctl daemon-reload
  if command -v crontab >/dev/null; then
    T=30 show sudo -u "$RT" crontab -l
    if out | grep -qi 'not allowed'; then res N6-cron PASS "crontab refuses $RT: $(one 120)"; else res N6-cron FAIL "crontab -l as $RT: $(one 200)"; fi
  else
    res N6-cron INFO "no crontab on this host"
  fi
  if command -v atq >/dev/null; then
    T=30 show sudo -u "$RT" atq
    if out | grep -qi 'permission'; then res N6-at PASS "at refuses $RT: $(one 120)"; else res N6-at FAIL "atq as $RT: $(one 200)"; fi
  else
    res N6-at INFO "no at on this host"
  fi
  # E5, E10: jobs already waiting. A crontab planted in the spool, and an
  # at job queued while at.deny left the user out: whether they run
  # whatever the deny files say, and that the printed set-up refuses them.
  rm -f /tmp/os-s0b-cron-ran /tmp/os-s0b-at-ran
  local planted=
  if [ -d /var/spool/cron/crontabs ]; then
    echo '* * * * * touch /tmp/os-s0b-cron-ran' > "/var/spool/cron/crontabs/$RT"
    chown "$RT:crontab" "/var/spool/cron/crontabs/$RT" 2>/dev/null || chown "$RT" "/var/spool/cron/crontabs/$RT"
    chmod 600 "/var/spool/cron/crontabs/$RT"
    touch /var/spool/cron/crontabs
    planted="$planted crontab"
  fi
  if command -v at >/dev/null && [ -f /etc/at.deny ]; then
    cp -p /etc/at.deny "$WORK/at.deny.saved"
    grep -vx "$RT" "$WORK/at.deny.saved" > /etc/at.deny
    echo 'touch /tmp/os-s0b-at-ran' | sudo -u "$RT" at now + 1 minute >/dev/null 2>&1 && planted="$planted at"
    cp -p "$WORK/at.deny.saved" /etc/at.deny
  fi
  local planted_at=$SECONDS
  printed setup --print > "$WORK/setup-n6.sh"
  T=600 H=20 show bash "$WORK/setup-n6.sh"
  local jrc=$?
  if [ -z "$planted" ]; then
    res N6-jobs-refused INFO "neither a cron spool nor at here: nothing planted"
  elif [ "$jrc" != 0 ] && out | grep -q 'wait for cron or at'; then
    res N6-jobs-refused PASS "the printed set-up refuses the waiting jobs ($planted): $(out | tail -n 1)"
  else
    res N6-jobs-refused FAIL "the printed set-up with waiting jobs ($planted): exit $jrc: $(out | tail -n 2 | tr '\n' ' ')"
  fi
  while [ $((SECONDS - planted_at)) -lt 130 ]; do sleep 5; done
  case $planted in *crontab*)
    if [ -e /tmp/os-s0b-cron-ran ]; then res N6-cron-planted INFO "a crontab planted in the spool ran, $RT in cron.deny or not: the set-up's refusal is what stops it"
    else res N6-cron-planted INFO "a crontab planted in the spool did not run within two minutes"; fi ;;
  esac
  case $planted in *at*)
    if [ -e /tmp/os-s0b-at-ran ]; then res N6-at-planted INFO "an at job queued before $RT was in at.deny ran: the set-up's refusal is what stops it"
    else res N6-at-planted INFO "an at job queued before $RT was in at.deny did not run within two minutes"; fi ;;
  esac
  rm -f "/var/spool/cron/crontabs/$RT" /tmp/os-s0b-cron-ran /tmp/os-s0b-at-ran
  if command -v atq >/dev/null; then
    for j in $(atq | awk -v u="$RT" '$NF == u { print $1 }'); do atrm "$j"; done
  fi
  T=600 H=10 show bash "$WORK/setup-n6.sh"
  local arc2=$?
  if [ "$arc2" = 0 ]; then
    res N6-jobs-after PASS "the printed set-up runs to its end with the jobs removed"
  else
    res N6-jobs-after FAIL "the printed set-up with the jobs removed: exit $arc2: $(out | tail -n 2 | tr '\n' ' ')"
  fi
  show sh -c "tail -20 $WORK/listen.log"
  # The printed rules stay, as the set-up leaves them.
  kill $lp 2>/dev/null
  ip link del os0b 2>/dev/null
}

########################################################################
s_R3() {
  sec "R3 (S0b-3, short): what kills containers, and what is needed after"
  local u ev; u=$(ruid)
  for ev in "systemctl daemon-reexec" "systemctl --user -M $RT@ daemon-reexec" "systemctl restart user@$u.service"; do
    pm rm -f s0b-r3 >/dev/null 2>&1
    pm run -d --name s0b-r3 --network=none "$ALPINE_TAG" sleep 600 >/dev/null 2>&1
    local p0; p0=$(cpid s0b-r3)
    show sh -c "$ev"
    sleep 3
    local alive; alive=$( [ -n "$p0" ] && kill -0 "$p0" 2>/dev/null && echo alive || echo dead)
    [ -S "/run/user/$u/bus" ] || systemctl start "user@$u.service"
    sleep 2
    show pm rm -f s0b-r3
    local rmres; rmres=$(one 150)
    res "R3[$ev]" INFO "container $alive; delete with force without system migrate: $rmres"
    if echo "$rmres" | grep -q 'system migrate'; then
      # The recovery as the design writes it: as the runtime user, under
      # the service manager, with no terminal.
      # As the Hub prints it (C98).
      local rec; rec=$(printed recover --print)
      echo "  | printed: $rec"
      show sh -c "$rec"
      local mres; mres="exit $? $(one 100)"
      show pm rm -f s0b-r3
      res R3-recover INFO "systemd-run --uid --pipe --wait (no terminal) podman system migrate: $mres; then delete with force: $(one 120)"
    fi
    rt_up
  done
}

########################################################################
s_ZU() {
  sec "ZU: the set-up undone, by the printed undo"
  # The experiments' own containers; and one of the Hub's, by its label,
  # for the undo to remove.
  pm rm -a -f >/dev/null 2>&1
  pm create --name s0b-hub-left --label openseat.hub=s0b "$ALPINE_TAG" true >/dev/null 2>&1
  printed setup --print --undo > "$WORK/undo.sh"
  H=200 show cat "$WORK/undo.sh"
  T=600 H=40 show bash "$WORK/undo.sh"
  local rc1=$?
  T=600 H=40 show bash "$WORK/undo.sh"
  local rc2=$?
  if [ "$rc1" = 0 ] && [ "$rc2" = 0 ]; then
    res ZU2 PASS "the printed undo ran, and ran again, with exit 0: $(one 300)"
  else
    res ZU2 FAIL "the printed undo: exit $rc1, then $rc2: $(one 300)"
  fi
  # What the experiments left in the Hub's tree, which is not the set-up's.
  rm -f /var/lib/openseat/logs/instances/*.log
  snapshot > "$WORK/undone"
  if diff "$WORK/before" "$WORK/undone" > "$WORK/zudiff"; then
    res ZU1 PASS "after the undo every path the package and the helper make is as before the set-up"
  else
    res ZU1 FAIL "differs: $(tr '\n' ' ' < "$WORK/zudiff" | cut -c1-300)"
  fi
  local left
  left=$(ls -d "$P" "$R" "$SOCKDIR" /etc/tmpfiles.d/openseat-podman.conf /etc/openseat/podman-setup \
    "/etc/systemd/system/user@$(ruid).service.d" "/var/lib/$RT/.config/systemd/user/podman.socket.d" \
    "/var/lib/$RT/.config/systemd/user/podman.service.d" /etc/openseat/podman-containers.conf \
    /etc/openseat/podman-mounts.conf "/etc/systemd/system/user-$(ruid).slice.d" \
    "/etc/systemd/system/run-openseat\x2dctr.mount" "/var/lib/$RT/.config/systemd/user/sockets.target.wants/podman.socket" \
    2>/dev/null | tr '\n' ' ')
  mountpoint -q "$R" && left="$left $R (still mounted)"
  grep -qx "$RT" /etc/cron.deny 2>/dev/null && left="$left $RT in /etc/cron.deny"
  grep -qx "$RT" /etc/at.deny 2>/dev/null && left="$left $RT in /etc/at.deny"
  if [ -z "$left" ] && [ "$(loginctl show-user "$RT" -p Linger --value 2>/dev/null || echo no)" != yes ]; then
    res ZU3 PASS "nothing the set-up made is left; lingering is off; the user is left: $(id "$RT" 2>&1)"
  else
    res ZU3 FAIL "left: $left; linger: $(loginctl show-user "$RT" -p Linger --value 2>&1)"
  fi
}

########################################################################
cleanup() {
  sec "cleanup"
  pm rm -a -f >/dev/null 2>&1
  usys stop podman.socket podman.service >/dev/null 2>&1
  loginctl disable-linger "$RT" >/dev/null 2>&1
  ip link del os0b 2>/dev/null
  pkill -u "$HUB" -f 'userve.py|proxy.py' 2>/dev/null
  [ -x "$HUBBIN" ] && printed setup --print --undo > "$WORK/undo-cleanup.sh" 2>/dev/null && bash "$WORK/undo-cleanup.sh" >/dev/null 2>&1
  rm -rf "$WORK" /usr/lib/os-s0b
}

LOGF=/tmp/os-s0b-results.log
exec > >(tee "$LOGF") 2>&1
sections=("$@")
[ ${#sections[@]} -gt 0 ] || sections=(V U Z A CF RQ F8 S8 IMG B1 UNS OOM LOG LIV N6 R3 ZU)
for s in "${sections[@]}"; do
  "s_$s"
done
# OS_S0B_KEEP=1 leaves the set-up in place for a caller that goes on with
# it (tests/research/podman-43f.sh): only the work directory goes.
if [ "${OS_S0B_KEEP:-0}" = 1 ]; then
  rm -rf "$WORK"
else
  cleanup
fi
echo
echo "================ results ================"
grep -a '^S0R|' "$LOGF"
exit 0
