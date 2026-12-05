#!/usr/bin/env bash
# Research for stage 4, Step 0: what rootless Podman under a system user of
# its own gives on this host. Not a test of the Hub: nothing of the Hub is
# built or run. Every experiment prints its commands and their output, and
# one result line of the form
#
#   S0R|<arch>|<experiment>|<verdict>|<what was observed>
#
# where verdict is PASS or FAIL against the draft's pass condition, or INFO
# for a measurement. Read the results back with: grep '^S0R|' <log>.
#
# Run as root on a disposable, normally booted host with systemd and
# cgroup v2 (a CI runner). It creates users, changes /etc/subuid, enables
# lingering and may install packages. Never run it on a machine you keep.
#
#   sudo tests/research/podman-step0.sh [SECTION...]
#
# Sections: V U A L I F S N H G T O K Q P AA E8 (default: all, in order).

set -u
export LC_ALL=C

if [ "$(id -u)" != 0 ]; then
  echo "run as root" >&2
  exit 2
fi

ARCH=$(uname -m)
HUB=openseat
RT=openseat-runtime
OTHER=os-other
SUB_START=1000000
SUB_COUNT=65536
BASE=/srv/os-s0
RUN=/run/os-s0
SOCKDIR=/run/openseat-podman
WORK=$(mktemp -d /tmp/os-s0.XXXXXX)
chmod 755 "$WORK"
ALPINE_TAG=docker.io/library/alpine:3.20
PYTHON_TAG=docker.io/library/python:3.13-alpine
GLIBC_TAG=docker.io/library/busybox:1.37-glibc
API=v4.0.0

res() { echo "S0R|$ARCH|$1|$2|$3"; }
sec() { echo; echo "================ $* ================"; }
# Prints a command and its output, indented, at most $H lines.
show() {
  echo "+ $*"
  # Through bash, so that the helper functions below can be run with a
  # time limit too.
  timeout "${T:-90}" bash -c '"$@"' _ "$@" > "$WORK/out" 2>&1
  local rc=$?
  sed -n "1,${H:-40}p" "$WORK/out" | sed 's/^/  | /'
  echo "  = exit $rc"
  return $rc
}
out() { cat "$WORK/out"; }

ruid() { id -u "$RT"; }
# As the runtime user, with its user manager's runtime directory and bus.
# A clean environment each time: a CI runner's own variables (HOME,
# XDG_*) survive sudo and would send Podman to the runner's files.
CLEAN_PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
asrt() {
  local u
  u=$(ruid)
  (cd / && sudo -u "$RT" env -i PATH="$CLEAN_PATH" HOME="/var/lib/$RT" USER="$RT" LOGNAME="$RT" \
    XDG_RUNTIME_DIR="/run/user/$u" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$u/bus" "$@")
}
# OS_S0_PODMAN_ARGS: global options for a host that needs them (for
# example `--runtime runc --cgroup-manager cgroupfs` without systemd).
# shellcheck disable=SC2086
pm() { asrt podman ${OS_S0_PODMAN_ARGS:-} "$@"; }
ashub() { (cd / && sudo -u "$HUB" env -i PATH="$CLEAN_PATH" HOME=/ "$@"); }
asother() { (cd / && sudo -u "$OTHER" env -i PATH="$CLEAN_PATH" HOME="/home/$OTHER" "$@"); }
ms() { date +%s%3N; }
hostuid() { ps -o uid= -p "$1" 2>/dev/null | tr -d ' '; }
cpid() { pm inspect -f '{{.State.Pid}}' "$1" 2>/dev/null; }
usys() { env -i PATH="$CLEAN_PATH" systemctl --user -M "$RT@" "$@"; }
# After the user manager restarted, Podman's pause process is gone and
# Podman refuses to work until told so.
migrate() { pm system migrate >/dev/null 2>&1; }
# Brings the runtime user's manager back after a restart, and says
# whether its runtime directory had to be made again.
rt_up() {
  local u i was
  u=$(ruid)
  was=$([ -d "/run/user/$u" ] && echo present || echo gone)
  systemctl start "user-runtime-dir@$u.service" "user@$u.service" >/dev/null 2>&1
  for i in $(seq 1 30); do [ -S "/run/user/$u/bus" ] && break; sleep 1; done
  echo "  | runtime directory after the restart: $was; user manager: $(systemctl is-active user@$u.service)"
  migrate
}
# Statistics of a list of numbers: min median p90 max.
stats() { sort -n | awk '{a[NR]=$1} END {if (NR==0) {print "none"; exit}
  printf "n=%d min=%d median=%d p90=%d max=%d", NR, a[1], a[int((NR+1)/2)], a[int(NR*0.9+0.5)], a[NR]}'; }

export RT HUB OTHER CLEAN_PATH
export -f ruid asrt pm ashub asother usys
# A small Python program for probing addresses from inside a container.
cat > "$WORK/probe.py" <<'EOF'
import socket, sys
for t in sys.argv[1:]:
    name, _, rest = t.partition("=")
    try:
        if rest.startswith("@") or rest.startswith("/"):
            s = socket.socket(socket.AF_UNIX)
            s.settimeout(3)
            s.connect("\0" + rest[1:] if rest.startswith("@") else rest)
        else:
            host, port = rest.rsplit(":", 1)
            if not host:
                print(f"{name} SKIPPED no address")
                continue
            s = socket.create_connection((host, int(port)), timeout=3)
        print(f"{name} REACHED")
        s.close()
    except Exception as e:
        print(f"{name} REFUSED {type(e).__name__}: {e}")
EOF
chmod 644 "$WORK/probe.py"

########################################################################
s_V() {
  sec "V: versions and the host"
  show sh -c 'grep PRETTY_NAME /etc/os-release; uname -srm; systemctl --version | head -1'
  if ! command -v podman >/dev/null; then
    res V0 INFO "podman not preinstalled on this runner image; installing from the distribution"
  else
    res V0 INFO "podman preinstalled: $(podman --version)"
  fi
  T=600 H=5 show sh -c 'DEBIAN_FRONTEND=noninteractive apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends podman uidmap slirp4netns passt crun systemd-container jq dbus-user-session gcc libc6-dev >/dev/null; echo installed'
  local p
  for p in fuse-overlayfs catatonit netavark aardvark-dns file acl; do
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends "$p" >/dev/null 2>&1 || echo "  | optional package $p not installed"
  done
  show sh -c "dpkg-query -W -f='\${Package} \${Version}\n' podman crun runc conmon passt slirp4netns netavark containernetworking-plugins golang-github-containers-common uidmap systemd apparmor 2>/dev/null"
  res V1 INFO "packages: $(dpkg-query -W -f='${Package}=${Version} ' podman crun conmon passt slirp4netns netavark uidmap systemd 2>/dev/null)"
  show sh -c 'stat -fc %T /sys/fs/cgroup; cat /sys/fs/cgroup/cgroup.controllers; cat /sys/fs/cgroup/cgroup.subtree_control'
  res V2 INFO "cgroup fs: $(stat -fc %T /sys/fs/cgroup); root controllers: $(cat /sys/fs/cgroup/cgroup.controllers)"
  show sh -c 'ls /usr/lib/systemd/user-generators/ /usr/lib/systemd/system-generators/ 2>/dev/null | grep -i podman; ls /usr/libexec/podman/ 2>/dev/null'
  show sh -c 'sysctl kernel.apparmor_restrict_unprivileged_userns kernel.apparmor_restrict_unprivileged_unconfined user.max_user_namespaces kernel.unprivileged_userns_clone 2>&1'
  res V3 INFO "sysctl: $(sysctl -n kernel.apparmor_restrict_unprivileged_userns 2>/dev/null | sed 's/^/apparmor_restrict_unprivileged_userns=/') max_user_namespaces=$(sysctl -n user.max_user_namespaces)"
}

########################################################################
s_U() {
  sec "U: the users, subordinate ids, lingering, delegation"
  getent passwd "$HUB" >/dev/null || useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin "$HUB"
  getent passwd "$OTHER" >/dev/null || useradd --create-home --shell /bin/bash "$OTHER"
  if ! getent passwd "$RT" >/dev/null; then
    show useradd --system --create-home --home-dir /var/lib/$RT --shell /usr/sbin/nologin "$RT"
  fi
  if grep -q "^$RT:" /etc/subuid; then
    res U1 INFO "useradd --system gave $RT subordinate ids by itself: $(grep "^$RT:" /etc/subuid)"
  else
    res U1 INFO "useradd --system gave $RT no subordinate ids (they must be added by the set-up script)"
    show usermod --add-subuids "$SUB_START-$((SUB_START + SUB_COUNT - 1))" --add-subgids "$SUB_START-$((SUB_START + SUB_COUNT - 1))" "$RT"
  fi
  show sh -c "grep -H . /etc/subuid /etc/subgid; id $HUB; id $RT; id $OTHER"
  # A user manager reads /etc/environment through PAM. A CI runner's sets
  # XDG_* variables to the runner's own directories, which every user
  # manager would then pass on to Podman.
  show sh -c "grep -nE '^(XDG_|HOME=|DBUS_)' /etc/environment || echo none"
  res U0 INFO "XDG_/HOME/DBUS_ entries in /etc/environment: $(out | tr '\n' ' ' | cut -c1-200); removed for the experiments"
  sed -i -E '/^(XDG_|DBUS_)/d' /etc/environment
  show loginctl enable-linger "$RT"
  local u i
  u=$(ruid)
  for i in $(seq 1 30); do [ -S "/run/user/$u/bus" ] && break; sleep 1; done
  show sh -c "systemctl is-active user@$u.service; ls -ld /run/user/$u; systemctl show user@$u.service -p Delegate -p DelegateControllers"
  local cg=/sys/fs/cgroup/user.slice/user-$u.slice/user@$u.service
  show sh -c "cat $cg/cgroup.controllers; echo subtree: \$(cat $cg/cgroup.subtree_control)"
  if [ -S "/run/user/$u/bus" ]; then
    res U2 PASS "lingering started user@$u.service with its bus, without a login; delegated controllers: $(cat $cg/cgroup.controllers 2>/dev/null)"
  else
    res U2 FAIL "no user manager bus for $RT after enable-linger"
  fi
  pm info --format json > "$WORK/info.json" 2>"$WORK/info.err"
  T=30 show sh -c "jq -c '{version:.version.Version, rootless:.host.security.rootless, cgroups:.host.cgroupVersion, manager:.host.cgroupManager, controllers:.host.cgroupControllers, runtime:.host.ociRuntime.name, runtime_version:.host.ociRuntime.version, net:.host.networkBackend, rootless_net:.host.rootlessNetworkCmd, driver:.store.graphDriverName, apparmor:.host.security.apparmorEnabled, seccomp:.host.security.seccompEnabled, selinux:.host.security.selinuxEnabled, slirp:.host.slirp4netns.version, pasta:.host.pasta.version, runroot:.store.runRoot, graphroot:.store.graphRoot}' $WORK/info.json; cat $WORK/info.err"
  res U3 INFO "podman info as $RT: $(out | grep '^{' | tail -1)"
  T=300 H=3 show pm pull -q "$ALPINE_TAG"
  T=300 H=3 show pm pull -q "$PYTHON_TAG"
  T=300 H=3 show pm pull -q "$GLIBC_TAG"
  show pm images --digests
  mkdir -p "$BASE" "$RUN"
}

########################################################################
s_A() {
  sec "A: how the Hub's user can ask for containers"
  local u
  u=$(ruid)
  show sudo -u "$RT" -H sh -c 'cd /; podman info --format "rootless={{.Host.Security.Rootless}} manager={{.Host.CgroupManager}} runroot={{.Store.RunRoot}}"; podman run --rm --network=none --memory=64m '"$ALPINE_TAG"' cat /proc/self/cgroup'
  res A1 INFO "sudo -u $RT with the caller's environment: exit $?; $(out | tr '\n' ' ' | cut -c1-300)"
  show sudo -u "$RT" env -i PATH="$CLEAN_PATH" HOME="/var/lib/$RT" sh -c "cd /; podman info --format 'manager={{.Host.CgroupManager}} runroot={{.Store.RunRoot}}'; podman run --rm --network=none --memory=64m $ALPINE_TAG cat /sys/fs/cgroup/memory.max"
  res A1b INFO "sudo -u $RT with HOME only, no XDG_RUNTIME_DIR and no bus: exit $?; $(out | tr '\n' ' ' | cut -c1-300)"
  show systemd-run --quiet --wait --pipe --uid="$RT" -p "Environment=XDG_RUNTIME_DIR=/run/user/$u" -p "Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$u/bus" -p WorkingDirectory=/ podman run --rm --network=none "$ALPINE_TAG" cat /proc/self/cgroup
  res A2 INFO "systemd-run --uid (a system unit as $RT) running podman: exit $?: $(out | tr '\n' ' ' | cut -c1-300)"
  # Whether a container outlives the transient unit that started it.
  pm rm -f s0a2 s0a3 s0a4 >/dev/null 2>&1
  show systemd-run --quiet --wait --uid="$RT" -p "Environment=XDG_RUNTIME_DIR=/run/user/$u" -p "Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$u/bus" -p WorkingDirectory=/ podman run -d --name s0a2 --network=none --memory=64m "$ALPINE_TAG" sleep 60
  local a2rc=$?
  sleep 2
  local p2
  p2=$(cpid s0a2)
  res A2b INFO "podman run -d from systemd-run --uid: unit exit $a2rc; after the unit ended the container is $(pm inspect -f '{{.State.Status}}' s0a2 2>&1); its process: ${p2:-none} in cgroup $(cat /proc/"${p2:-0}"/cgroup 2>/dev/null); memory.max there: $(cat /sys/fs/cgroup$(sed 's/^0:://' /proc/"${p2:-0}"/cgroup 2>/dev/null)/memory.max 2>/dev/null)"
  show env -i PATH="$CLEAN_PATH" machinectl shell -q "$RT@" /usr/bin/podman run -d --name s0a3 --network=none "$ALPINE_TAG" sleep 60
  local mrc=$?
  sleep 2
  res A3 INFO "machinectl shell from root: exit $mrc; container: $(pm inspect -f '{{.State.Status}}' s0a3 2>&1 | head -1); cgroup: $(cat /proc/"$(cpid s0a3 || echo 0)"/cgroup 2>/dev/null)"
  show env -i PATH="$CLEAN_PATH" systemd-run --user -M "$RT@" --quiet --wait -p WorkingDirectory=/ /usr/bin/podman run -d --name s0a4 --network=none "$ALPINE_TAG" sleep 60
  local src=$?
  sleep 2
  res A4 INFO "systemd-run --user -M $RT@ from root: exit $src; container: $(pm inspect -f '{{.State.Status}}' s0a4 2>&1 | head -1); cgroup: $(cat /proc/"$(cpid s0a4 || echo 0)"/cgroup 2>/dev/null)"
  show sh -c "journalctl --no-pager -q _UID=$u --since '-1min' | tail -15"
  pm rm -f -t 0 s0a2 s0a3 s0a4 >/dev/null 2>&1
  show ashub systemd-run --no-ask-password --quiet --wait --uid="$RT" /usr/bin/true
  res A5 INFO "systemd-run --uid from the Hub's unprivileged user: $(out | tr '\n' ' ' | cut -c1-200)"
  show ashub machinectl --no-ask-password shell "$RT@" /usr/bin/true
  res A6 INFO "machinectl shell from the Hub's unprivileged user: $(out | tr '\n' ' ' | cut -c1-200)"

  # The REST socket of the runtime user, moved to a directory that root
  # makes for it, entered by the Hub's group.
  install -d -m 0750 -o "$RT" -g "$HUB" "$SOCKDIR"
  local dropdir=/var/lib/$RT/.config/systemd/user/podman.socket.d
  install -d -o "$RT" -g "$RT" /var/lib/$RT/.config /var/lib/$RT/.config/systemd /var/lib/$RT/.config/systemd/user "$dropdir"
  # Variant 1: the socket's group set to the Hub's group, of which the
  # runtime user is not a member.
  printf '[Socket]\nListenStream=\nListenStream=%s/podman.sock\nSocketMode=0660\nSocketGroup=%s\n' "$SOCKDIR" "$HUB" > "$dropdir/openseat.conf"
  chown "$RT:$RT" "$dropdir/openseat.conf"
  show usys daemon-reload
  show usys restart podman.socket
  show sh -c "systemctl --user -M $RT@ status podman.socket --no-pager 2>&1 | tail -8; ls -l $SOCKDIR"
  res A7 INFO "podman.socket with SocketGroup=$HUB (runtime user not a member): active=$(usys is-active podman.socket 2>&1); $(ls -l $SOCKDIR | tail -n +2 | tr '\n' ' ')"
  # Variant 2: mode 0666, the directory is what keeps others out.
  printf '[Socket]\nListenStream=\nListenStream=%s/podman.sock\nSocketMode=0666\n' "$SOCKDIR" > "$dropdir/openseat.conf"
  show usys daemon-reload
  show usys stop podman.socket podman.service
  rm -f "$SOCKDIR/podman.sock"
  show usys enable --now podman.socket
  show ls -la "$SOCKDIR"
  show ashub curl -sS -i --unix-socket "$SOCKDIR/podman.sock" "http://d/$API/libpod/_ping"
  if ! out | grep -q '^OK'; then
    show sh -c "journalctl --no-pager -q _UID=$u --since '-2min' | grep -iE 'podman|socket' | tail -25"
    res A8a INFO "socket-activated podman.service at $SOCKDIR failed: $(out | grep -iE 'error|fail' | head -3 | tr '\n' ' ' | cut -c1-300)"
    # Variant 3: a service of its own, without socket activation.
    usys disable --now podman.socket >/dev/null 2>&1
    usys stop podman.service >/dev/null 2>&1
    rm -f "$SOCKDIR/podman.sock"
    printf '[Unit]\nDescription=Podman API for the Hub\n\n[Service]\nType=exec\nKillMode=process\nDelegate=true\nExecStart=/usr/bin/podman system service --time=0 unix://%s/podman.sock\nExecStartPost=/bin/sh -c "for i in $(seq 1 100); do [ -S %s/podman.sock ] && chmod 0666 %s/podman.sock && exit 0; sleep 0.1; done; exit 1"\n\n[Install]\nWantedBy=default.target\n' "$SOCKDIR" "$SOCKDIR" "$SOCKDIR" > "/var/lib/$RT/.config/systemd/user/s0-podman.service"
    chown "$RT:$RT" "/var/lib/$RT/.config/systemd/user/s0-podman.service"
    show usys daemon-reload
    show usys enable --now s0-podman.service
    sleep 2
    show ashub curl -sS -i --unix-socket "$SOCKDIR/podman.sock" "http://d/$API/libpod/_ping"
    res A8b INFO "variant 3, a user service running podman system service on $SOCKDIR: $(out | head -1 | tr -d '\r')"
  fi
  if out | grep -q '^OK'; then
    res A8 PASS "the Hub's user reaches the runtime's REST socket through a directory of group $HUB, socket mode 0666; $(out | grep -i 'Libpod-API-Version' | tr -d '\r')"
  else
    res A8 FAIL "the Hub's user cannot reach the REST socket: $(out | tr '\n' ' ' | cut -c1-200)"
  fi
  show asother curl -sS --unix-socket "$SOCKDIR/podman.sock" "http://d/$API/libpod/_ping"
  if out | grep -q '^OK'; then res A9 FAIL "a third local user reaches the REST socket"; else res A9 PASS "a third local user cannot reach the REST socket: $(out | head -1)"; fi
  cat > "$WORK/peer.py" <<'EOF'
import socket, struct, sys
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
pid, uid, gid = struct.unpack("3i", s.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
print(f"pid={pid} uid={uid} gid={gid}")
EOF
  chmod 644 "$WORK/peer.py"
  show ashub python3 "$WORK/peer.py" "$SOCKDIR/podman.sock"
  res A10 INFO "SO_PEERCRED of the REST socket seen by the Hub's user: $(out | head -1) (runtime uid $(ruid)); process: $(ps -o comm= -p "$(out | sed -n 's/pid=\([0-9]*\).*/\1/p')" 2>/dev/null)"
}

########################################################################
s_L() {
  sec "L: limits in rootless containers (C-E9)"
  local u cg
  u=$(ruid)
  show pm run --rm --network=none "$ALPINE_TAG" sh -c 'cat /proc/self/cgroup; cat /sys/fs/cgroup/cgroup.controllers'
  res L0 INFO "controllers inside a rootless container: $(out | tail -1)"
  limits_round "default delegation"
  # Without the delegation of memory and cpu: what the set-up's step adds.
  mkdir -p "/etc/systemd/system/user@$u.service.d"
  printf '[Service]\nDelegate=\nDelegate=pids\n' > "/etc/systemd/system/user@$u.service.d/s0.conf"
  systemctl daemon-reload
  show systemctl restart "user@$u.service"
  sleep 3
  rt_up
  show cat "/sys/fs/cgroup/user.slice/user-$u.slice/user@$u.service/cgroup.controllers"
  limits_round "delegation reduced to pids"
  rm -f "/etc/systemd/system/user@$u.service.d/s0.conf"
  systemctl daemon-reload
  show systemctl restart "user@$u.service"
  sleep 3
  rt_up
  # cgroupfs manager under the user manager.
  usys start podman.socket >/dev/null 2>&1
  show pm --cgroup-manager=cgroupfs run --rm --network=none --memory=64m --memory-swap=64m "$ALPINE_TAG" sh -c 'cat /proc/self/cgroup; cat /sys/fs/cgroup/memory.max'
  res L9 INFO "--cgroup-manager=cgroupfs as $RT with memory 64m: exit $?: $(out | tr '\n' ' ' | cut -c1-250)"
}

limits_round() {
  local label=$1
  pm rm -f s0l1 >/dev/null 2>&1
  show pm run --name s0l1 --network=none --memory=64m --memory-swap=64m "$ALPINE_TAG" sh -c 'cat /sys/fs/cgroup/memory.max; head -c 400m /dev/zero | tail > /dev/null; echo survived-allocation'
  local rc=$?
  local oom
  oom=$(pm inspect -f 'OOMKilled={{.State.OOMKilled}} ExitCode={{.State.ExitCode}}' s0l1 2>&1)
  pm rm -f s0l1 >/dev/null 2>&1
  if out | grep -q survived-allocation && ! out | grep -q Killed; then
    res "L1[$label]" FAIL "memory: 400 MiB allocated under a 64 MiB limit; run exit $rc; $oom; $(out | head -3 | tr '\n' ' ')"
  else
    res "L1[$label]" PASS "memory: allocation beyond 64 MiB killed; run exit $rc; $oom; $(out | grep -iv '^survived' | head -3 | tr '\n' ' ')"
  fi
  # The shell in the container dies when a fork is refused, so the count is
  # read on the host from the container's cgroup.
  pm rm -f s0l2 >/dev/null 2>&1
  pm run -d --name s0l2 --network=none --pids-limit=32 "$ALPINE_TAG" sleep 300 >/dev/null 2>&1
  local cg
  cg=/sys/fs/cgroup$(pm inspect -f '{{.State.CgroupPath}}' s0l2 2>/dev/null)
  show pm exec s0l2 sh -c 'i=0; while [ $i -lt 100 ]; do sleep 120 & i=$((i+1)); done; echo started-all'
  local procs events
  procs=$(cat "$cg/pids.current" 2>/dev/null); events=$(cat "$cg/pids.events" 2>/dev/null | tr '\n' ' ')
  if [ -n "$procs" ] && [ "$procs" -le 32 ] && ! out | grep -q started-all; then
    res "L2[$label]" PASS "pids: 100 forks under a limit of 32: pids.current=$procs, pids.events: $events; exec exit/out: $(out | tail -2 | tr '\n' ' ')"
  else
    res "L2[$label]" FAIL "pids: 100 forks under a limit of 32: pids.current=${procs:-?} (cgroup ${cg##*/}), pids.events: $events; $(out | tail -2 | tr '\n' ' ')"
  fi
  pm rm -f -t 0 s0l2 >/dev/null 2>&1
  pm run -d --name s0l3 --network=none --pids-limit=64 "$ALPINE_TAG" sleep 300 >/dev/null 2>&1
  cg=/sys/fs/cgroup$(pm inspect -f '{{.State.CgroupPath}}' s0l3 2>/dev/null)
  asrt timeout 10 podman exec s0l3 sh -c 'f() { f | f & }; f' >/dev/null 2>&1
  sleep 2
  local hostok=no
  asrt true && hostok=yes
  res "L3[$label]" INFO "fork bomb under pids 64: pids.current=$(cat "$cg/pids.current" 2>/dev/null) pids.events: $(cat "$cg/pids.events" 2>/dev/null | tr '\n' ' '); the runtime user can still start a process: $hostok"
  local t0=$(date +%s%N)
  pm rm -f -t 0 s0l3 >/dev/null 2>&1
  res "L3b[$label]" INFO "removing the fork-bombed container took $(( ($(date +%s%N)-t0)/1000000 )) ms; left: $(pm ps -a --filter name=s0l3 -q | wc -l)"
  show pm run --rm --network=none --cpus=0.5 "$ALPINE_TAG" sh -c 'cat /sys/fs/cgroup/cpu.max; a=$(sed -n "s/usage_usec //p" /sys/fs/cgroup/cpu.stat); timeout 4 sh -c "while :; do :; done"; b=$(sed -n "s/usage_usec //p" /sys/fs/cgroup/cpu.stat); echo used_usec=$((b-a))'
  local used
  used=$(out | sed -n 's/^used_usec=//p')
  if [ -n "$used" ] && [ "$used" -lt 2600000 ]; then
    res "L4[$label]" PASS "cpu: a busy loop of 4 s under --cpus=0.5 used ${used} us; $(out | head -1)"
  else
    res "L4[$label]" FAIL "cpu: a busy loop of 4 s under --cpus=0.5 used ${used:-?} us; $(out | head -2 | tr '\n' ' ')"
  fi
}

########################################################################
s_I() {
  sec "I: identities (C-E2, H2)"
  local hub_uid rt_uid a b
  hub_uid=$(id -u "$HUB"); rt_uid=$(ruid)
  pm rm -f s0i1 s0i2 >/dev/null 2>&1
  show pm run -d --name s0i1 --network=none --user 10001:10001 "$ALPINE_TAG" sleep 60
  show pm run -d --name s0i2 --network=none --user 10002:10002 "$ALPINE_TAG" sleep 60
  a=$(hostuid "$(cpid s0i1)"); b=$(hostuid "$(cpid s0i2)")
  show pm exec s0i1 sh -c 'id; cat /proc/self/uid_map'
  if [ -n "$a" ] && [ -n "$b" ] && [ "$a" != "$b" ] && [ "$a" != "$hub_uid" ] && [ "$a" != "$rt_uid" ] && [ "$b" != "$hub_uid" ] && [ "$b" != "$rt_uid" ] && [ "$a" != 0 ]; then
    res I1 PASS "container ids 10001 and 10002 are host ids $a and $b (Hub $hub_uid, runtime $rt_uid)"
  else
    res I1 FAIL "container ids 10001/10002 are host ids ${a:-?}/${b:-?} (Hub $hub_uid, runtime $rt_uid)"
  fi
  pm rm -f s0i1 s0i2 >/dev/null 2>&1
  local mode
  for mode in auto nomap keep-id keep-id:uid=10001,gid=10001; do
    pm rm -f s0im >/dev/null 2>&1
    show pm run -d --name s0im --network=none --userns="$mode" "$ALPINE_TAG" sleep 30
    local rc=$?
    local p0 inner
    p0=$(cpid s0im)
    inner=$(pm exec s0im sh -c 'echo "id=$(id -u) map=$(cat /proc/self/uid_map | tr -s " " | tr "\n" ";")"' 2>&1)
    res "I2[$mode]" INFO "start exit $rc; inside: $inner; host uid of the container's process: $(hostuid "$p0")"
    pm rm -f s0im >/dev/null 2>&1
  done
  pm rm -f s0ia s0ib >/dev/null 2>&1
  pm run -d --name s0ia --network=none --userns=auto "$ALPINE_TAG" sleep 30 >/dev/null 2>&1
  pm run -d --name s0ib --network=none --userns=auto "$ALPINE_TAG" sleep 30 >/dev/null 2>&1
  res I3 INFO "two --userns=auto containers, host uids of their root: $(hostuid "$(cpid s0ia)") and $(hostuid "$(cpid s0ib)")"
  pm rm -f s0ia s0ib >/dev/null 2>&1
}

########################################################################
s_F() {
  sec "F: files, ownership and hand-over (C-E3, H9)"
  local hub_uid rt_uid
  hub_uid=$(id -u "$HUB"); rt_uid=$(ruid)
  # The Hub's tree: entered by the Hub and the runtime's group only.
  install -d -m 0750 -o "$HUB" -g "$RT" "$BASE/hub"
  install -d -m 0755 -o "$HUB" -g "$HUB" "$BASE/hub/bundle"
  echo 'print("bundle")' > "$BASE/hub/bundle/app.py"; chown "$HUB:$HUB" "$BASE/hub/bundle/app.py"; chmod 644 "$BASE/hub/bundle/app.py"
  echo "the Hub's file outside every tree" > "$BASE/hub/victim"; chown "$HUB:$HUB" "$BASE/hub/victim"; chmod 644 "$BASE/hub/victim"
  # Space data and outputs: the runtime's directories, which maintenance
  # containers work in.
  install -d -m 0750 -o "$RT" -g "$HUB" "$BASE/hub/spaces" "$BASE/hub/outputs"
  local M=(pm run --rm --network=none --user 0:0 --cap-drop=all --cap-add=CHOWN,DAC_OVERRIDE,FOWNER,FSETID --security-opt=no-new-privileges)
  show "${M[@]}" -v "$BASE/hub/spaces:$BASE/hub/spaces" "$ALPINE_TAG" sh -c "mkdir $BASE/hub/spaces/sp1 && chown 10001:10001 $BASE/hub/spaces/sp1 && chmod 700 $BASE/hub/spaces/sp1"
  res F1 INFO "maintenance container made a data directory: $(stat -c '%u:%g %a' "$BASE/hub/spaces/sp1" 2>&1)"
  show pm run --rm --network=none --user 10001:10001 -v "$BASE/hub/spaces/sp1:$BASE/hub/spaces/sp1" -v "$BASE/hub/bundle:$BASE/hub/bundle:ro" "$ALPINE_TAG" sh -c "
    umask 077; cd $BASE/hub/spaces/sp1; echo data > f; mkdir d; echo inner > d/g
    ln -s $BASE/hub/victim d/vlink; ln -s /etc/passwd plink
    cat $BASE/hub/bundle/app.py; echo x > $BASE/hub/bundle/w 2>&1 || echo bundle-not-writable; ls -ln"
  res F2 INFO "instance wrote its data; bundle :ro: $(out | grep -c bundle-not-writable) refusal(s); host owner of f: $(stat -c '%u %a' "$BASE/hub/spaces/sp1/f" 2>&1)"
  show ashub cat "$BASE/hub/spaces/sp1/f"
  res F3 INFO "the Hub's user reading a space's file directly: $(out | head -1)"
  show "${M[@]}" -v "$BASE/hub/spaces:$BASE/hub/spaces" "$ALPINE_TAG" sh -c "rm -rf $BASE/hub/spaces/sp1 && echo removed"
  if [ ! -e "$BASE/hub/spaces/sp1" ] && [ "$(cat "$BASE/hub/victim")" = "the Hub's file outside every tree" ]; then
    res F4 PASS "maintenance container removed a tree with links leading outside; their target is untouched"
  else
    res F4 FAIL "removal: tree exists=$( [ -e "$BASE/hub/spaces/sp1" ] && echo yes || echo no ), victim=$(cat "$BASE/hub/victim" 2>&1)"
  fi
  # A run's output, handed over.
  show "${M[@]}" -v "$BASE/hub/outputs:$BASE/hub/outputs" "$ALPINE_TAG" sh -c "mkdir $BASE/hub/outputs/r1 && chown 10001:10001 $BASE/hub/outputs/r1"
  show pm run --rm --network=none --user 10001:10001 -v "$BASE/hub/outputs/r1:$BASE/hub/outputs/r1" "$ALPINE_TAG" sh -c "umask 077; cd $BASE/hub/outputs/r1; mkdir sub; echo result > sub/report.html; echo top > a.txt"
  show "${M[@]}" -v "$BASE/hub/outputs/r1:$BASE/hub/outputs/r1" "$ALPINE_TAG" sh -c "
    cd $BASE/hub/outputs/r1
    bad=\$(find . ! -type f ! -type d | head -1); [ -z \"\$bad\" ] || { echo refused-special \$bad; exit 3; }
    find . -type f -perm /6000 | grep . && exit 4
    find . -type f -links +1 | grep . && exit 5
    chown -R 0:0 . && chmod -R u=rwX,go=rX . && chmod 0555 . && echo handed-over"
  show ls -lnR "$BASE/hub/outputs/r1"
  show ashub cat "$BASE/hub/outputs/r1/sub/report.html"
  if out | grep -q result; then
    res F5 PASS "after hand-over (chown to container root = $rt_uid, a+rX) the Hub's user reads the output"
  else
    res F5 FAIL "the Hub's user cannot read the handed-over output: $(out | head -1)"
  fi
  show ashub rm -f "$BASE/hub/outputs/r1/a.txt"
  res F6 INFO "the Hub's user removing a handed-over file: $(out | head -1 | cut -c1-120) (exit in log)"
  # Hostile output: a link, a fifo, a hard link, a set-user-id file.
  show "${M[@]}" -v "$BASE/hub/outputs:$BASE/hub/outputs" "$ALPINE_TAG" sh -c "mkdir $BASE/hub/outputs/r2 && chown 10001:10001 $BASE/hub/outputs/r2"
  show pm run --rm --network=none --user 10001:10001 -v "$BASE/hub/outputs/r2:$BASE/hub/outputs/r2" "$ALPINE_TAG" sh -c "cd $BASE/hub/outputs/r2; echo x > f; ln f hard; chmod 4755 f; ln -s $BASE/hub/victim lnk; mkfifo p; ls -l"
  show "${M[@]}" -v "$BASE/hub/outputs/r2:$BASE/hub/outputs/r2" "$ALPINE_TAG" sh -c "cd $BASE/hub/outputs/r2; find . ! -type f ! -type d; find . -type f -perm /6000; find . -type f -links +1"
  res F7 INFO "the checks see in a hostile output: $(out | grep -v '^+' | tr '\n' ' ' | cut -c1-200)"
  # :U and idmap.
  install -d -m 0750 -o "$RT" -g "$HUB" "$BASE/hub/u1" "$BASE/hub/idm"
  show pm run --rm --network=none --user 10001:10001 -v "$BASE/hub/u1:/u1:U" "$ALPINE_TAG" sh -c 'touch /u1/f; ls -ln /u1'
  res F8 INFO ":U chowned the host directory to $(stat -c '%u:%g' "$BASE/hub/u1" 2>&1); file $(stat -c '%u' "$BASE/hub/u1/f" 2>&1)"
  show pm run --rm --network=none --user 10001:10001 --mount "type=bind,src=$BASE/hub/idm,dst=/idm,idmap" "$ALPINE_TAG" sh -c 'touch /idm/f && ls -ln /idm'
  res F9 INFO "idmap bind mount rootless: exit $?; $(out | tr '\n' ' ' | cut -c1-200); host owner of the file: $(stat -c '%u' "$BASE/hub/idm/f" 2>&1)"
}

########################################################################
s_S() {
  sec "S: an instance's Unix socket (C-E1) and the Hub's socket (stage 2b)"
  local hub_uid rt_uid
  hub_uid=$(id -u "$HUB"); rt_uid=$(ruid)
  install -d -m 0750 -o "$HUB" -g "$RT" "$RUN"
  install -d -m 0755 -o "$HUB" -g "$HUB" "$RUN/i"
  install -d -m 0733 -o "$HUB" -g "$HUB" "$RUN/i/a" "$RUN/i/b"
  cat > "$WORK/serve.py" <<'EOF'
import os, socket, sys, time
os.umask(0)
path = sys.argv[1]
s = socket.socket(socket.AF_UNIX)
s.bind(path)
s.listen(8)
s.settimeout(1)
end = time.time() + 60
while time.time() < end:
    try:
        c, _ = s.accept()
    except socket.timeout:
        continue
    c.sendall(b"hello from " + sys.argv[2].encode() + b"\n")
    c.close()
EOF
  cat > "$WORK/client.py" <<'EOF'
import socket, sys
try:
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(3)
    s.connect(sys.argv[1])
    print("CONNECTED", s.recv(100).decode().strip())
except Exception as e:
    print("REFUSED", type(e).__name__, e)
EOF
  chmod 644 "$WORK/serve.py" "$WORK/client.py"
  pm rm -f s0sa s0sb >/dev/null 2>&1
  show pm run -d --name s0sa --network=none --user 10001:10001 -v "$RUN/i/a:$RUN/i/a" -v "$WORK:$WORK:ro" "$PYTHON_TAG" python3 "$WORK/serve.py" "$RUN/i/a/s" a
  sleep 3
  show ls -ln "$RUN/i/a"
  show ashub python3 "$WORK/client.py" "$RUN/i/a/s"
  if out | grep -q CONNECTED; then res S1 PASS "the Hub's user connects to a socket a container (space id 10001) made: $(out|head -1)"; else res S1 FAIL "Hub cannot connect: $(out|head -1)"; fi
  show asother python3 "$WORK/client.py" "$RUN/i/a/s"
  if out | grep -q CONNECTED; then res S2 FAIL "a third local user connects"; else res S2 PASS "a third local user cannot connect: $(out|head -1)"; fi
  show asrt python3 "$WORK/client.py" "$RUN/i/a/s"
  res S3 INFO "the runtime user itself on the host: $(out|head -1)"
  show pm run --rm --name s0sb --network=none --user 10002:10002 -v "$RUN/i/b:$RUN/i/b" -v "$WORK:$WORK:ro" "$PYTHON_TAG" python3 "$WORK/client.py" "$RUN/i/a/s"
  if out | grep -q CONNECTED; then res S4 FAIL "a container of another space connects"; else res S4 PASS "a container of another space cannot connect: $(out | grep -v '^$' | tail -1)"; fi
  # The other direction: the Hub listens in the instance's directory and
  # reads who connects.
  cat > "$WORK/hubsock.py" <<'EOF'
import os, socket, struct, sys
os.umask(0)
s = socket.socket(socket.AF_UNIX)
s.bind(sys.argv[1])
s.listen(1)
s.settimeout(30)
c, _ = s.accept()
pid, uid, gid = struct.unpack("3i", c.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
print(f"peer uid={uid} gid={gid}")
c.sendall(b"hub\n")
EOF
  chmod 644 "$WORK/hubsock.py"
  ashub python3 "$WORK/hubsock.py" "$RUN/i/a/hub.sock" > "$WORK/hubsock.out" 2>&1 &
  local hp=$!
  sleep 1
  show pm exec s0sa python3 "$WORK/client.py" "$RUN/i/a/hub.sock"
  wait $hp
  res S5 INFO "a container connected to a socket the Hub holds: $(out | head -1); the Hub saw $(cat "$WORK/hubsock.out")"
  pm rm -f s0sa >/dev/null 2>&1
}

########################################################################
s_N() {
  sec "N: networks (C-E5, H6)"
  local lan gw
  lan=$(ip -4 -o addr show dev "$(ip -4 route show default | awk '{print $5; exit}')" | awk '{sub("/.*","",$4); print $4; exit}')
  python3 -m http.server 18080 --bind 0.0.0.0 >/dev/null 2>&1 & local p1=$!
  python3 -m http.server 18081 --bind 127.0.0.1 >/dev/null 2>&1 & local p2=$!
  python3 -c '
import socket, time
s = socket.socket(socket.AF_UNIX); s.bind("\0os-s0-abs"); s.listen(4); s.settimeout(1)
end = time.time() + 400
while time.time() < end:
    try:
        c, _ = s.accept(); c.close()
    except socket.timeout:
        pass' & local p3=$!
  sleep 1
  pm network rm -f s0net s0int >/dev/null 2>&1
  show pm network create s0net
  show pm network create --internal s0int
  local net
  for net in none default slirp4netns "slirp4netns:allow_host_loopback=true" pasta s0net s0int; do
    pm rm -f s0peer >/dev/null 2>&1
    local nopt=()
    [ "$net" = default ] || nopt=(--network="$net")
    local peerip=""
    if [ "$net" = s0net ] || [ "$net" = s0int ]; then
      pm run -d --name s0peer "${nopt[@]}" "$PYTHON_TAG" python3 -m http.server 8080 >/dev/null 2>&1
      sleep 2
      peerip=$(pm inspect -f "{{(index .NetworkSettings.Networks \"$net\").IPAddress}}" s0peer 2>/dev/null)
    fi
    local t0 t1
    t0=$(ms)
    show pm run --rm "${nopt[@]}" -v "$WORK:$WORK:ro" "$PYTHON_TAG" sh -c "
      ip -o -4 addr 2>/dev/null | awk '{print \"if\", \$2, \$4}' || cat /proc/net/dev
      gw=\$(ip route 2>/dev/null | awk '/default/ {print \$3}')
      echo gateway=\$gw
      python3 $WORK/probe.py outside=1.1.1.1:443 lan=$lan:18080 own_lo=127.0.0.1:18081 gw_lan=\$gw:18080 gw_lo=\$gw:18081 hci_lo=host.containers.internal:18081 hci_lan=host.containers.internal:18080 abstract=@os-s0-abs ${peerip:+peer=$peerip:8080}"
    t1=$(ms)
    local summary
    summary=$(out | grep -E 'REACHED|REFUSED|^if |gateway=' | awk '{print $1"="$2}' | tr '\n' ' ')
    res "N[$net]" INFO "$summary (run took $((t1 - t0)) ms)"
    pm rm -f s0peer >/dev/null 2>&1
  done
  # A port published to loopback is open to every local user.
  pm rm -f s0pub >/dev/null 2>&1
  show pm run -d --name s0pub -p 127.0.0.1:18090:8080 "$PYTHON_TAG" python3 -m http.server 8080
  sleep 3
  show asother python3 -c 'import socket; socket.create_connection(("127.0.0.1", 18090), timeout=3); print("REACHED")'
  res N9 INFO "a port published on 127.0.0.1 is reachable by a third local user: $(out | head -1)"
  pm rm -f s0pub >/dev/null 2>&1
  pm network rm -f s0net s0int >/dev/null 2>&1
  kill $p1 $p2 $p3 2>/dev/null
}

########################################################################
s_H() {
  sec "H: hardening flags, set-user-id, labels and secrets (H3, H8)"
  show pm run --rm --network=none --read-only --cap-drop=all --security-opt=no-new-privileges --user 10001:10001 "$ALPINE_TAG" sh -c '
    grep -E "^(CapInh|CapPrm|CapEff|CapBnd|CapAmb|NoNewPrivs|Seccomp):" /proc/self/status
    echo apparmor=$(cat /proc/self/attr/current 2>/dev/null)
    touch /x 2>&1; touch /tmp/x && echo tmp-writable; mount | grep -E " /tmp | /run | /var/tmp " ; cat /proc/1/cgroup'
  res H1 INFO "$(out | grep -E 'CapBnd|NoNewPrivs|Seccomp|apparmor|tmp-writable|Read-only' | tr '\n' ' ' | tr -s '\t ' ' ')"
  show pm run --rm --network=none --read-only --read-only-tmpfs=false "$ALPINE_TAG" sh -c 'touch /tmp/x 2>&1; mount | grep -c tmpfs'
  res H2 INFO "--read-only-tmpfs=false: $(out | head -1)"
  # A set-user-id program owned by root in an image.
  cat > "$WORK/suid.c" <<'EOF'
#include <stdio.h>
#include <unistd.h>
int main(void) { printf("uid=%d euid=%d\n", (int)getuid(), (int)geteuid()); return 0; }
EOF
  if gcc -static -O2 -o "$WORK/suid" "$WORK/suid.c" 2>"$WORK/gcc.err"; then
    mkdir -p "$WORK/img"; cp "$WORK/suid" "$WORK/img/suid"; chmod 644 "$WORK/img/suid"
    printf 'FROM %s\nCOPY suid /suid\nRUN chown 0:0 /suid && chmod 4755 /suid\n' "$ALPINE_TAG" > "$WORK/img/Containerfile"
    chmod -R a+rX "$WORK/img"
    T=300 show pm build -q --network=none -t localhost/s0/suid:1 "$WORK/img"
    show pm run --rm --network=none --user 10001:10001 localhost/s0/suid:1 /suid
    res H3 INFO "set-user-id root program run as 10001 WITHOUT no-new-privileges: $(out | head -1)"
    show pm run --rm --network=none --user 10001:10001 --security-opt=no-new-privileges localhost/s0/suid:1 /suid
    res H4 INFO "the same WITH no-new-privileges: $(out | head -1)"
    show pm run --rm --network=none --user 10001:10001 --cap-drop=all localhost/s0/suid:1 /suid
    res H5 INFO "the same with --cap-drop=all only: $(out | head -1)"
  else
    res H3 INFO "no static C compiler: $(head -1 "$WORK/gcc.err")"
  fi
  # Labels and environment: who can read them.
  pm rm -f s0h >/dev/null 2>&1
  show pm run -d --name s0h --network=none --label openseat.space=SPACE-LABEL-VALUE --env OS_S0_SECRET=SECRET-VALUE-42 "$ALPINE_TAG" sleep 60
  show pm exec s0h sh -c 'cat /run/.containerenv; grep -rl SPACE-LABEL-VALUE /run /etc /proc/1/environ 2>/dev/null; echo end'
  res H6 INFO "label value visible inside the container: $(out | grep -c SPACE-LABEL-VALUE) occurrence(s); /run/.containerenv: $(out | grep -E '^(name|id|image|rootless)=' | tr '\n' ' ')"
  show pm inspect -f '{{.Config.Env}}' s0h
  res H7 INFO "an --env secret in podman inspect: $(out | grep -c SECRET-VALUE-42) occurrence(s)"
  show sh -c "grep -rl SECRET-VALUE-42 /var/lib/$RT/.local/share/containers /run/user/$(ruid)/containers /run/user/$(ruid)/libpod 2>/dev/null | head"
  res H8 INFO "files of the runtime's storage holding the secret: $(out | grep -c /)"
  pm rm -f s0h >/dev/null 2>&1
}

########################################################################
s_G() {
  sec "G: images by digest and by id (C10)"
  local id digest
  id=$(pm image inspect -f '{{.Id}}' "$ALPINE_TAG")
  digest=$(pm image inspect -f '{{.Digest}}' "$ALPINE_TAG")
  show pm image inspect -f '{{.Id}} {{.Digest}} {{.RepoDigests}} {{.Architecture}}' "$ALPINE_TAG"
  show pm rmi -f "$id"
  T=300 show pm pull -q "docker.io/library/alpine@$digest"
  local id2
  id2=$(pm image inspect -f '{{.Id}}' "docker.io/library/alpine@$digest" 2>/dev/null)
  res G1 INFO "pulled by tag: id $id digest $digest; pulled again by that digest: id $id2 ($( [ "$id" = "$id2" ] && echo same || echo DIFFERENT )); tags after a pull by digest: $(pm image inspect -f '{{.RepoTags}}' "$id2" 2>&1)"
  pm tag "$id2" "$ALPINE_TAG" >/dev/null 2>&1
  pm image exists "$ALPINE_TAG" || pm pull -q "$ALPINE_TAG" >/dev/null 2>&1
  show pm run --rm --pull=never --network=none docker.io/library/os-s0-absent:1 true
  res G2 INFO "--pull=never with an absent image: exit $?, $(out | grep -i error | head -1)"
  show pm run --rm --network=none "$id" true
  res G3 INFO "run by full image id: exit $?"
  show pm run --rm --network=none "${id:0:12}" true
  res G4 INFO "run by short image id: exit $?"
  install -d -o "$RT" "$WORK/rt"
  show pm save -o "$WORK/rt/alpine.tar" "$ALPINE_TAG"
  show pm rmi -f "$id"
  show pm load -q -i "$WORK/rt/alpine.tar"
  show pm image inspect -f '{{.Id}} {{.Digest}} {{.RepoDigests}}' "$ALPINE_TAG"
  res G5 INFO "after rmi, save and load: $(out | head -1)"
  pm image exists "$ALPINE_TAG" || pm pull -q "$ALPINE_TAG" >/dev/null 2>&1
  # A reference moved to another image while a container of the old one
  # runs.
  pm rm -f s0g >/dev/null 2>&1
  pm tag "$ALPINE_TAG" localhost/s0/moving:1
  show pm run -d --name s0g --network=none localhost/s0/moving:1 sleep 60
  pm tag "$GLIBC_TAG" localhost/s0/moving:1
  show bash -c "echo container image: \$(pm inspect -f '{{.Image}} {{.ImageName}} {{.State.Status}}' s0g); echo name now: \$(pm image inspect -f '{{.Id}}' localhost/s0/moving:1)"
  res G6 INFO "retag while running: $(out | tr '\n' ' ')"
  pm rm -f s0g >/dev/null 2>&1
}

########################################################################
s_T() {
  sec "T: start times"
  local u=$(ruid)
  cat > "$WORK/time.sh" <<'EOF'
# Runs inside the runtime user's shell: N starts, milliseconds each.
n=$1; shift
shift
for i in $(seq 1 "$n"); do
  a=$(date +%s%3N); "$@" >/dev/null 2>&1; b=$(date +%s%3N); echo $((b - a))
done
EOF
  chmod 644 "$WORK/time.sh"
  local warm cold unit unit2 api pasta slirp detached
  warm=$(asrt sh "$WORK/time.sh" 20 warm podman run --rm --network=none "$ALPINE_TAG" true | stats)
  res T1 INFO "podman run --rm --network=none alpine true, warm, ms: $warm"
  cold=$(for i in $(seq 1 20); do sync; echo 3 > /proc/sys/vm/drop_caches; asrt sh "$WORK/time.sh" 1 warm podman run --rm --network=none "$ALPINE_TAG" true; done | stats)
  res T2 INFO "the same after dropping the page cache each time, ms: $cold"
  detached=$(asrt sh -c "for i in \$(seq 1 20); do a=\$(date +%s%3N); podman run -d --name s0t\$i --network=none $ALPINE_TAG sleep 60 >/dev/null 2>&1; b=\$(date +%s%3N); echo \$((b-a)); done" | stats)
  asrt sh -c 'podman rm -f -t 0 $(podman ps -aq --filter name=s0t) >/dev/null 2>&1'
  res T3 INFO "podman run -d (until the container runs), ms: $detached"
  pasta=$(asrt sh "$WORK/time.sh" 10 warm podman run --rm --network=pasta "$ALPINE_TAG" true | stats)
  slirp=$(asrt sh "$WORK/time.sh" 10 warm podman run --rm --network=slirp4netns "$ALPINE_TAG" true | stats)
  res T4 INFO "with a network, ms: pasta $pasta; slirp4netns $slirp"
  unit=$(sh "$WORK/time.sh" 20 warm systemd-run --quiet --wait -p DynamicUser=yes /bin/true | stats)
  unit2=$(sh "$WORK/time.sh" 20 warm systemd-run --quiet --wait -p DynamicUser=yes -p PrivateNetwork=yes -p ProtectSystem=strict -p PrivateTmp=yes -p MemoryMax=64M -p TasksMax=32 /bin/true | stats)
  res T5 INFO "transient systemd units, ms: plain $unit; sandboxed $unit2"
  if [ -S "$SOCKDIR/podman.sock" ]; then
    cat > "$WORK/apitime.sh" <<EOF
for i in \$(seq 1 20); do
  a=\$(date +%s%3N)
  id=\$(curl -sS --unix-socket $SOCKDIR/podman.sock -H 'Content-Type: application/json' -d '{"image":"$ALPINE_TAG","command":["true"],"netns":{"nsmode":"none"},"remove":false}' http://d/$API/libpod/containers/create | sed -n 's/.*"Id":"\([0-9a-f]*\)".*/\1/p')
  curl -sS -o /dev/null --unix-socket $SOCKDIR/podman.sock -X POST http://d/$API/libpod/containers/\$id/start
  curl -sS -o /dev/null --unix-socket $SOCKDIR/podman.sock -X POST "http://d/$API/libpod/containers/\$id/wait?condition=exited"
  b=\$(date +%s%3N); echo \$((b-a))
  curl -sS -o /dev/null --unix-socket $SOCKDIR/podman.sock -X DELETE "http://d/$API/libpod/containers/\$id?force=true"
done
EOF
    chmod 644 "$WORK/apitime.sh"
    api=$(ashub sh "$WORK/apitime.sh" | stats)
    res T6 INFO "REST API create+start+wait of alpine true, from the Hub's user, ms: $api"
  fi
}

########################################################################
s_O() {
  sec "O: output to a file (C-E6)"
  install -d -m 0750 -o "$RT" -g "$HUB" "$BASE/hub/logs"
  pm rm -f s0o1 >/dev/null 2>&1
  show pm run --name s0o1 --network=none --log-driver=k8s-file --log-opt "path=$BASE/hub/logs/o1.log" --log-opt max-size=1mb "$ALPINE_TAG" sh -c 'i=0; while [ $i -lt 20000 ]; do echo "line $i $(printf %080d 0)"; i=$((i+1)); done; echo last-line >&2'
  show sh -c "ls -ln $BASE/hub/logs; head -2 $BASE/hub/logs/o1.log; tail -2 $BASE/hub/logs/o1.log; wc -l $BASE/hub/logs/o1.log*"
  res O1 INFO "k8s-file, max-size=1mb, 20000 lines of ~95 bytes: $(ls -ln $BASE/hub/logs | tail -n +2 | awk '{print $1, $3, $5, $9}' | tr '\n' ';') first: $(head -1 $BASE/hub/logs/o1.log | cut -c1-60)"
  show ashub head -1 "$BASE/hub/logs/o1.log"
  res O2 INFO "the Hub's user reads the log file: $(out | head -1 | cut -c1-80)"
  show pm logs s0o1
  res O3 INFO "podman logs of the same: $(out | wc -l) lines"
  pm rm -f s0o1 >/dev/null 2>&1
  # A file made beforehand, readable by the Hub's group; and a default ACL.
  install -m 0640 -o "$RT" -g "$HUB" /dev/null "$BASE/hub/logs/o1b.log"
  show pm run --rm --network=none --log-driver=k8s-file --log-opt "path=$BASE/hub/logs/o1b.log" --log-opt max-size=64kb "$ALPINE_TAG" sh -c 'i=0; while [ $i -lt 2000 ]; do echo "line $i $(printf %080d 0)"; i=$((i+1)); done'
  res O1b INFO "a log file made beforehand 0640 with the Hub's group, after 190 kB through max-size=64kb: $(ls -ln $BASE/hub/logs/ | grep o1b | awk '{print $1, $3, $4, $5, $9}' | tr '\n' ';')"
  if command -v setfacl >/dev/null; then
    install -d -m 0750 -o "$RT" -g "$HUB" "$BASE/hub/logs/acl"
    setfacl -d -m "u:$HUB:r" "$BASE/hub/logs/acl"
    show pm run --rm --network=none --log-driver=k8s-file --log-opt "path=$BASE/hub/logs/acl/o1c.log" "$ALPINE_TAG" echo acl-line
    show ashub cat "$BASE/hub/logs/acl/o1c.log"
    res O1c INFO "a default ACL giving the Hub's user read: the Hub reads $(out | grep -c acl-line) line(s); $(getfacl -p "$BASE/hub/logs/acl/o1c.log" 2>/dev/null | grep -E 'user:|mask' | tr '\n' ' ')"
  fi
  # Completeness while the API service restarts and nobody reads.
  if [ -S "$SOCKDIR/podman.sock" ]; then
    local body id
    body=$(printf '{"image":"%s","name":"s0o2","command":["sh","-c","i=1; while [ $i -le 300 ]; do echo n$i; i=$((i+1)); sleep 0.02; done"],"netns":{"nsmode":"none"},"log_configuration":{"driver":"k8s-file","path":"%s"}}' "$ALPINE_TAG" "$BASE/hub/logs/o2.log")
    show ashub curl -sS --unix-socket "$SOCKDIR/podman.sock" -H 'Content-Type: application/json' -d "$body" "http://d/$API/libpod/containers/create"
    id=$(out | sed -n 's/.*"Id":"\([0-9a-f]*\)".*/\1/p')
    show ashub curl -sS -o /dev/null -w '%{http_code}\n' --unix-socket "$SOCKDIR/podman.sock" -X POST "http://d/$API/libpod/containers/$id/start"
    sleep 1
    show usys restart podman.service
    show sh -c "pkill -9 -u $(ruid) -x podman; echo killed-service"
    sleep 7
    show sh -c "grep -c '^.* stdout F n' $BASE/hub/logs/o2.log; tail -1 $BASE/hub/logs/o2.log"
    res O4 INFO "a container started over the API while the service was restarted and then killed: $(out | head -1) of 300 lines in the file; $(pm inspect -f 'state={{.State.Status}} exit={{.State.ExitCode}}' s0o2 2>&1)"
    pm rm -f s0o2 >/dev/null 2>&1
  fi
  pm rm -f s0o3 >/dev/null 2>&1
  show pm run --name s0o3 --network=none --log-driver=journald "$ALPINE_TAG" echo journald-line-s0
  sleep 1
  show ashub journalctl --no-pager -q CONTAINER_NAME=s0o3
  res O5 INFO "journald driver: the Hub's user reads $(out | grep -c journald-line-s0) line(s) from the journal; root reads $(journalctl --no-pager -q CONTAINER_NAME=s0o3 2>/dev/null | grep -c journald-line-s0)"
  pm rm -f s0o3 >/dev/null 2>&1
}

########################################################################
s_K() {
  sec "K: stopping, killing, crashes, leftovers (C-E7, H7)"
  pm rm -f s0k1 s0k2 s0k3 >/dev/null 2>&1
  show pm run -d --name s0k1 --network=none "$ALPINE_TAG" sh -c 'trap "" TERM; while :; do sleep 1; done'
  local a b
  a=$(ms); pm stop -t 2 s0k1 >/dev/null 2>&1; b=$(ms)
  res K1 INFO "stop -t 2 of a container ignoring SIGTERM took $((b - a)) ms; $(pm inspect -f 'exit={{.State.ExitCode}} oom={{.State.OOMKilled}}' s0k1)"
  show pm run -d --name s0k2 --network=none --stop-signal=SIGINT "$ALPINE_TAG" sh -c 'trap "echo got-int; exit 3" INT; while :; do sleep 1; done'
  pm stop -t 5 s0k2 >/dev/null 2>&1
  res K2 INFO "--stop-signal=SIGINT: $(pm inspect -f 'exit={{.State.ExitCode}}' s0k2); log: $(pm logs s0k2 2>&1 | tr '\n' ' ')"
  # conmon killed.
  show pm run -d --name s0k3 --network=none "$ALPINE_TAG" sleep 300
  local cpidv conmon
  cpidv=$(cpid s0k3); conmon=$(pm inspect -f '{{.State.ConmonPid}}' s0k3)
  kill -9 "$conmon"
  sleep 2
  show pm ps -a --filter name=s0k3 --format '{{.Names}} {{.State}} {{.Status}}'
  res K3 INFO "after kill -9 of conmon: podman lists $(out | head -1); workload process alive: $(kill -0 "$cpidv" 2>/dev/null && echo yes || echo no)"
  show pm stop -t 1 s0k3
  show pm rm -f s0k3
  res K4 INFO "then stop/rm: rm exit $?; workload process alive after rm: $(kill -0 "$cpidv" 2>/dev/null && echo yes || echo no)"
  pm rm -f s0k1 s0k2 >/dev/null 2>&1
  # Events and OOM.
  local since
  since=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  pm run --name s0k4 --network=none --memory=32m --memory-swap=32m --label openseat.s0=ev "$ALPINE_TAG" sh -c 'head -c 200m /dev/zero | tail >/dev/null' >/dev/null 2>&1
  show pm events --since "$since" --until "$(date -u -d '+2 sec' +%Y-%m-%dT%H:%M:%SZ)" --filter container=s0k4 --format '{{.Status}} {{.Name}} {{.ContainerExitCode}}'
  res K5 INFO "events of an OOM-killed container: $(out | awk '{print $1}' | tr '\n' ' ')| inspect: $(pm inspect -f 'oom={{.State.OOMKilled}} exit={{.State.ExitCode}}' s0k4)"
  show sh -c "journalctl --no-pager -q _UID=$(ruid) --since '-1min' | grep -iE 'oom|memory' | tail -5; journalctl -k --no-pager -q --since '-1min' | grep -iE 'oom-kill|Killed process' | tail -3"
  res K5b INFO "the user manager's and the kernel's record of that OOM kill: $(out | grep -ciE 'oom') line(s): $(out | grep -iE 'oom' | head -2 | tr '\n' ' ' | cut -c1-250)"
  pm rm -f s0k4 >/dev/null 2>&1
  # Leftovers listed and removed by label.
  pm create --name s0kc --label openseat.s0=left "$ALPINE_TAG" true >/dev/null 2>&1
  pm run --name s0ke --network=none --label openseat.s0=left "$ALPINE_TAG" true >/dev/null 2>&1
  pm run -d --name s0kr --network=none --label openseat.s0=left "$ALPINE_TAG" sleep 300 >/dev/null 2>&1
  show pm ps -a --filter label=openseat.s0=left --format '{{.Names}} {{.State}}'
  res K6 INFO "listed by label: $(out | tr '\n' ' ')"
  # The user manager restarted: does it take the containers with it?
  local u=$(ruid) p
  p=$(cpid s0kr)
  show systemctl restart "user@$u.service"
  sleep 3
  rt_up
  res K7 INFO "after systemctl restart user@$u.service: workload alive: $(kill -0 "$p" 2>/dev/null && echo yes || echo no); podman lists: $(pm ps -a --filter label=openseat.s0=left --format '{{.Names}}={{.State}}' 2>&1 | tr '\n' ' ')"
  show sh -c "systemd-cgls --no-pager -u user@$u.service 2>/dev/null | head -20"
  pm run -d --name s0kr2 --network=none --label openseat.s0=left "$ALPINE_TAG" sleep 300 >/dev/null 2>&1
  p=$(cpid s0kr2)
  show sh -c "cat /proc/$p/cgroup"
  res K8 INFO "cgroup of a container's process: $(cat /proc/$p/cgroup 2>/dev/null)"
  # Lingering switched off: what remains.
  show loginctl disable-linger "$RT"
  sleep 5
  res K9 INFO "after disable-linger: workload alive: $(kill -0 "$p" 2>/dev/null && echo yes || echo no); user manager: $(systemctl is-active user@$u.service 2>&1); runtime dir: $(ls -d /run/user/$u 2>&1)"
  show loginctl enable-linger "$RT"
  local i
  rt_up
  show pm ps -a --filter label=openseat.s0=left --format '{{.Names}} {{.State}} {{.Status}}'
  res K10 INFO "after lingering again (as after a reboot, /run/user emptied): podman lists $(out | tr '\n' ' ')"
  show bash -c 'pm rm -f $(pm ps -aq --filter label=openseat.s0=left)' 
  show pm ps -a --filter label=openseat.s0=left --format '{{.Names}}'
  res K11 INFO "after rm -f of the listed: $(out | wc -l) left"
  usys start podman.socket >/dev/null 2>&1
}

########################################################################
s_Q() {
  sec "Q: quadlet and systemd as the control surface"
  local d=/var/lib/$RT/.config/containers/systemd
  install -d -o "$RT" -g "$RT" /var/lib/$RT/.config/containers "$d"
  printf '[Container]\nImage=%s\nExec=sh -c "echo quadlet-ok; exit 7"\nNetwork=none\nUser=10001\n\n[Service]\nRestart=no\n' "$ALPINE_TAG" > "$d/s0q.container"
  printf '[Container]\nImage=%s\nExec=sh -c "head -c 200m /dev/zero | tail >/dev/null"\nNetwork=none\nPodmanArgs=--memory=32m --memory-swap=32m\n\n[Service]\nRestart=no\n' "$ALPINE_TAG" > "$d/s0qoom.container"
  chown -R "$RT:$RT" "$d"
  show usys daemon-reload
  show asrt /usr/libexec/podman/quadlet -dryrun -user
  show sh -c "ls -la $d; journalctl --no-pager -q _UID=$(ruid) --since '-1min' | grep -i -E 'quadlet|generator' | tail -10"
  show usys start s0q.service
  sleep 3
  show usys show s0q.service -p ActiveState -p Result -p ExecMainStatus -p ExecMainCode
  res Q1 INFO "quadlet unit exiting 7: $(out | tr '\n' ' ')"
  show usys start s0qoom.service
  sleep 5
  show usys show s0qoom.service -p ActiveState -p Result -p ExecMainStatus
  res Q2 INFO "quadlet unit OOM-killed in its container: $(out | tr '\n' ' ')"
  rm -f "$d/s0q.container" "$d/s0qoom.container"
  usys daemon-reload >/dev/null 2>&1
  show env -i PATH="$CLEAN_PATH" systemd-run --user -M "$RT@" --quiet --unit=s0tr -p WorkingDirectory=/ /usr/bin/podman run --rm --name s0tr --network=none "$ALPINE_TAG" sh -c 'exit 5'
  sleep 4
  show usys show s0tr.service -p ActiveState -p Result -p ExecMainStatus
  res Q3 INFO "a transient user unit around podman run: $(out | tr '\n' ' ')"
  usys reset-failed >/dev/null 2>&1
}

########################################################################
s_P() {
  sec "P: the REST API (Q26): libpod and Docker-compatible"
  [ -S "$SOCKDIR/podman.sock" ] || { res P0 INFO "no REST socket"; return; }
  cat > "$WORK/api.sh" <<EOF
S=$SOCKDIR/podman.sock
c() { curl -sS --unix-socket \$S "\$@"; }
body='{"image":"$ALPINE_TAG","name":"s0p1","command":["sh","-c","id; head -c 200m /dev/zero | tail >/dev/null"],"user":"10001:10001","netns":{"nsmode":"none"},"read_only_filesystem":true,"cap_drop":["ALL"],"no_new_privileges":true,"labels":{"openseat.s0":"api"},"resource_limits":{"memory":{"limit":33554432,"swap":33554432},"pids":{"limit":32},"cpu":{"quota":50000,"period":100000}},"mounts":[{"destination":"$WORK","source":"$WORK","type":"bind","options":["ro"]}]}'
since=\$(date +%s)
id=\$(c -H 'Content-Type: application/json' -d "\$body" http://d/$API/libpod/containers/create | sed -n 's/.*"Id":"\([0-9a-f]*\)".*/\1/p')
echo create=\${id:0:12}
echo start=\$(c -o /dev/null -w '%{http_code}' -X POST http://d/$API/libpod/containers/\$id/start)
echo wait=\$(c -X POST "http://d/$API/libpod/containers/\$id/wait?condition=exited")
c http://d/$API/libpod/containers/\$id/json | jq -c '{oom:.State.OOMKilled, exit:.State.ExitCode, user:.Config.User, ro:.HostConfig.ReadonlyRootfs, mem:.HostConfig.Memory, pids:.HostConfig.PidsLimit, caps:.EffectiveCaps}'
c "http://d/$API/libpod/events?stream=false&since=\$since&filters=%7B%22label%22%3A%5B%22openseat.s0%3Dapi%22%5D%7D" | jq -r '.status' | tr '\n' ' '; echo
c -X DELETE "http://d/$API/libpod/containers/\$id?force=true" >/dev/null
d='{"Image":"$ALPINE_TAG","Cmd":["sh","-c","head -c 200m /dev/zero | tail >/dev/null"],"User":"10001","Labels":{"openseat.s0":"compat"},"HostConfig":{"Memory":33554432,"MemorySwap":33554432,"PidsLimit":32,"NetworkMode":"none","ReadonlyRootfs":true,"CapDrop":["ALL"],"SecurityOpt":["no-new-privileges"],"UsernsMode":"auto","Binds":["$WORK:$WORK:ro"],"LogConfig":{"Type":"k8s-file","Config":{"path":"$BASE/hub/logs/compat.log"}}}}'
r=\$(c -H 'Content-Type: application/json' -d "\$d" "http://d/v1.41/containers/create?name=s0p2")
echo compat-create=\$r
id=\$(echo "\$r" | sed -n 's/.*"Id":"\([0-9a-f]*\)".*/\1/p')
echo compat-start=\$(c -o /dev/null -w '%{http_code}' -X POST http://d/v1.41/containers/\$id/start)
echo compat-wait=\$(c -X POST http://d/v1.41/containers/\$id/wait)
c http://d/v1.41/containers/\$id/json | jq -c '{oom:.State.OOMKilled, exit:.State.ExitCode, userns:.HostConfig.UsernsMode, log:.HostConfig.LogConfig}'
c -X DELETE "http://d/v1.41/containers/\$id?force=true" >/dev/null
EOF
  chmod 644 "$WORK/api.sh"
  T=120 H=60 show ashub bash "$WORK/api.sh"
  res P1 INFO "libpod: $(out | grep -E '^(create|start|wait)=' | tr '\n' ' ') $(out | grep '"oom"' | head -1); events: $(out | sed -n '/"oom"/{n;p;}' | head -1)"
  res P2 INFO "compat: $(out | grep -E '^compat-(start|wait)=' | tr '\n' ' ') $(out | grep '"oom"' | tail -1) $(out | grep '^compat-create=' | cut -c1-200)"
}

########################################################################
s_AA() {
  sec "AA: AppArmor and unprivileged user namespaces"
  show sh -c 'aa-status --enabled && echo enabled; aa-status 2>/dev/null | grep -iE "podman|crun|runc|slirp|pasta|passt|buildah|unpriv|conmon|containers" | sort -u'
  show sh -c 'ls /etc/apparmor.d | grep -iE "podman|crun|runc|slirp|pasta|passt|buildah|unpriv|conmon|containers"'
  show sh -c 'cat /etc/apparmor.d/podman 2>/dev/null | grep -v "^#" | head -20'
  local orig
  orig=$(sysctl -n kernel.apparmor_restrict_unprivileged_userns 2>/dev/null)
  res AA1 INFO "kernel.apparmor_restrict_unprivileged_userns=${orig:-absent}; profiles: $(ls /etc/apparmor.d 2>/dev/null | grep -iE 'podman|crun|runc|slirp|pasta|passt|buildah|conmon' | tr '\n' ' ')"
  local v
  for v in 0 1; do
    [ -n "$orig" ] && sysctl -qw kernel.apparmor_restrict_unprivileged_userns=$v
    show asrt unshare --user --map-root-user sh -c 'id -u; cat /proc/self/uid_map'
    local un=$?
    show pm run --rm --network=none "$ALPINE_TAG" true
    local pr=$?
    show pm run --rm --network=pasta "$ALPINE_TAG" true
    local pa=$?
    show pm run --rm --network=slirp4netns "$ALPINE_TAG" true
    local sl=$?
    show asrt podman unshare id -u
    local pu=$?
    res "AA2[restrict=$v]" INFO "unshare -U: exit $un; podman run: exit $pr; with pasta: exit $pa; with slirp4netns: exit $sl; podman unshare: exit $pu"
    show sh -c "dmesg 2>/dev/null | grep -i 'apparmor=\"DENIED\"' | tail -5; journalctl -k --no-pager -q --since '-2min' | grep -i denied | tail -5"
  done
  [ -n "$orig" ] && sysctl -qw kernel.apparmor_restrict_unprivileged_userns="$orig"
}

########################################################################
s_E8() {
  sec "E8: one static program in a musl and a glibc image, reading and removing an environment file"
  local triple bin=/usr/lib/os-s0/shim
  triple="$ARCH-unknown-linux-musl"
  cat > "$WORK/shim.rs" <<'EOF'
// Reads KEY=VALUE lines from a file, removes the file, clears the
// permission mask and replaces itself with the command that follows "--".
use std::os::unix::process::CommandExt;
extern "C" { fn umask(mask: u32) -> u32; }
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let file = &args[1];
    let text = std::fs::read_to_string(file).expect("read the environment file");
    std::fs::remove_file(file).expect("remove the environment file");
    unsafe { umask(0); }
    let mut cmd = std::process::Command::new(&args[3]);
    cmd.args(&args[4..]).env_clear();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') { cmd.env(k, v); }
    }
    let err = cmd.exec();
    eprintln!("exec: {err}");
    std::process::exit(127);
}
EOF
  local built="" bu rh
  bu=${SUDO_USER:-root}
  rh=$(getent passwd "$bu" | cut -d: -f6)
  install -d -o "$bu" "$WORK/rs"
  cp "$WORK/shim.rs" "$WORK/rs/shim.rs"; chown "$bu" "$WORK/rs/shim.rs"
  if [ -x "$rh/.cargo/bin/rustup" ]; then
    T=300 show sudo -u "$bu" env "PATH=$rh/.cargo/bin:$PATH" rustup target add "$triple"
    T=300 show sudo -u "$bu" env "PATH=$rh/.cargo/bin:$PATH" rustc --edition 2021 -O --target "$triple" -C target-feature=+crt-static "$WORK/rs/shim.rs" -o "$WORK/rs/shim"
    [ -x "$WORK/rs/shim" ] && built="Rust, $triple, static" && cp "$WORK/rs/shim" "$WORK/shim"
  fi
  if [ -z "$built" ]; then
    cat > "$WORK/shim.c" <<'CEOF'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
int main(int argc, char **argv) {
  static char buf[65536]; char *envp[64]; int n = 0;
  FILE *f = fopen(argv[1], "r"); if (!f) { perror("open"); return 126; }
  size_t len = fread(buf, 1, sizeof buf - 1, f); fclose(f); buf[len] = 0;
  if (unlink(argv[1])) { perror("unlink"); return 126; }
  umask(0);
  for (char *l = strtok(buf, "\n"); l && n < 63; l = strtok(NULL, "\n")) envp[n++] = l;
  envp[n] = NULL;
  execve(argv[3], argv + 3, envp); perror("exec"); return 127;
}
CEOF
    gcc -static -O2 -o "$WORK/shim" "$WORK/shim.c" 2>"$WORK/gcc.err" && built="C, glibc, static (no Rust toolchain)"
  fi
  if [ -z "$built" ]; then
    res E8 INFO "no static build possible: $(head -1 "$WORK/gcc.err" 2>/dev/null)"
    return
  fi
  show file "$WORK/shim"
  install -d /usr/lib/os-s0
  install -m 0755 "$WORK/shim" "$bin"
  local img
  for img in "$ALPINE_TAG" "$GLIBC_TAG"; do
    install -d -m 0733 -o "$HUB" -g "$HUB" "$RUN/i/e8"
    printf 'OS_S0_SECRET=shim-secret-7\nOTHER=1\n' > "$RUN/i/e8/env"
    chown "$HUB:$HUB" "$RUN/i/e8/env"; chmod 0604 "$RUN/i/e8/env"
    show pm run --rm --network=none --user 10001:10001 -v "$bin:$bin:ro" -v "$RUN/i/e8:$RUN/i/e8" "$img" "$bin" "$RUN/i/e8/env" -- /bin/sh -c "echo var=\$OS_S0_SECRET; test -e $RUN/i/e8/env && echo file-present-inside || echo file-gone-inside; echo umask=\$(umask)"
    res "E8[$img]" INFO "$built: $(out | tr '\n' ' ' | cut -c1-200); env file on the host after: $( [ -e "$RUN/i/e8/env" ] && echo present || echo gone)"
    rm -rf "$RUN/i/e8"
  done
}

########################################################################
cleanup() {
  sec "cleanup"
  pm rm -a -f >/dev/null 2>&1
  usys stop podman.socket podman.service >/dev/null 2>&1
  loginctl disable-linger "$RT" >/dev/null 2>&1
  rm -rf "$WORK"
}

LOGF=/tmp/os-s0-results.log
exec > >(tee "$LOGF") 2>&1
sections=("$@")
[ ${#sections[@]} -gt 0 ] || sections=(V U A L I F S N H G T O K Q P AA E8)
for s in "${sections[@]}"; do
  "s_$s"
done
cleanup
echo
echo "================ results ================"
grep -a '^S0R|' "$LOGF"
