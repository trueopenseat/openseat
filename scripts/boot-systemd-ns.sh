#!/bin/bash
# Starts systemd as PID 1 of new PID and mount namespaces, for host tests on a
# machine whose own PID 1 is not systemd (a container, a build sandbox).
#
#   boot-systemd-ns.sh start     boots it and prints its PID
#   boot-systemd-ns.sh stop      kills the one `start` booted, and with it
#                                everything that runs inside
#
# The PID is written to $OPENSEAT_NS_DIR/systemd.pid (default: the directory
# of this script). Run commands inside with
#
#   nsenter -t "$(cat systemd.pid)" -m -p <command>
#
# Inside, /run and /tmp are private; the rest of the filesystem and the
# network are the machine's own. The kernel's settings (/proc/sys) are the
# machine's too, and can only be read: systemd raises some at its start. The
# machine's own services that would change it, or work on its data, are masked
# inside before systemd starts. All cgroups inside are below one of its own.
#
# With OPENSEAT_NS_OVERLAY=<directory>, /usr, /etc and /var are private too:
# each is an overlay over the machine's own, and what is written inside
# goes to <directory>. That is for rehearsing the installation of the
# package (tests/e2e/install.sh, tests/e2e/upgrade.sh) without touching the
# machine: unpack the package inside, and run its maintainer scripts. The
# directory must be on a filesystem that is not itself an overlay.
#
# Limits: the cgroup v2 tree it mounts has only the controllers the machine
# has not bound to cgroup v1. Where memory, pids or cpu are bound there,
# resource limits of units are NOT enforced inside. scripts/host-tests.sh
# detects that and says so.
#
# Needs root. Does not touch the machine's own cgroup mounts or processes.
#
# OPENSEAT_NS_CONTAINER= (set, and empty) boots systemd without telling it
# that it is in a container.
set -e
here=$(cd "$(dirname "$0")" && pwd)
state=${OPENSEAT_NS_DIR:-$here}
# Services of the machine: databases and daemons, what sets up its devices,
# its network, its clock and its kernel, and its scheduled work.
masked="docker.service docker.socket containerd.service redis.service
  redis-server.service postgresql.service postgresql@.service ssh.service
  ssh.socket sshd.service sshd.socket cron.service crond.service
  console-getty.service getty@.service getty.target timers.target
  systemd-networkd.service systemd-networkd.socket systemd-resolved.service
  systemd-timesyncd.service NetworkManager.service
  systemd-udevd.service systemd-udevd-control.socket
  systemd-udevd-kernel.socket systemd-udev-trigger.service
  systemd-modules-load.service systemd-sysctl.service systemd-binfmt.service
  proc-sys-fs-binfmt_misc.automount systemd-remount-fs.service
  systemd-random-seed.service systemd-tmpfiles-setup-dev-early.service
  systemd-tmpfiles-setup-dev.service"
if [ "$1" = enter ]; then
  # Into the cgroup $2, where there is one, before the namespace that makes it
  # the root of what systemd sees. Only this process: the `unshare` that
  # waits for it would be a process in that root, and systemd could give its
  # units no controller then.
  if [ -n "$2" ] && ! echo $$ > "$2/cgroup.procs"; then
    echo "the cgroup $2 takes no process: systemd cannot start in it"
    exit 1
  fi
  exec unshare --cgroup "$0" inner
fi
if [ "$1" = inner ]; then
  mount --make-rprivate /
  mount -t proc proc /proc
  umount -R /sys/fs/cgroup 2>/dev/null || true
  mount -t cgroup2 cgroup2 /sys/fs/cgroup
  mount -t tmpfs -o mode=755 tmpfs /run
  # A private /tmp: systemd empties /tmp at boot, and the real one is in use.
  mount -t tmpfs -o mode=1777 tmpfs /tmp
  mkdir -p /run/lock
  mount --bind /proc/sys /proc/sys
  mount -o remount,bind,ro /proc/sys
  # This directory comes before /etc/systemd/system.
  masks=/run/systemd/system.control
  mkdir -p "$masks"
  for unit in $masked; do ln -s /dev/null "$masks/$unit"; done
  if [ -n "${OPENSEAT_NS_OVERLAY:-}" ]; then
    for dir in usr etc var; do
      mkdir -p "$OPENSEAT_NS_OVERLAY/$dir/upper" "$OPENSEAT_NS_OVERLAY/$dir/work"
      mount -t overlay overlay \
        -o "lowerdir=/$dir,upperdir=$OPENSEAT_NS_OVERLAY/$dir/upper,workdir=$OPENSEAT_NS_OVERLAY/$dir/work" "/$dir"
    done
  fi
  if [ -n "${OPENSEAT_NS_CONTAINER-openseat-test}" ]; then
    export container="${OPENSEAT_NS_CONTAINER-openseat-test}"
  else
    unset container
  fi
  # Shared among the namespaces inside alone: systemd mounts the credentials of
  # a unit (LoadCredential=) in a namespace of its own, from where they reach
  # the unit in no other way. Told that it is in a container, it leaves this to
  # the container's manager.
  mount --make-rshared /
  exec /lib/systemd/systemd --system --log-target=console --show-status=false
fi
# When process $1 started, in ticks of the machine's clock.
started_at() { sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | cut -d' ' -f20; }
# The PID of the systemd `start` booted, if it still runs. A PID can be given
# to another process; the time of its start tells them apart. Its command line
# does not: a re-execution of systemd changes it.
running() {
  local pid
  pid=$(cat "$state/systemd.pid" 2>/dev/null) || return 1
  [ -n "$pid" ] && [ "$(started_at "$pid")" = "$(cat "$state/systemd.started" 2>/dev/null)" ] || return 1
  [ -d "/proc/$pid" ] && echo "$pid"
}
remove_cgroup() {
  local cgroup
  cgroup=$(cat "$state/cgroup" 2>/dev/null) || return 0
  case "$cgroup" in
    */openseat-ns.[0-9]*)
      for _ in $(seq 50); do
        [ -d "$cgroup" ] || break
        find "$cgroup" -depth -type d -exec rmdir {} + 2>/dev/null && break
        sleep 0.1
      done
      if [ -d "$cgroup" ]; then echo "the cgroup $cgroup is still in use" >&2; return 1; fi ;;
  esac
  rm -f "$state/cgroup"
}
if [ "$1" = stop ]; then
  if pid=$(running); then
    # The kernel ends every process of the namespace with its first.
    kill -KILL "$pid"
    for _ in $(seq 100); do [ -d "/proc/$pid" ] || break; sleep 0.1; done
  else
    echo "no systemd that was booted from $state runs" >&2
  fi
  remove_cgroup
  rm -f "$state/systemd.pid" "$state/systemd.started"
  exit 0
fi
if [ "$1" != start ]; then
  echo "usage: $0 start | stop" >&2
  exit 2
fi
mkdir -p "$state"
if pid=$(running); then
  echo "the systemd booted from $state still runs (PID $pid); stop it first" >&2
  exit 1
fi
test -s /etc/machine-id || systemd-machine-id-setup >/dev/null 2>&1
# A cgroup of its own, where the machine has a cgroup2 mount that can be
# written. systemd would otherwise make its slices beside the machine's groups
# and leave them there. It is not made below this process's own group (a
# container's, a session's) but below the nearest group above it that has no
# process: a group with processes cannot give `memory` to the groups below it,
# and once it gives them `cpu` or `pids` the kernel lets no process into any
# of them (EOPNOTSUPP). The hierarchy's root is the exception to both; it has
# no file cgroup.type.
has_processes() {
  local found
  # A threaded group does not say its processes: it cannot be used either.
  found=$(head -n 1 "$1/cgroup.procs" 2>/dev/null) || return 0
  [ -n "$found" ]
}
rm -f "$state/cgroup"
hierarchy=$(awk '$3 == "cgroup2" { print $2; exit }' /proc/mounts)
if [ -n "$hierarchy" ]; then
  above=$hierarchy$(sed -n 's/^0:://p' /proc/self/cgroup)
  above=${above%/}
  while [ "$above" != "$hierarchy" ] && has_processes "$above"; do above=${above%/*}; done
  cgroup=$above/openseat-ns.$$
  if mkdir "$cgroup" 2>/dev/null; then
    # The top of what a container sees may be a group with processes: then no
    # controller is given, and the limits of units are not enforced inside.
    if [ ! -e "$above/cgroup.type" ] || ! has_processes "$above"; then
      for controller in $(cat "$above/cgroup.controllers"); do
        { echo "+$controller" > "$above/cgroup.subtree_control"; } 2>/dev/null || true
      done
    fi
    echo "$cgroup" > "$state/cgroup"
  fi
fi
nohup setsid unshare --pid --fork --mount "$here/boot-systemd-ns.sh" enter \
  "$(cat "$state/cgroup" 2>/dev/null)" > "$state/boot.log" 2>&1 &
unshare=$!
pid=
for i in $(seq 30); do
  # The systemd this call started: the child of its own `unshare`. Not
  # simply the newest systemd of that kind: while the new one is still
  # starting, that is the systemd of another namespace, which would then
  # be taken for this one.
  pid=$(pgrep -P "$unshare" -f 'systemd --system --log-target=console' || true)
  if [ -n "$pid" ] && nsenter -t "$pid" -m -p systemctl is-system-running 2>/dev/null | grep -Eq 'running|degraded'; then break; fi
  pid=
  sleep 1
done
if [ -z "$pid" ]; then
  echo "systemd did not start; see $state/boot.log" >&2
  # Only what this call started: the first process of its namespace.
  inside=$(pgrep -P "$unshare" || true)
  if [ -n "$inside" ] && [ "$(readlink "/proc/$inside/ns/pid")" != "$(readlink /proc/self/ns/pid)" ]; then
    kill -KILL "$inside"
  fi
  remove_cgroup || true
  exit 1
fi
started_at "$pid" > "$state/systemd.started"
echo "$pid" > "$state/systemd.pid"
echo "systemd is PID $pid; state: $(nsenter -t "$pid" -m -p systemctl is-system-running)"
