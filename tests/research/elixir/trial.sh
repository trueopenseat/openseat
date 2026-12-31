#!/usr/bin/env bash
# Builds one Mix project as docs/designs/elixir-apps.md §5 describes, runs its
# migration and starts its release, each in a transient unit of systemd with
# the properties the helper gives a build, a run and an instance. Not a test
# of the Hub: only the helper's program is used, as the first of every unit.
#
#   trial.sh ELIXIR ERLANG MIX_HOME PROJECT
#
#   ELIXIR    the program, such as /opt/elixir/1.18.4/bin/elixir
#   ERLANG    the directory with bin/erl
#   MIX_HOME  the directory with Hex and Rebar
#   PROJECT   the directory with mix.exs and mix.lock
#
# README.md lists the variables that change what is run. Needs root, systemd
# 254 or later, python3 and git. Where systemd is not the host's first process,
# scripts/boot-systemd-ns.sh boots one; it is stopped at the end.
#
# The properties are copied from crates/openseat-helper/src/unit.rs
# (`sandbox`, `compile_network`, `build_network`, `instance_network`,
# `network`, `run`). Where they change there, change them here.
set -euo pipefail

[ $# = 4 ] || { sed -n '2,14p' "$0" >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 2; }
elixir=$1 erlang=$2 mix_home=$3 source=$4
here=$(cd "$(dirname "$0")" && pwd)
top=$(cd "$here/../../.." && pwd)
helper=${OPENSEAT_TRIAL_HELPER:-$top/target/debug/openseat-helper}
[ -x "$helper" ] || { echo "no helper at $helper (cargo build -p openseat-helper)" >&2; exit 2; }
migrate=${OPENSEAT_TRIAL_MIGRATE:-}
network=${OPENSEAT_TRIAL_NETWORK:-deny}
build_uid=${OPENSEAT_TRIAL_UID:-61900}
space_uid=$((build_uid + 1))

# --- The trial's own directory. Not beneath /tmp, which the booted systemd
# has for itself.
if [ -n "${OPENSEAT_TRIAL_DIR:-}" ]; then
  dir=$OPENSEAT_TRIAL_DIR
  # Only a directory of an earlier trial is emptied.
  [ ! -e "$dir" ] || [ -e "$dir/.openseat-trial" ] || { echo "$dir exists and is no trial's" >&2; exit 2; }
  rm -rf "$dir"
  mkdir -p "$dir"
else
  dir=$(mktemp -d /var/tmp/openseat-trial.XXXXXX)
fi
chmod 755 "$dir"
touch "$dir/.openseat-trial"
log=$dir/build.log
build=$dir/build env=$dir/env
mkdir -p "$build"/{project,home,tmp} "$env" "$dir"/{proxy,bin,data,run,result}
install -m 0711 "$helper" "$dir/bin/openseat-helper"
helper=$dir/bin/openseat-helper
install -m 0644 "$here/fetch.py" "$dir/bin/fetch.py"

# --- systemd: the host's, or one in namespaces.
in=()
started=
prefix=openseat-trial-$$
network_unit=$prefix-network.service
proxy_pid=
if [ "$(cat /proc/1/comm)" != systemd ]; then
  export OPENSEAT_NS_DIR=${OPENSEAT_NS_DIR:-$dir/systemd}
  if ! [ -d "/proc/$(cat "$OPENSEAT_NS_DIR/systemd.pid" 2>/dev/null || echo none)" ]; then
    "$top/scripts/boot-systemd-ns.sh" start
    started=1
  fi
  in=(nsenter -t "$(cat "$OPENSEAT_NS_DIR/systemd.pid")" -m -p)
fi
clean() {
  "${in[@]}" systemctl stop "$prefix-*" "$network_unit" 2>/dev/null || true
  "${in[@]}" systemctl reset-failed "$prefix-*" 2>/dev/null || true
  for id in $build_uid $space_uid; do
    "${in[@]}" sh -c "rm -f /run/userdb/openseat-trial-$id.* /run/userdb/$id.*"
  done
  [ -z "$proxy_pid" ] || kill "$proxy_pid" 2>/dev/null || true
  [ -z "$started" ] || "$top/scripts/boot-systemd-ns.sh" stop
  [ -n "${OPENSEAT_TRIAL_DIR:-}" ] || rm -rf "$dir"
}
trap clean EXIT

# A unit's user needs an account (crates/openseat-helper/src/users.rs).
"${in[@]}" mkdir -p /run/userdb
for id in $build_uid $space_uid; do
  name=openseat-trial-$id
  "${in[@]}" sh -c "cat > /run/userdb/$name.user && ln -sf $name.user /run/userdb/$id.user" <<U
{"userName":"$name","uid":$id,"gid":$id,"homeDirectory":"/","shell":"/usr/sbin/nologin","disposition":"system","locked":true}
U
  "${in[@]}" sh -c "cat > /run/userdb/$name.group && ln -sf $name.group /run/userdb/$id.group" <<U
{"groupName":"$name","gid":$id,"disposition":"system"}
U
done

# --- The properties.
say() { printf '\n== %s\n' "$*"; }
result() { printf 'TRIAL|%s|%s|%s\n' "$1" "$2" "$3"; }

# The directory an interpreter is installed in, or nothing beneath /usr.
root_of() { case $1 in /usr/*) ;; */bin) dirname "$1" ;; *) echo "$1" ;; esac; }

read_only() { # PATH...: `read_only_binds`
  # OPENSEAT_TRIAL_USR: the /usr and /etc of another distribution, unpacked.
  local usr=${OPENSEAT_TRIAL_USR:-}
  props+=(-p "BindReadOnlyPaths=$usr/usr:/usr")
  local path
  for path in /bin /sbin /lib /lib64 /etc/ld.so.cache /etc/ld.so.conf /etc/ld.so.conf.d /etc/alternatives \
    /etc/resolv.conf /etc/hosts /etc/nsswitch.conf /etc/localtime /etc/R /etc/ssl /etc/ca-certificates \
    /etc/pki/ca-trust/extracted /etc/pki/tls/certs /etc/pki/tls/cert.pem /var/lib/ca-certificates; do
    if [ -n "$usr" ] && [ -e "$usr$path" ]; then
      props+=(-p "BindReadOnlyPaths=-$usr$path:$path")
    else
      props+=(-p "BindReadOnlyPaths=-$path")
    fi
  done
  for path in "$helper" "$@"; do
    case $path in "" | /usr/*) ;; *) props+=(-p "BindReadOnlyPaths=$path") ;; esac
  done
}

sandbox() { # UID MEMORY_BYTES WRITABLE...: `sandbox`
  local uid=$1 tmp=$(($2 / 6))
  shift 2
  [ $tmp -le 1073741824 ] || tmp=1073741824
  props+=(
    -p "User=$uid" -p "Group=$uid" -p NoNewPrivileges=yes -p CapabilityBoundingSet= -p AmbientCapabilities=
    -p RestrictSUIDSGID=yes -p UMask=0007
    -p "TemporaryFileSystem=/:ro" -p "TemporaryFileSystem=/tmp:rw,nosuid,nodev,size=$tmp,mode=1777"
    -p "TemporaryFileSystem=/var/tmp:rw,nosuid,nodev,size=$tmp,mode=1777"
    -p "TemporaryFileSystem=/dev/shm:rw,nosuid,nodev,noexec,size=$tmp,mode=1777"
    -p "TemporaryFileSystem=/dev/hugepages:ro,size=0"
    -p MountAPIVFS=yes -p InaccessiblePaths=/sys/fs/cgroup -p MemoryPressureWatch=off
    -p PrivateDevices=yes -p PrivateIPC=yes -p RemoveIPC=yes -p ProtectProc=invisible -p ProcSubset=pid
    -p ProtectKernelTunables=yes -p ProtectKernelModules=yes -p ProtectKernelLogs=yes
    -p ProtectControlGroups=yes -p ProtectClock=yes -p ProtectHostname=yes -p RestrictNamespaces=yes
    -p RestrictRealtime=yes -p LockPersonality=yes -p KeyringMode=private
    -p "SystemCallFilter=@system-service seccomp" -p SyslogIdentifier=openseat-project-filter
    -p "SystemCallFilter=~@keyring" -p SystemCallArchitectures=native -p SystemCallErrorNumber=EPERM
    -p KillMode=control-group -p SendSIGKILL=yes -p OOMPolicy=kill
  )
  local path
  for path in "$@"; do props+=(-p "BindPaths=$path"); done
  # The helper sets this for no build, run or instance. Set, it shows what
  # Erlang does under it.
  [ -z "${OPENSEAT_TRIAL_MDWX:-}" ] || props+=(-p MemoryDenyWriteExecute=yes)
}

limits() { # CPUS MEMORY_BYTES [PIDS]
  props+=(-p "CPUQuota=$(($1 * 100))%" -p "MemoryMax=$2" -p MemorySwapMax=0)
  [ -z "${3:-}" ] || props+=(-p "TasksMax=$3")
}

no_network() { props+=(-p PrivateNetwork=yes -p RestrictAddressFamilies=AF_UNIX); } # as `deny`
# Rust's compile phase has no loopback, and Mix 1.18 does not work so: it opens
# TCP sockets on 127.0.0.1 for its build lock and for its own messages. The
# trial's correction, EL-26: a loopback of the unit's own, and nothing else.
compile_network() {
  if [ "${OPENSEAT_TRIAL_LOOPBACK:-1}" = 0 ]; then
    no_network
    props+=(-p IPAddressDeny=any)
    return
  fi
  props+=(-p PrivateNetwork=yes -p "RestrictAddressFamilies=AF_UNIX AF_INET" -p IPAddressDeny=any
    -p IPAddressAllow=127.0.0.0/8)
}
build_network() {
  props+=(-p PrivateNetwork=yes -p "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6"
    -p IPAddressDeny=any -p IPAddressAllow=127.0.0.0/8)
}
instance_network() {
  if [ "$network" = deny ]; then no_network; return; fi
  props+=(-p "NetworkNamespacePath=/run/$prefix/net" -p "BindsTo=$network_unit" -p "After=$network_unit"
    -p "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6"
    -p IPAddressAllow=169.254.1.1 -p "IPAddressDeny=$(denied)")
}
# Link-local addresses and the host's own.
denied() { echo "169.254.0.0/16 fe80::/10 $(hostname -I 2>/dev/null)"; }

checked() { # PATH...: the arguments of `openseat-helper mounted`
  first=("$helper" mounted)
  local path
  for path in "$@"; do first+=("$(stat -c '%d:%i:%n' "$path")"); done
  first+=(--)
}

# One command of a build in a unit of its own. The helper gives one unit the
# commands one after the other; systemd makes the mounts anew for each, so
# each starts with an empty /tmp there too.
number=0
unit() { # NAME ARGUMENT_OF_systemd-run... -- COMMAND...
  number=$((number + 1))
  local name=$prefix-$number-$1.service status=0 begin=$SECONDS
  shift
  local before
  before=$(wc -c < "$log" 2>/dev/null || echo 0)
  "${in[@]}" systemd-run --quiet --collect --expand-environment=no --unit="$name" "$@" || status=$?
  tail -c "+$((before + 1))" "$log" | tail -n "${OPENSEAT_TRIAL_LINES:-12}" | cut -c1-240
  echo "-- status $status after $((SECONDS - begin)) s"
  return $status
}

memory=$((4 * 1024 * 1024 * 1024)) disk=$((10 * 1024 * 1024 * 1024))
mix=$(dirname "$elixir")/mix
real=$(readlink -f "${OPENSEAT_TRIAL_USR:-}$elixir")
real=${real#"${OPENSEAT_TRIAL_USR:-}"}
elixir_root=$(root_of "$(dirname "$real")") erlang_root=$(root_of "$erlang/bin")
compile() { # NAME COMMAND...
  local name=$1
  shift
  props=()
  sandbox "$build_uid" $memory "$build" "$env"
  read_only "$elixir_root" "$erlang_root" "$mix_home"
  limits 4 $memory
  compile_network
  local tools=("$elixir_root" "$erlang_root" "$mix_home") shown=() path
  for path in "${tools[@]}"; do [ -z "$path" ] || shown+=("$path"); done
  checked "$build" "$env" "${shown[@]}"
  local variables=(
    -E "HOME=$build/home" -E "TMPDIR=$build/tmp" -E LANG=C.UTF-8 -E MIX_ENV=prod -E HEX_OFFLINE=1
    -E "PATH=$(dirname "$elixir"):$erlang/bin:/usr/bin:/bin" -E "MIX_HOME=$mix_home"
  )
  local more
  for more in ${OPENSEAT_TRIAL_BUILD_ENV:-}; do variables+=(-E "$more"); done
  unit "$name" --service-type=oneshot -p "WorkingDirectory=$build/project" -p StandardInput=null \
    -p "StandardOutput=append:$log" -p "StandardError=append:$log" -p TimeoutStartSec=1800 -p TimeoutStopSec=2 \
    "${variables[@]}" "${props[@]}" -- "${first[@]}" watch-disk $disk "$build" "$env" -- "$@"
}

# --- Steps 1 to 4: copy, fetch, unpack.
build_project() {
  say "copy"
  tar -C "$source" --exclude=./deps --exclude=./_build --exclude=./.git --exclude=./openseat.toml -cf - . |
    tar -C "$build/project" -xf -
  touch "$log"
  if [ -n "${OPENSEAT_TRIAL_DEPS:-}" ]; then
    cp -a "$OPENSEAT_TRIAL_DEPS" "$build/project/deps"
    echo "packages taken from an earlier fetch"
  fi
  chown -R "$build_uid:$build_uid" "$build" "$env"
  if [ -z "${OPENSEAT_TRIAL_DEPS:-}" ]; then
    say "fetch (unit with the proxy)"
    python3 -I "$here/proxy.py" "$dir/proxy/proxy.sock" "$dir/proxy.log" repo.hex.pm github.com &
    proxy_pid=$!
    for _ in $(seq 50); do [ -S "$dir/proxy/proxy.sock" ] && break; sleep 0.1; done
    props=()
    sandbox "$build_uid" $memory "$build" "$env"
    read_only "$dir/proxy" "$dir/bin/fetch.py"
    limits 4 $memory
    build_network
    checked "$build" "$env" "$dir/proxy"
    proxied=()
    for name in HTTPS_PROXY https_proxy HTTP_PROXY http_proxy ALL_PROXY; do
      proxied+=(-E "$name=http://127.0.0.1:3128")
    done
    unit fetch --service-type=oneshot -p "WorkingDirectory=$build/home" -p StandardInput=null \
      -p "StandardOutput=append:$log" -p "StandardError=append:$log" -p TimeoutStartSec=1800 -p TimeoutStopSec=2 \
      -E "HOME=$build/home" -E "TMPDIR=$build/tmp" -E PATH=/usr/bin:/bin -E LANG=C.UTF-8 "${proxied[@]}" \
      -E NO_PROXY= -E no_proxy= "${props[@]}" -- \
      "${first[@]}" relay 3128 "$dir/proxy/proxy.sock" -- \
      /usr/bin/python3 -I "$dir/bin/fetch.py" "$build/project"
    kill $proxy_pid
    proxy_pid=
    echo "requests at the proxy: $(sort "$dir/proxy.log" | uniq -c | tr -s ' ' | tr '\n' ';')"
  fi

  # --- The asset tools, where the packages look for them (EL-9).
  place() { install -D -o "$build_uid" -g "$build_uid" -m 0755 "$1" "$build/project/_build/$2"; }
  machine=x64
  [ "$(uname -m)" = x86_64 ] || machine=arm64
  [ -z "${OPENSEAT_TRIAL_ESBUILD:-}" ] || place "$OPENSEAT_TRIAL_ESBUILD" "esbuild-linux-$machine"
  [ -z "${OPENSEAT_TRIAL_TAILWIND:-}" ] ||
    place "${OPENSEAT_TRIAL_TAILWIND#*=}" "tailwind-linux-$machine-${OPENSEAT_TRIAL_TAILWIND%%=*}"
  chown "$build_uid:$build_uid" "$build/project/_build" 2>/dev/null || true

  # --- Step 5: compile, with no network.
  if [ -n "${OPENSEAT_TRIAL_FIRST:-}" ]; then
    say "first: $OPENSEAT_TRIAL_FIRST"
    compile first /bin/sh -c "$OPENSEAT_TRIAL_FIRST" || true
  fi
  say "mix deps.compile"
  compile deps "$mix" deps.compile
  say "mix compile --no-deps-check"
  compile compile "$mix" compile --no-deps-check
  assets=${OPENSEAT_TRIAL_ASSETS-do deps.loadpaths --no-deps-check + assets.deploy}
  if [ -n "$assets" ]; then
    say "mix $assets"
    read -ra words <<< "$assets"
    compile assets "$mix" "${words[@]}"
  fi
  say "mix release ${OPENSEAT_TRIAL_RELEASE:-}"
  # shellcheck disable=SC2086  # no release is no argument
  compile release "$mix" release ${OPENSEAT_TRIAL_RELEASE:-} --no-deps-check --path "$env"

  # --- Step 6: the start script, and the environment read-only.
  releases=$(find "$env/releases" -name '*.rel' -printf '%f\n' | sed 's|\.rel$||')
  [ "$(wc -w <<< "$releases")" = 1 ] || { echo "not one release: $releases" >&2; exit 1; }
  # shellcheck disable=SC2016  # the script expands them
  printf '#!/bin/sh\nexec "$(dirname "$0")/%s" "$@"\n' "$releases" > "$env/bin/openseat-release"
  chmod 0755 "$env/bin/openseat-release"
  chown -R root:root "$env"
  chmod -R u=rwX,go=rX,a-w "$env"
  result build holds "release $releases, $(du -sm "$env" | cut -f1) MB, scratch $(du -sm "$build" | cut -f1) MB"
}
if [ -n "${OPENSEAT_TRIAL_BUILT:-}" ]; then
  touch "$log"
  rmdir "$env"
  cp -a "$OPENSEAT_TRIAL_BUILT" "$env"
  echo "environment taken from an earlier build"
else
  build_project
fi
[ -z "${OPENSEAT_TRIAL_BUILD_ONLY:-}" ] || exit 0

# --- The start: a run for the migration, then an instance.
chown "$space_uid:$space_uid" "$dir/data" "$dir/run"
chmod 0700 "$dir/data"
chmod 0770 "$dir/run"
chmod 0700 "$dir/result"
memory=$((2 * 1024 * 1024 * 1024))
release_tmp=${OPENSEAT_TRIAL_RELEASE_TMP-/tmp/openseat-release}
variables() { # NAME=value...: as the Hub writes them, each ended by a NUL
  # PATH as a Rust program has it; LANG is the trial's correction, EL-27.
  printf '%s\0' "PATH=$env/bin:/usr/local/bin:/usr/bin:/bin" LANG=C.UTF-8 \
    "HOME=$dir/data" "OPENSEAT_DATA_DIR=$dir/data" OPENSEAT_URL=https://hello.example.org/ \
    OPENSEAT_BASE_PATH= PHX_HOST=hello.example.org PHX_SERVER=true RELEASE_DISTRIBUTION=none ERL_CRASH_DUMP_BYTES=0 \
    "SECRET_KEY_BASE=$(head -c 48 /dev/urandom | base64 -w0)" "$@"
  [ -z "$release_tmp" ] || printf 'RELEASE_TMP=%s\0' "$release_tmp"
  # The project's own, one NAME=value on each line.
  [ -z "${OPENSEAT_TRIAL_ENV:-}" ] || tr '\n' '\0' < "$OPENSEAT_TRIAL_ENV"
}
if [ "$network" = allow ]; then
  say "network (pasta)"
  "${in[@]}" mkdir -p "/run/$prefix"
  net=/run/$prefix/net
  "${in[@]}" systemd-run --quiet --collect --unit="$network_unit" --service-type=forking \
    -p "ExecStartPre=-+/usr/bin/umount --lazy $net" -p "ExecStartPre=+/usr/bin/touch $net" \
    -p "ExecStartPre=+/usr/bin/unshare --net=$net /usr/bin/true" \
    -p "ExecStopPost=-+/usr/bin/umount --lazy $net" -p "ExecStopPost=-+/usr/bin/rm -f $net" \
    -p StandardInput=null -p NoNewPrivileges=yes -p "CapabilityBoundingSet=CAP_NET_ADMIN CAP_SYS_ADMIN" \
    -p AmbientCapabilities= -p UMask=0077 -p DevicePolicy=closed -p "DeviceAllow=/dev/net/tun rw" \
    -p ProtectClock=yes -p ProtectHostname=yes -p RestrictRealtime=yes -p RestrictSUIDSGID=yes \
    -p LockPersonality=yes -p MemoryDenyWriteExecute=yes -p "SystemCallFilter=@system-service @mount setns" \
    -p SystemCallArchitectures=native -p SystemCallErrorNumber=EPERM \
    -p "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK" -p "IPAddressDeny=$(denied)" \
    -p MemoryMax=128M -p MemorySwapMax=0 -p TasksMax=16 -p TimeoutStartSec=20 -p TimeoutStopSec=5 -- \
    /usr/bin/pasta --config-net --netns "$net" --runas 0:0 -t none -u none -T none -U none --no-map-gw \
    --dns-forward 169.254.1.1 --quiet
  echo "the namespace is connected"
fi
if [ -n "$migrate" ]; then
  say "migration: $migrate (a run)"
  variables > "$dir/run.env"
  props=()
  sandbox "$space_uid" $memory "$dir/data"
  read_only "$env"
  limits 1 $memory 256
  instance_network
  checked "$env" "$dir/data"
  # `--wait` for a unit that ends: a run has RemainAfterExit=no. The step that
  # leaves the run's result (ExecStopPost) belongs to the helper and is left out.
  if unit migrate --wait --service-type=exec -p "WorkingDirectory=$dir/data" -p "StandardInput=file:$dir/run.env" \
    -p "StandardOutput=append:$log" -p "StandardError=append:$log" -p RuntimeMaxSec=600 -p TimeoutStopSec=10 \
    "${props[@]}" -- "${first[@]}" launch -- "$env/bin/openseat-release" eval "$migrate"; then
    result migration holds "status 0"
  else
    result migration fails "see above"
    [ -n "${OPENSEAT_TRIAL_GO_ON:-}" ] || exit 1
  fi
fi

say "instance"
socket=$dir/run/app.sock name=$prefix-instance.service
variables "OPENSEAT_SOCKET=$socket" > "$dir/instance.env"
props=()
sandbox "$space_uid" $memory "$dir/data" "$dir/run"
read_only "$env"
limits 1 $memory 256
instance_network
checked "$env" "$dir/data" "$dir/run"
"${in[@]}" systemd-run --quiet --expand-environment=no --unit="$name" --service-type=exec --remain-after-exit \
  -p "WorkingDirectory=$dir/data" -p "StandardInput=file:$dir/instance.env" -p "StandardOutput=append:$dir/app.log" \
  -p "StandardError=append:$dir/app.log" -p TimeoutStopSec=2 "${props[@]}" -- \
  "${first[@]}" launch -- "$env/bin/openseat-release" start
answer=$(python3 -I - "$socket" "${OPENSEAT_TRIAL_PATH:-/}" <<'P'
import socket, sys, time
begin = time.monotonic()
while time.monotonic() - begin < 30:
    try:
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(10)
            s.connect(sys.argv[1])
            s.sendall(f"GET {sys.argv[2]} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".encode())
            data = b""
            while more := s.recv(65536):
                data += more
        print(f"{data.split(chr(13).encode())[0].decode()}, {len(data)} bytes, after {time.monotonic() - begin:.1f} s")
        break
    except OSError:
        time.sleep(0.05)
else:
    print("no answer")
P
)
main=$("${in[@]}" systemctl show -P MainPID "$name")
if [ "$main" != 0 ] && [ "$answer" != "no answer" ]; then
  result instance holds "$answer; socket $(stat -c '%a' "$socket"); $("${in[@]}" grep VmRSS "/proc/$main/status" | tr -s '\t ' ' ')"
  say "every writable place of the unit, at rest"
  inside=("${in[@]}" nsenter -t "$main" -m)
  for place in "$dir/data" "$dir/run" /tmp /var/tmp /dev/shm; do
    echo "$place: $("${inside[@]}" /usr/bin/find "$place" -mindepth 1 -printf '%P(%m,%s) ')"
  done
  if [ -n "$release_tmp" ]; then
    # shellcheck disable=SC2016  # the shell inside expands them
    "${inside[@]}" /bin/sh -c 'cat "$1"/*.config 2>/dev/null | grep -c secret_key_base' - "$release_tmp" |
      sed 's/^/lines with the secret in RELEASE_TMP: /' || true
  fi
  if [ -n "${OPENSEAT_TRIAL_INSPECT:-}" ]; then
    say "inspect"
    MAIN=$main DIR=$dir IN="${in[*]}" bash -c "$OPENSEAT_TRIAL_INSPECT" || true
  fi
  begin=$(date +%s%N)
  "${in[@]}" systemctl kill --signal=TERM --kill-whom=main "$name"
  for _ in $(seq 200); do [ "$("${in[@]}" systemctl show -P MainPID "$name")" = 0 ] && break; sleep 0.05; done
  echo "ended $((($(date +%s%N) - begin) / 1000000)) ms after SIGTERM:" \
    "$("${in[@]}" systemctl show -P Result -P ExecMainStatus "$name" | tr '\n' ' ')"
else
  result instance fails "$answer; $("${in[@]}" systemctl show -P Result -P ExecMainStatus "$name" | tr '\n' ' ')"
fi
say "the application's log"
tail -n "${OPENSEAT_TRIAL_LINES:-12}" "$dir/app.log" | cut -c1-300
