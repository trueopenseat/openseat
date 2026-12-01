#!/bin/bash
# Starts systemd as PID 1 of new PID and mount namespaces, for host tests on a
# machine whose own PID 1 is not systemd (a container, a build sandbox).
#
#   boot-systemd-ns.sh start     boots it and prints its PID
#
# The PID is written to $OPENSEAT_NS_DIR/systemd.pid (default: the directory
# of this script). Run commands inside with
#
#   nsenter -t "$(cat systemd.pid)" -m -p <command>
#
# Inside, /run and /tmp are private; the rest of the filesystem and the
# network are the machine's own.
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
set -e
here=$(cd "$(dirname "$0")" && pwd)
state=${OPENSEAT_NS_DIR:-$here}
if [ "$1" = inner ]; then
  mount --make-rprivate /
  mount -t proc proc /proc
  umount -R /sys/fs/cgroup 2>/dev/null || true
  mount -t cgroup2 cgroup2 /sys/fs/cgroup
  mount -t tmpfs -o mode=755 tmpfs /run
  # A private /tmp: systemd empties /tmp at boot, and the real one is in use.
  mount -t tmpfs -o mode=1777 tmpfs /tmp
  mkdir -p /run/lock
  if [ -n "${OPENSEAT_NS_OVERLAY:-}" ]; then
    for dir in usr etc var; do
      mkdir -p "$OPENSEAT_NS_OVERLAY/$dir/upper" "$OPENSEAT_NS_OVERLAY/$dir/work"
      mount -t overlay overlay \
        -o "lowerdir=/$dir,upperdir=$OPENSEAT_NS_OVERLAY/$dir/upper,workdir=$OPENSEAT_NS_OVERLAY/$dir/work" "/$dir"
    done
  fi
  exec env container=openseat-test /lib/systemd/systemd --system --log-target=console --show-status=false
fi
if [ "$1" != start ]; then
  echo "usage: $0 start" >&2
  exit 2
fi
mkdir -p "$state"
test -s /etc/machine-id || systemd-machine-id-setup >/dev/null 2>&1
nohup setsid unshare --pid --fork --mount --cgroup "$here/boot-systemd-ns.sh" inner > "$state/boot.log" 2>&1 &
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
  exit 1
fi
echo "$pid" > "$state/systemd.pid"
# Services of the machine that systemd started on its own and the tests do not need.
nsenter -t "$pid" -m -p systemctl stop docker.service docker.socket containerd.service redis-server.service postgresql.service 'postgresql@*.service' console-getty.service 'getty@*.service' 2>/dev/null || true
echo "systemd is PID $pid; state: $(nsenter -t "$pid" -m -p systemctl is-system-running)"
