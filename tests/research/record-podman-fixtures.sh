#!/usr/bin/env bash
# Records the answers of Podman's API that the libpod client's tests read
# (piece 4.3-C, C72): the fifteen calls of the client, the answer to a
# create naming an absent image, the create and inspect of a container
# whose network is allowed (pasta), and the create and inspect of a
# maintenance container with the kind's own body (C120(1): the roots'
# masks, a category bound beneath one, `notmpcopyup`), with checks of
# what that container sees. For C123(1) and C122(9), the `inspect` of an
# instance and of a maintenance container at `created`, after
# `POST /containers/{id}/init` (`initialized`) and once started; the same
# for a maintenance container under the set-up's configuration file; and a
# control with a default mount (`mounts.conf`). For C127(6), an instance
# and a maintenance container made from an image whose user database
# gives the instance's id and root other homes: once initialised, `HOME`
# must be the body's (checked, not recorded). Not a test of the Hub: nothing of the Hub
# is built or run. The requests are made with curl, as the Hub's user,
# over the runtime's socket set up as in Step 0b, and are exactly the
# requests the client makes, so that its tests can compare them.
#
#   sudo tests/research/record-podman-fixtures.sh
#       Run as root on a disposable, normally booted Ubuntu 24.04 (the
#       research workflow's runners). It creates users, changes
#       /etc/subuid, installs packages and files under /usr/lib/openseat
#       and /var/lib/openseat-podman. Each answer is printed between the
#       lines
#           ===== FIXTURE <file> BEGIN
#           ===== FIXTURE <file> END
#       and all of them, with a manifest, as one base64 tar.gz between
#           ===== FIXTURES BASE64 BEGIN
#           ===== FIXTURES BASE64 END
#       Each check prints a line "CHECK ok <step>: ..." or
#       "CHECK FAIL <step> (line N): ..."; with any FAIL the recorder
#       prints no base64 block and exits 1 (C122(8)). Before the block, the
#       kernel's release and the host's names are replaced by placeholders
#       in every answer, and the answers are searched for the runner's
#       addresses, interface names, host names and user names; a find is a
#       FAIL (C123(9)).
#
#   tests/research/record-podman-fixtures.sh --extract <job log> <dir>
#       Takes the tar.gz block out of a saved job log (the timestamps a
#       GitHub log puts before each line are removed) and copies its files
#       into <dir>, normally crates/openseat-exec/tests/fixtures/podman/4.9.3.
#       Only the names of ACCEPTED, each a plain file, are taken; any other
#       member (another name, a directory but the archive's own `./`, a
#       link, a device) refuses the whole block and nothing is copied.
#       Then list the recorded names in `RECORDED` of
#       crates/openseat-exec/tests/podman_api.rs (`create-maint` and
#       `inspect-maint` included: the tests then compare the recorded
#       maintenance answer in place of the assumed one).

set -u
export LC_ALL=C

# The files the recorder writes, and the only ones --extract takes.
ACCEPTED="ping.json info.json version.json image-inspect.json images.json tag.json untag.json
  create.json start.json stop.json kill.json wait.json inspect.json list.json delete.json
  create-absent-image.json create-network.json inspect-network.json create-maint.json
  inspect-maint.json inspect-created.json init.json inspect-initialized.json
  inspect-maint-initialized.json inspect-maint-started.json
  inspect-maint-conf-created.json inspect-maint-conf-initialized.json inspect-maint-conf-started.json
  inspect-default-mount-created.json inspect-default-mount-initialized.json
  inspect-default-mount-started.json manifest.json"

if [ "${1:-}" = "--extract" ]; then
  [ $# -eq 3 ] || { echo "usage: $0 --extract <job log> <dir>" >&2; exit 2; }
  log=$2; dir=$3
  [ -d "$dir" ] || { echo "$dir is not a directory" >&2; exit 2; }
  tmp=$(mktemp -d) || exit 1
  trap 'rm -rf "$tmp"' EXIT
  sed -E 's/^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z //' "$log" \
    | sed -n '/^===== FIXTURES BASE64 BEGIN$/,/^===== FIXTURES BASE64 END$/p' \
    | sed '1d;$d' | base64 -d > "$tmp/block.tgz" && tar -tzf "$tmp/block.tgz" > "$tmp/names" \
    && tar -tvzf "$tmp/block.tgz" > "$tmp/long" \
    || { echo "no complete block of fixtures in $log" >&2; exit 1; }
  [ "$(wc -l < "$tmp/names")" = "$(wc -l < "$tmp/long")" ] || { echo "a member's name holds a new line" >&2; exit 1; }
  take=()
  while IFS= read -r name <&3 && IFS= read -r long <&4; do
    type=${long:0:1}
    if [ "$name" = ./ ] && [ "$type" = d ]; then continue; fi
    bare=${name#./}
    known=
    for accepted in $ACCEPTED; do [ "$bare" = "$accepted" ] && known=1; done
    [ -n "$known" ] || { echo "refused: the block holds \`$name\`, which is not a fixture's name" >&2; exit 1; }
    [ "$type" = - ] || { echo "refused: \`$name\` is not a plain file" >&2; exit 1; }
    take+=("$name")
  done 3< "$tmp/names" 4< "$tmp/long"
  [ ${#take[@]} -gt 0 ] || { echo "the block holds no fixture" >&2; exit 1; }
  mkdir "$tmp/x"
  tar -xzf "$tmp/block.tgz" -C "$tmp/x" --no-same-owner --no-same-permissions -- "${take[@]}" \
    || { echo "the block cannot be unpacked" >&2; exit 1; }
  for name in "${take[@]}"; do
    f=$tmp/x/${name#./}
    [ -f "$f" ] && [ ! -L "$f" ] || { echo "refused: \`$name\` did not unpack as a plain file" >&2; exit 1; }
  done
  for name in "${take[@]}"; do cp -- "$tmp/x/${name#./}" "$dir/${name#./}"; done
  echo "copied into $dir:"
  for name in "${take[@]}"; do echo "  ${name#./}"; done
  exit 0
fi

# --dry-run <socket> <image id>: against a stand-in server on <socket>,
# with no set-up and no Podman; for checking this script itself.
DRY=
if [ "${1:-}" = "--dry-run" ]; then
  [ $# -eq 3 ] || { echo "usage: $0 --dry-run <socket> <image id>" >&2; exit 2; }
  DRY=1
elif [ "$(id -u)" != 0 ]; then
  echo "run as root" >&2
  exit 2
fi

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
ARCH=$(uname -m)
HUB=openseat
RT=openseat-runtime
SUB_START=1000000
SUB_COUNT=65536
SOCKDIR=/run/openseat-podman
SOCK=$SOCKDIR/podman.sock
PREFIX=/v4.0.0/libpod
REFERENCE=docker.io/library/alpine:3.20
KEEP=localhost/openseat/keep
SHIM=/usr/lib/openseat/shim
SECCOMP=/usr/lib/openseat/seccomp.json
TEMPLATE=$ROOT/crates/openseat-exec/tests/fixtures/podman/4.9.3/create-instance.json
# A maintenance container's body as the kind makes it (`shim maint mkdir`
# of a space's directory, the category `data/spaces` mounted beneath the
# masked roots): the reference the client's tests compare `create_body`
# with.
MTEMPLATE=$ROOT/crates/openseat-exec/tests/fixtures/podman/4.9.3/maint-body.json
WORK=$(mktemp -d /tmp/os-rec.XXXXXX)
chmod 755 "$WORK"
OUT=$WORK/fixtures
mkdir -p "$OUT"
CLEAN_PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

ruid() { id -u "$RT"; }
asrt() {
  local u
  u=$(ruid)
  (cd / && sudo -u "$RT" env -i PATH="$CLEAN_PATH" HOME="/var/lib/$RT" USER="$RT" LOGNAME="$RT" \
    XDG_RUNTIME_DIR="/run/user/$u" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$u/bus" "$@")
}
pm() { asrt podman "$@"; }
ashub() { (cd / && sudo -u "$HUB" env -i PATH="$CLEAN_PATH" HOME=/ "$@"); }
usys() { env -i PATH="$CLEAN_PATH" systemctl --user -M "$RT@" "$@"; }
# One path segment or query value, encoded as the client encodes it:
# everything but A-Z a-z 0-9 - . _ ~ as %XX.
enc() { jq -rn --arg v "$1" '$v | @uri'; }
die() { echo "record: $*" >&2; exit 1; }

NAME=$(jq -r .name "$TEMPLATE")
HUBLABEL=$(jq -r '.labels["openseat.hub"]' "$TEMPLATE")
ABSENT=0000000000000000000000000000000000000000000000000000000000000000

# The API service's unit. `plain`: Podman as installed. `conf`: as the
# set-up's step 9 starts it (C113, C115(4)): CONTAINERS_CONF naming the
# set-up's file and an empty mounts file (see conf_files).
write_unit() {
  local env='' args=''
  if [ "$1" = conf ]; then
    env="Environment=CONTAINERS_CONF=$SETUP_CONF"
    args="--default-mounts-file=$SETUP_MOUNTS "
  fi
  printf '[Unit]\nDescription=Podman API for the Hub\n\n[Service]\nType=exec\nKillMode=process\nDelegate=true\n%s\nExecStart=/usr/bin/podman %ssystem service --time=0 unix://%s\nExecStartPost=/bin/sh -c "for i in $(seq 1 100); do [ -S %s ] && chmod 0666 %s && exit 0; sleep 0.1; done; exit 1"\n\n[Install]\nWantedBy=default.target\n' \
    "$env" "$args" "$SOCK" "$SOCK" "$SOCK" > "/var/lib/$RT/.config/systemd/user/os-rec-podman.service"
  chown "$RT:$RT" "/var/lib/$RT/.config/systemd/user/os-rec-podman.service"
  usys daemon-reload
}
# The service restarted with the unit $1, its socket waited for.
restart_service() {
  write_unit "$1"
  rm -f "$SOCK"
  usys restart os-rec-podman.service || die "the API service did not restart ($1)"
  for _ in $(seq 1 50); do [ -S "$SOCK" ] && return 0; sleep 0.2; done
  die "the API service's socket did not come back ($1)"
}

# The set-up's own configuration file (C113, C115(4)), the smallest part
# of the set-up that gives it: the text step 9 of the printed set-up
# writes, taken from the Hub's source (`step_containers_conf` in
# crates/openseat-hub/src/containers.rs) with its three variables filled
# from the constants it names, at the set-up's own paths; and its empty
# mounts file. Nothing else of the set-up is applied: the API service here
# is the recorder's own, started as the set-up's drop-in starts
# podman.service (write_unit conf).
const_of() { # const_of FILE NAME: the value of `const NAME: &str = "...";`
  sed -n -E "s/^(pub )?const $2: &str = \"(.*)\";\$/\2/p" "$1" | head -n 1
}
TYPES_RS=$ROOT/crates/openseat-types/src/podman.rs
HUB_RS=$ROOT/crates/openseat-hub/src/containers.rs
SETUP_CONF=$(const_of "$TYPES_RS" CONTAINERS_CONF)
SETUP_MOUNTS=$(const_of "$TYPES_RS" MOUNTS_FILE)
CANARY_KEY=$(const_of "$TYPES_RS" CONF_CANARY_KEY)
CANARY_VALUE=$(const_of "$TYPES_RS" CONF_CANARY_VALUE)
[ -n "$SETUP_CONF" ] && [ -n "$SETUP_MOUNTS" ] && [ -n "$CANARY_KEY" ] && [ -n "$CANARY_VALUE" ] \
  || { echo "record: the set-up's constants are not found in $TYPES_RS" >&2; exit 1; }
conf_files() {
  local mark text
  mark=$(const_of "$HUB_RS" SETUP_MARK)
  text=$(awk '/write_file "\$CONTAINERS_CONF" 0644 <<EOF$/ { on = 1; next } on && /^EOF$/ { exit } on { print }' "$HUB_RS")
  [ -n "$mark" ] && [ -n "$text" ] || die "step 9's containers.conf is not found in $HUB_RS"
  text=${text//'$SETUP_MARK'/$mark}
  text=${text//'$CONF_CANARY_KEY'/$CANARY_KEY}
  text=${text//'$CONF_CANARY_VALUE'/$CANARY_VALUE}
  case $text in *'$'*) die "step 9's containers.conf holds a variable the recorder does not fill" ;; esac
  install -d -m 0755 "$(dirname "$SETUP_CONF")"
  printf '%s\n' "$text" > "$SETUP_CONF"
  : > "$SETUP_MOUNTS"
  chmod 0644 "$SETUP_CONF" "$SETUP_MOUNTS"
  echo "the set-up's configuration file, as step 9 writes it:"
  sed 's/^/  | /' "$SETUP_CONF"
}

########################################################################
setup() {
echo "================ set-up (as Step 0b's sections V, U and A) ================"
DEBIAN_FRONTEND=noninteractive apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
  podman uidmap slirp4netns passt crun jq gcc libc6-dev curl dbus-user-session >/dev/null \
  || die "packages not installed"
dpkg-query -W -f='${Package}=${Version}\n' podman crun conmon passt

getent passwd "$HUB" >/dev/null || useradd --system --no-create-home --home-dir /var/lib/openseat --shell /usr/sbin/nologin "$HUB"
getent passwd "$RT" >/dev/null || useradd --system --create-home --home-dir "/var/lib/$RT" --shell /usr/sbin/nologin "$RT"
chmod 0700 "/var/lib/$RT"
grep -q "^$RT:" /etc/subuid || usermod --add-subuids "$SUB_START-$((SUB_START + SUB_COUNT - 1))" --add-subgids "$SUB_START-$((SUB_START + SUB_COUNT - 1))" "$RT"
# U0: the runner's /etc/environment would give the user manager another
# user's runtime directory.
sed -i -E '/^(XDG_|DBUS_)/d' /etc/environment
loginctl enable-linger "$RT"
for _ in $(seq 1 30); do [ -S "/run/user/$(ruid)/bus" ] && break; sleep 1; done
pm pull -q "$REFERENCE" >/dev/null || die "cannot pull $REFERENCE"

install -d -m 0750 -o "$RT" -g "$HUB" "$SOCKDIR"
units=/var/lib/$RT/.config/systemd/user
install -d -o "$RT" -g "$RT" "/var/lib/$RT/.config" "/var/lib/$RT/.config/systemd" "$units"
write_unit plain
usys enable --now os-rec-podman.service || die "the API service did not start"
sleep 2

# The shim's stand-in: runs what follows `--`.
cat > "$WORK/shim.c" <<'CEOF'
#include <stdio.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
  for (int i = 1; i < argc; i++)
    if (strcmp(argv[i], "--") == 0 && i + 1 < argc) { execv(argv[i + 1], argv + i + 1); perror("exec"); return 127; }
  return 0;
}
CEOF
install -d -m 0755 /usr/lib/openseat
gcc -static -O2 -o "$SHIM" "$WORK/shim.c" || die "no shim"
chmod 0755 "$SHIM"
# The Hub's filter (C101), as Step 0b made it.
jq '.syscalls |= map(.names |= map(select(. != "unshare" and . != "clone" and . != "clone3")))
  | .syscalls |= map(select((.names | length) > 0))
  | .syscalls += [
      {"names": ["unshare"], "action": "SCMP_ACT_ERRNO", "errnoRet": 1},
      {"names": ["clone3"], "action": "SCMP_ACT_ERRNO", "errnoRet": 38},
      {"names": ["clone"], "action": "SCMP_ACT_ALLOW", "args": [{"index": 0, "value": 268435456, "valueTwo": 0, "op": "SCMP_CMP_MASKED_EQ"}]}
    ]' /usr/share/containers/seccomp.json > "$SECCOMP" || die "no filter"
chmod 0644 "$SECCOMP"
# Every source the instance's body mounts: directories, and the log file.
for path in $(jq -r '.mounts[] | select(.type == "bind" and .source != "@SHIM@") | .source' "$TEMPLATE"); do
  case "$path" in
    *.log) install -d -m 0755 "$(dirname "$path")"; install -m 0666 /dev/null "$path" ;;
    *) install -d -m 0755 "$path" ;;
  esac
done

IMAGE=$(pm image inspect -f '{{.Id}}' "$REFERENCE") || die "no image id"
VERSION=$(pm version -f '{{.Server.Version}}' 2>/dev/null || pm version -f '{{.Client.Version}}')
pm rm -f "$NAME" >/dev/null 2>&1
}

if [ -n "$DRY" ]; then
  SOCK=$2
  IMAGE=$3
  VERSION=dry-run
  ashub() { (cd / && "$@"); }
else
  setup
fi
echo "podman $VERSION on $ARCH; image $IMAGE"

# The recorder's checks (C122(8)): each prints one line; a FAIL names the
# step and the line of this script, and the run ends with exit 1 and no
# block of fixtures.
FAILED=0
need() { # need STEP WHAT GOT WANT
  if [ "$3" = "$4" ]; then
    echo "CHECK ok $1: $2: $3"
  else
    echo "CHECK FAIL $1 (line ${BASH_LINENO[0]}): $2: got '$3', want '$4'"
    FAILED=$((FAILED + 1))
  fi
}
status_of() { jq -r '.response.status' "$OUT/$1.json"; }
# Annotation keys of a recorded inspect answer, sorted, comma-separated.
annotations_of() { jq -r '.response.body.Config.Annotations // {} | keys | join(",")' "$OUT/$1.json"; }
has_annotation() { # has_annotation FIXTURE KEY: yes or no
  jq -r --arg k "$2" 'if (.response.body.Config.Annotations // {} | has($k)) then "yes" else "no" end' "$OUT/$1.json"
}

# What a container sees, as yes, no or a count; nothing of the files.
SEEN='
yn() { if "$@" >/dev/null 2>&1; then echo yes; else echo no; fi; }
echo "resolv.conf present: $(yn test -e /etc/resolv.conf)"
echo "nameserver is 169.254.1.1 alone: $(yn sh -c "grep ^nameserver /etc/resolv.conf | grep -qvx \"nameserver 169.254.1.1\" && exit 1; grep -qx \"nameserver 169.254.1.1\" /etc/resolv.conf")"
echo "search line present: $(yn grep -q ^search /etc/resolv.conf)"
echo "host.containers.internal in hosts: $(yn grep -q host.containers.internal /etc/hosts)"
echo "other hosts lines: $(grep -v -e "^#" -e "^$" -e host.containers.internal -e "^127\.0\.0\.1 " -e "^::1 " /etc/hosts 2>/dev/null | wc -l)"
echo "user: $(id -u):$(id -g)"
echo "environment names: $(env | sed "s/=.*//" | sort | tr "\n" " ")"
'

# What was applied to a running container, compared on the host and
# printed as yes or no only (4.3-C's third review, A5): the limits the
# inspect answer shows are what Podman stored, not what the kernel
# enforces. $1 is the container's name.
yesno() { if [ "$1" = "$2" ] && [ -n "$1" ]; then echo yes; else echo no; fi; }
service_limit() { # $1: the line's start in /proc/<pid>/limits; prints the hard limit
  local pid
  pid=$(usys show -p MainPID --value os-rec-podman.service 2>/dev/null)
  [ -n "$pid" ] && [ "$pid" != 0 ] || return 0
  awk -v k="$1" 'index($0, k) == 1 { n = split(substr($0, length(k) + 1), w, " ");
    print (w[2] == "unlimited" ? "18446744073709551615" : w[2]) }' "/proc/$pid/limits"
}
container_limit() { # $1: container, $2: the line's start; prints "soft hard"
  pm exec "$1" cat /proc/1/limits 2>/dev/null | awk -v k="$2" 'index($0, k) == 1 {
    n = split(substr($0, length(k) + 1), w, " ");
    for (i = 1; i <= 2; i++) if (w[i] == "unlimited") w[i] = "18446744073709551615";
    print w[1] " " w[2] }'
}
applied() {
  local c=$1 nofile nproc
  nofile=$(service_limit "Max open files")
  nproc=$(service_limit "Max processes")
  echo "open files limit of the first process is the service's hard limit: $(yesno "$(container_limit "$c" "Max open files")" "$nofile $nofile")"
  echo "process limit of the first process is the service's hard limit: $(yesno "$(container_limit "$c" "Max processes")" "$nproc $nproc")"
  echo "OOM score of the first process is 500: $(yesno "$(pm exec "$c" cat /proc/1/oom_score_adj 2>/dev/null)" "$(jq -r .oom_score_adj "$TEMPLATE")")"
  echo "seccomp filter on the first process: $(yesno "$(pm exec "$c" grep -c '^Seccomp:[[:space:]]*2$' /proc/1/status 2>/dev/null)" 1)"
  echo "memory.max is the plan's: $(yesno "$(pm exec "$c" cat /sys/fs/cgroup/memory.max 2>/dev/null)" "$(jq -r .resource_limits.memory.limit "$TEMPLATE")")"
  echo "memory.swap.max is 0 (no swap beyond the memory): $(yesno "$(pm exec "$c" cat /sys/fs/cgroup/memory.swap.max 2>/dev/null)" 0)"
  echo "pids.max is the plan's: $(yesno "$(pm exec "$c" cat /sys/fs/cgroup/pids.max 2>/dev/null)" "$(jq -r .resource_limits.pids.limit "$TEMPLATE")")"
  echo "cpu.max is the plan's: $(yesno "$(pm exec "$c" cat /sys/fs/cgroup/cpu.max 2>/dev/null)" "$(jq -r '"\(.resource_limits.cpu.quota) \(.resource_limits.cpu.period)"' "$TEMPLATE")")"
}
# The service's hard limits, kept in an inspect fixture for `drift`'s test
# (`observed.service_limits`): two numbers, nothing of the runner's name.
keep_service_limits() {
  local file=$OUT/$1.json nofile nproc
  nofile=$(service_limit "Max open files")
  nproc=$(service_limit "Max processes")
  [ -n "$nofile" ] && [ -n "$nproc" ] || { echo "service limits: not read"; return 0; }
  jq --argjson f "$nofile" --argjson p "$nproc" '.observed.service_limits = {open_files: $f, processes: $p}' \
    "$file" > "$file.tmp" && mv "$file.tmp" "$file"
}

# The create body: the template ($2, the instance's by default) with its
# placeholders filled.
body_for() {
  jq --arg image "$1" --arg shim "$SHIM" --arg seccomp "$SECCOMP" '
    walk(if . == "@IMAGE@" then $image elif . == "@SHIM@" then $shim
         elif . == "@SECCOMP@" then $seccomp else . end)' "${2:-$TEMPLATE}"
}
body_for "$IMAGE" > "$WORK/create.json"
# The limits are sent as 18446744073709551615 (Go reads it as -1, the
# service's own limit). A jq that rounds large numbers would change it.
grep -q 18446744073709551615 "$WORK/create.json" \
  || die "jq changed the number of the limits in the create body"
body_for "$ABSENT" > "$WORK/create-absent.json"
# The same instance with the network allowed: what `create_body` makes for
# `Net::Pasta` (C92's options; the test compares the two).
body_for "$IMAGE" | jq '.netns = {nsmode: "pasta"}
  | .network_options = {pasta: ["-t","none","-u","none","-T","none","-U","none","--no-map-gw","--dns-forward","169.254.1.1"]}
  | .dns_server = ["169.254.1.1"]' > "$WORK/create-network.json"
body_for "$IMAGE" "$MTEMPLATE" > "$WORK/create-maint.json"
grep -q 18446744073709551615 "$WORK/create-maint.json" \
  || die "jq changed the number of the limits in the maintenance body"
mkdir -p "$WORK/raw"
[ -n "$DRY" ] || chown "$HUB" "$WORK/raw"
chmod 0644 "$WORK"/*.json

########################################################################
# record <file> <call> <args as JSON> <method> <target> [<body file>]
record() {
  local file=$1 call=$2 args=$3 method=$4 target=$5 body=${6:-}
  local raw=$WORK/raw/$file status
  local data=()
  [ -n "$body" ] && data=(-H 'Content-Type: application/json' --data-binary "@$body")
  status=$(ashub curl -sS -m 60 -X "$method" --unix-socket "$SOCK" -D "$raw.head" -o "$raw.body" \
    -w '%{http_code}' "${data[@]}" "http://d$target") || status=0
  local request
  if [ -n "$body" ]; then
    request=$(jq -c --arg m "$method" --arg t "$target" '{method: $m, target: $t, body: .}' "$body")
  else
    request=$(jq -cn --arg m "$method" --arg t "$target" '{method: $m, target: $t, body: null}')
  fi
  # The headers, but the date and the length, which differ every time.
  local headers
  headers=$(tr -d '\r' < "$raw.head" | sed '1d;/^$/d' \
    | jq -R -s 'split("\n") | map(select(length > 0) | capture("^(?<key>[^:]+):[ ]*(?<value>.*)$"))
                | map(select((.key | ascii_downcase) as $k | $k != "date" and $k != "content-length"))
                | from_entries')
  local response
  if [ -s "$raw.body" ] && jq -e . "$raw.body" >/dev/null 2>&1; then
    response=$(jq -c --argjson s "$status" --argjson h "$headers" '{status: $s, headers: $h, body: .}' "$raw.body")
  else
    response=$(jq -cn --argjson s "$status" --argjson h "$headers" --rawfile t "$raw.body" \
      'if $t == "" then {status: $s, headers: $h} else {status: $s, headers: $h, text: $t} end')
  fi
  jq -n --arg note "Recorded from Podman $VERSION on $ARCH by tests/research/record-podman-fixtures.sh." \
    --arg call "$call" --argjson args "$args" --argjson request "$request" --argjson response "$response" \
    '{source: "recorded", note: $note, call: $call, args: $args, request: $request, response: $response}' \
    > "$OUT/$file.json"
  # A runner's own name is not kept.
  if [ "$file" = info ]; then
    jq '.response.body.host.hostname = "recorded-runner"' "$OUT/$file.json" > "$OUT/$file.tmp" && mv "$OUT/$file.tmp" "$OUT/$file.json"
  fi
  placeholders "$OUT/$file.json"
  [ -s "$OUT/$file.json" ] || echo "record: the answer of $file could not be written" >&2
  echo "===== FIXTURE $file.json BEGIN"
  cat "$OUT/$file.json"
  echo "===== FIXTURE $file.json END"
}

# C123(9): the kernel's release (it names the runner's provider), the
# kernel's build string and the host's names, wherever they appear in an
# answer, become placeholders.
KREL=$(uname -r)
KBUILD=$(uname -v)
HOSTNAMES=$( { hostname; hostname -s; hostname -f; } 2>/dev/null | sort -u | awk 'length($0) >= 3')
placeholders() {
  local names
  names=$(printf '%s\n' "$HOSTNAMES" | jq -R . | jq -s .)
  jq --arg krel "$KREL" --arg kbuild "$KBUILD" --argjson names "$names" '
    def lit($from; $to): if $from == "" then . else split($from) | join($to) end;
    walk(if type == "string" then
           lit($krel; "recorded-kernel") | lit($kbuild; "recorded-kernel-build")
           | reduce $names[] as $n (.; lit($n; "recorded-runner"))
         else . end)' "$1" > "$1.tmp" && mv "$1.tmp" "$1"
}

echo "================ the answers ================"
record ping ping '{}' GET "$PREFIX/_ping"
record info info '{}' GET "$PREFIX/info"
record version version '{}' GET "$PREFIX/version"
record image-inspect image_inspect "$(jq -cn --arg n "$REFERENCE" '{name: $n}')" \
  GET "$PREFIX/images/$(enc "$REFERENCE")/json"
record images images '{}' GET "$PREFIX/images/json"
tagargs=$(jq -cn --arg i "$IMAGE" --arg r "$KEEP" '{image: $i, repo: $r, tag: $i}')
record tag tag "$tagargs" POST "$PREFIX/images/$IMAGE/tag?repo=$(enc "$KEEP")&tag=$IMAGE"
record untag untag "$tagargs" POST "$PREFIX/images/$IMAGE/untag?repo=$(enc "$KEEP")&tag=$IMAGE"
record create create "$(jq -cn --arg i "$IMAGE" '{image: $i}')" POST "$PREFIX/containers/create" "$WORK/create.json"
idargs=$(jq -cn --arg n "$NAME" '{id: $n}')
# C123(1): the same container at `created`, at `initialized` and started
# (inspect.json).
record inspect-created inspect "$idargs" GET "$PREFIX/containers/$NAME/json"
record init init "$idargs" POST "$PREFIX/containers/$NAME/init"
need instance-init "init answers 204" "$(status_of init)" 204
record inspect-initialized inspect "$idargs" GET "$PREFIX/containers/$NAME/json"
record start start "$idargs" POST "$PREFIX/containers/$NAME/start"
sleep 1
record inspect inspect "$idargs" GET "$PREFIX/containers/$NAME/json"
echo "================ an instance's annotations and state, by state ================"
for f in inspect-created inspect-initialized inspect; do
  echo "$f: state $(jq -r '.response.body.State.Status // "absent"' "$OUT/$f.json"); annotations: $(annotations_of "$f")"
done
# What content sees of the host's files (finding 8), in the log only and
# only as yes or no: never the runner's hosts lines, resolver or addresses.
echo "================ /etc/resolv.conf and /etc/hosts, no network ================"
[ -n "$DRY" ] || pm exec "$NAME" /bin/sh -c "$SEEN"
echo "================ what was applied, no network ================"
[ -n "$DRY" ] || { applied "$NAME"; keep_service_limits inspect; }
filters=$(jq -cn --arg l "openseat.hub=$HUBLABEL" '{label: [$l]}')
record list list "$(jq -cn --arg v "$HUBLABEL" '{key: "openseat.hub", value: $v}')" \
  GET "$PREFIX/containers/json?all=true&filters=$(enc "$filters")"
record stop stop "$(jq -cn --arg n "$NAME" '{id: $n, grace_seconds: 2}')" POST "$PREFIX/containers/$NAME/stop?timeout=2"
# Running again, to be killed and waited for.
ashub curl -sS -o /dev/null -X POST --unix-socket "$SOCK" "http://d$PREFIX/containers/$NAME/start"
sleep 1
record kill kill "$(jq -cn --arg n "$NAME" '{id: $n, signal: 9}')" POST "$PREFIX/containers/$NAME/kill?signal=9"
record wait wait "$idargs" POST "$PREFIX/containers/$NAME/wait?condition=exited"
record delete delete "$idargs" DELETE "$PREFIX/containers/$NAME?force=true"
record create-absent-image create "$(jq -cn --arg i "$ABSENT" '{image: $i}')" \
  POST "$PREFIX/containers/create" "$WORK/create-absent.json"

# The network allowed (finding 3 of 4.3-C's review): the same instance,
# made, started, inspected and removed; the resolver it used, in the log.
record create-network create "$(jq -cn --arg i "$IMAGE" '{image: $i, network: "pasta"}')" \
  POST "$PREFIX/containers/create" "$WORK/create-network.json"
ashub curl -sS -o /dev/null -X POST --unix-socket "$SOCK" "http://d$PREFIX/containers/$NAME/start"
sleep 2
record inspect-network inspect "$idargs" GET "$PREFIX/containers/$NAME/json"
# pasta's arguments, as the host's process list has them, for the test of
# the network's options: without the program, without `--netns` and its
# path. Only the words of the body's options (`spec::PASTA_OPTIONS`) and
# `--config-net` are kept; any other word (an address, an interface or
# host name, a path) becomes `<removed>`, so nothing of the runner is kept.
pasta_command=$(ps -eo args= | grep -E '^(/usr/bin/)?pasta( |$)' | head -n 1)
pasta_arguments=$(printf '%s' "$pasta_command" | jq -Rs '
  ["--config-net", "-t", "-u", "-T", "-U", "none", "--no-map-gw", "--dns-forward", "169.254.1.1"]
    as $known
  | if . == "" then null else
    split(" ") | map(select(length > 0)) | .[1:]
    | reduce .[] as $w ({out: [], skip: false};
        if .skip then .skip = false
        elif $w == "--netns" then .skip = true
        elif ($known | index([$w])) then .out += [$w]
        else .out += ["<removed>"] end)
    | .out end')
echo "pasta arguments: $(printf '%s' "$pasta_arguments" | jq -c .)"
jq --argjson a "$pasta_arguments" '.observed.pasta_arguments = $a' \
  "$OUT/inspect-network.json" > "$OUT/inspect-network.tmp" && mv "$OUT/inspect-network.tmp" "$OUT/inspect-network.json"
echo "================ a name resolved with the network allowed ================"
[ -n "$DRY" ] || pm exec "$NAME" /bin/sh -c "$SEEN"'
echo "a name resolved: $(yn nslookup example.com)"'
echo "================ what was applied, network allowed ================"
[ -n "$DRY" ] || { applied "$NAME"; keep_service_limits inspect-network; }
ashub curl -sS -o /dev/null -X DELETE --unix-socket "$SOCK" "http://d$PREFIX/containers/$NAME?force=true"

# Whether Podman copies an image's annotations into a container: an image
# made from the same one with one annotation, a container of the Hub's
# body made from it, and its inspect answer. Yes or no only.
echo "================ an image's annotations ================"
if [ -z "$DRY" ]; then
  mkdir -p "$WORK/annotated" && printf 'FROM %s\n' "$IMAGE" > "$WORK/annotated/Containerfile"
  chmod -R a+rX "$WORK/annotated"
  annotated=$(pm build -q --pull=never --annotation org.openseat.check=copied \
    -f "$WORK/annotated/Containerfile" "$WORK/annotated" 2>/dev/null | tail -n 1)
  annotated=${annotated#sha256:}
  echo "the image was made: $(yesno "${#annotated}" 64)"
  echo "the image carries the annotation: $(yesno "$(pm image inspect -f '{{index .Annotations "org.openseat.check"}}' "$annotated" 2>/dev/null)" copied)"
  body_for "$annotated" > "$WORK/create-annotated.json"
  chmod 0644 "$WORK/create-annotated.json"
  ashub curl -sS -o /dev/null -X POST --unix-socket "$SOCK" -H 'Content-Type: application/json' \
    --data-binary "@$WORK/create-annotated.json" "http://d$PREFIX/containers/create"
  copied=$(ashub curl -sS --unix-socket "$SOCK" "http://d$PREFIX/containers/$NAME/json" \
    | jq -r '.Config.Annotations["org.openseat.check"] // empty')
  echo "the image's annotation is in the container: $(yesno "$copied" copied)"
  ashub curl -sS -o /dev/null -X DELETE --unix-socket "$SOCK" "http://d$PREFIX/containers/$NAME?force=true"
  pm rmi -f "$annotated" >/dev/null 2>&1
fi

# A maintenance container (C120(1), C122(8)): the kind's body as it is,
# created and inspected (inspect-maint.json, `created`), initialised and
# inspected (`initialized`), started, waited for and inspected
# (`started`). Then a probe with the same body but its command (the
# stand-in shim runs what follows `--`), to see from inside what the masks
# are; and the same probe of an image that has content where the masks
# lie, for `notmpcopyup`. What C122(8) records is checked: a difference
# fails the recorder.
echo "================ a maintenance container ================"
MNAME=$(jq -r .name "$MTEMPLATE")
MROOTS="/var/lib/openseat-podman /run/openseat-ctr"
MBIND=$(jq -r '.mounts[] | select(.type == "bind" and .source != "@SHIM@") | .destination' "$MTEMPLATE")
# Each mask as Podman 4.9.3 reports it (C122(8)).
MASK_REPORTED="ro,nosuid,nodev,noexec,mode=0755,size=65536,rprivate"
margs=$(jq -cn --arg n "$MNAME" '{id: $n}')
if [ -z "$DRY" ]; then
  # The category is the runtime user's (C118(2)); its parents are the
  # set-up's, traversable.
  install -d -m 0755 "$(dirname "$MBIND")"
  install -d -m 0700 -o "$(ruid)" -g "$(id -g "$RT")" "$MBIND"
  pm rm -f "$MNAME" "$MNAME-probe" >/dev/null 2>&1
fi
record create-maint create "$(jq -cn --arg i "$IMAGE" '{image: $i}')" \
  POST "$PREFIX/containers/create" "$WORK/create-maint.json"
need maint-create "the maintenance create was accepted" "$(status_of create-maint)" 201
need maint-create "its warnings" "$(jq -r '.response.body.Warnings // [] | length' "$OUT/create-maint.json")" 0
record inspect-maint inspect "$margs" GET "$PREFIX/containers/$MNAME/json"
[ -n "$DRY" ] || keep_service_limits inspect-maint
# How the answer reports the masks.
I=$OUT/inspect-maint.json
for root in $MROOTS; do
  need maint-masks "HostConfig.Tmpfs[$root]" \
    "$(jq -r --arg r "$root" '.response.body.HostConfig.Tmpfs[$r] // "absent"' "$I")" "$MASK_REPORTED"
  need maint-masks "Mounts has $root" \
    "$(jq -r --arg r "$root" '[.response.body.Mounts // [] | .[] | select(.Destination == $r)] | length' "$I")" 0
done
need maint-masks "HostConfig.Tmpfs's keys" \
  "$(jq -r '.response.body.HostConfig.Tmpfs // {} | keys | join(" ")' "$I")" "/run/openseat-ctr /tmp /var/lib/openseat-podman"
need maint-masks "Mounts has $MBIND, writable" \
  "$(jq -r --arg d "$MBIND" '[.response.body.Mounts // [] | .[] | select(.Destination == $d and .RW == true)] | length' "$I")" 1
need maint-masks "Mounts holds a tmpfs" \
  "$(jq -r '[.response.body.Mounts // [] | .[] | select(.Type == "tmpfs")] | length' "$I")" 0
# C123(1): initialised, then started.
mstates() { # mstates PREFIX: init, inspect at `initialized`, start, wait, inspect once started
  local status code
  status=$(ashub curl -sS -o /dev/null -w '%{http_code}' -X POST --unix-socket "$SOCK" \
    "http://d$PREFIX/containers/$MNAME/init") || status=0
  need "$1-init" "init answers 204" "$status" 204
  record "$1-initialized" inspect "$margs" GET "$PREFIX/containers/$MNAME/json"
  status=$(ashub curl -sS -o "$WORK/raw/start-$1" -w '%{http_code}' -X POST --unix-socket "$SOCK" \
    "http://d$PREFIX/containers/$MNAME/start") || status=0
  need "$1-start" "the start was accepted" "$status" 204
  [ "$status" = 204 ] || echo "its answer: $(jq -r '.cause // .message // empty' "$WORK/raw/start-$1" 2>/dev/null | head -c 300)"
  code=$(ashub curl -sS -m 60 -X POST --unix-socket "$SOCK" "http://d$PREFIX/containers/$MNAME/wait?condition=exited" 2>/dev/null)
  need "$1-start" "it ended with status 0" "$code" 0
  record "$1-started" inspect "$margs" GET "$PREFIX/containers/$MNAME/json"
  ashub curl -sS -o /dev/null -X DELETE --unix-socket "$SOCK" "http://d$PREFIX/containers/$MNAME?force=true"
}
mstates inspect-maint
echo "================ a maintenance container's annotations and state, by state ================"
for f in inspect-maint inspect-maint-initialized inspect-maint-started; do
  echo "$f: state $(jq -r '.response.body.State.Status // "absent"' "$OUT/$f.json"); annotations: $(annotations_of "$f")"
done

# What a probe of the body sees. Each line is checked against what C122(8)
# records.
MSEEN='
yn() { if "$@" >/dev/null 2>&1; then echo yes; else echo no; fi; }
opts() { awk -v m="$1" "\$2 == m { o = \$4; t = \$3 } END { print t \" \" o }" /proc/mounts; }
for root in '"$MROOTS"'; do
  set -- $(opts "$root")
  echo "$root is a tmpfs: $(yn test "$1" = tmpfs)"
  echo "$root is read-only: $(yn sh -c "echo ,$2, | grep -q ,ro,")"
  echo "$root is noexec: $(yn sh -c "echo ,$2, | grep -q ,noexec,")"
  echo "$root is nosuid and nodev: $(yn sh -c "echo ,$2, | grep -q ,nosuid, && echo ,$2, | grep -q ,nodev,")"
  echo "a new name in $root is refused: $(yn sh -c "! touch $root/.probe 2>/dev/null")"
  echo "$root shows what the image holds there: $(yn test -e $root/planted)"
done
echo "the category beneath the mask is there: $(yn test -d '"$MBIND"')"
set -- $(opts '"$MBIND"')
echo "it is a mount: $(yn test -n "$1")"
echo "it is read-write: $(yn sh -c "echo ,$2, | grep -q ,rw,")"
echo "it is writable: $(yn sh -c "touch '"$MBIND"'/.probe && rm '"$MBIND"'/.probe")"
echo "the mask holds only the way to the category: $(yn test "$(ls -A /var/lib/openseat-podman)" = data)"
echo "a new name beside the category is refused: $(yn sh -c "! mkdir /var/lib/openseat-podman/data/other 2>/dev/null")"
echo "/tmp is writable: $(yn sh -c "touch /tmp/.probe && rm /tmp/.probe")"
'
# The answer each line of MSEEN must give.
mseen_wanted() {
  local root
  for root in $MROOTS; do
    printf '%s\n' "$root is a tmpfs: yes" "$root is read-only: yes" "$root is noexec: yes" \
      "$root is nosuid and nodev: yes" "a new name in $root is refused: yes" \
      "$root shows what the image holds there: no"
  done
  printf '%s\n' "the category beneath the mask is there: yes" "it is a mount: yes" "it is read-write: yes" \
    "it is writable: yes" "the mask holds only the way to the category: yes" \
    "a new name beside the category is refused: yes" "/tmp is writable: yes"
}
probe_maint() { # probe_maint STEP IMAGE NAME
  local step=$1 image=$2 probe=$3 status line
  body_for "$image" "$MTEMPLATE" | jq --arg n "$probe" '.name = $n | .command = ["--", "/bin/sleep", "300"]' \
    > "$WORK/create-probe.json"
  chmod 0644 "$WORK/create-probe.json"
  status=$(ashub curl -sS -o "$WORK/raw/create-probe" -w '%{http_code}' -X POST --unix-socket "$SOCK" \
    -H 'Content-Type: application/json' --data-binary "@$WORK/create-probe.json" "http://d$PREFIX/containers/create")
  need "$step" "the probe was made" "$status" 201
  need "$step" "its warnings" "$(jq -r '.Warnings // [] | length' "$WORK/raw/create-probe" 2>/dev/null)" 0
  status=$(ashub curl -sS -o /dev/null -w '%{http_code}' -X POST --unix-socket "$SOCK" "http://d$PREFIX/containers/$probe/start")
  need "$step" "the probe started" "$status" 204
  sleep 1
  pm exec "$probe" /bin/sh -c "$MSEEN" > "$WORK/mseen.out" 2>&1
  sed 's/^/  | /' "$WORK/mseen.out"
  while IFS= read -r line; do
    if grep -qxF -- "$line" "$WORK/mseen.out"; then
      need "$step" "$line" yes yes
    else
      need "$step" "$line" "$(grep -F -- "${line%: *}:" "$WORK/mseen.out" | head -n 1 | sed 's/.*: //')" "${line##*: }"
    fi
  done < <(mseen_wanted)
  ashub curl -sS -o /dev/null -X DELETE --unix-socket "$SOCK" "http://d$PREFIX/containers/$probe?force=true"
}
if [ -z "$DRY" ]; then
  echo "================ a maintenance container, from inside ================"
  probe_maint maint-inside "$IMAGE" "$MNAME-probe"
  echo "================ a maintenance container of an image with content under the roots ================"
  mkdir -p "$WORK/planted" && printf 'x\n' > "$WORK/planted/planted"
  printf 'FROM %s\nCOPY planted /var/lib/openseat-podman/planted\nCOPY planted /run/openseat-ctr/planted\n' "$IMAGE" \
    > "$WORK/planted/Containerfile"
  chmod -R a+rX "$WORK/planted"
  planted=$(pm build -q --pull=never -f "$WORK/planted/Containerfile" "$WORK/planted" 2>/dev/null | tail -n 1)
  planted=${planted#sha256:}
  need maint-planted "the image with content under the roots was made" "${#planted}" 64
  [ "${#planted}" = 64 ] && probe_maint maint-planted "$planted" "$MNAME-probe"
  pm rmi -f "$planted" >/dev/null 2>&1
fi

# C122(9), C123(1): the same maintenance container under the set-up's
# configuration file (conf_files: the file step 9 writes, and the service
# started as its drop-in starts podman.service), inspected at `created`,
# `initialized` and once started; where the set-up's annotation appears.
echo "================ a maintenance container under the set-up's configuration file ================"
if [ -z "$DRY" ]; then
  conf_files
  restart_service conf
fi
status=$(ashub curl -sS -o "$WORK/raw/create-maint-conf" -w '%{http_code}' -X POST --unix-socket "$SOCK" \
  -H 'Content-Type: application/json' --data-binary "@$WORK/create-maint.json" "http://d$PREFIX/containers/create")
need maint-conf-create "the create was accepted" "$status" 201
need maint-conf-create "its warnings" "$(jq -r '.Warnings // [] | length' "$WORK/raw/create-maint-conf" 2>/dev/null)" 0
record inspect-maint-conf-created inspect "$margs" GET "$PREFIX/containers/$MNAME/json"
mstates inspect-maint-conf
for f in inspect-maint-conf-created inspect-maint-conf-initialized inspect-maint-conf-started; do
  echo "$f: state $(jq -r '.response.body.State.Status // "absent"' "$OUT/$f.json"); annotations: $(annotations_of "$f"); the set-up's annotation ($CANARY_KEY): $(has_annotation "$f" "$CANARY_KEY")"
done
# The control: once started, the set-up's annotation is there, so the
# service read the file (the third run's CF7).
need maint-conf-control "the set-up's annotation once started" "$(has_annotation inspect-maint-conf-started "$CANARY_KEY")" yes
[ -n "$DRY" ] || restart_service plain

# C123(1)'s control: a default mount of the runtime user's mounts.conf
# (the service as installed reads it; the set-up's empty mounts file
# replaces it). Whether `inspect` shows it at `created` and at
# `initialized` decides whether the kind must compare at `initialized`.
# The control: from inside the started container the mount's file is
# there, so the entry took effect at all.
echo "================ a default mount (mounts.conf), by state ================"
DNAME=openseat-rec-default-mount
DMOUNT=/run/os-rec-default-mount
UMOUNTS=/var/lib/$RT/.config/containers/mounts.conf
dargs=$(jq -cn --arg n "$DNAME" '{id: $n}')
if [ -z "$DRY" ]; then
  install -d -m 0755 /var/lib/os-rec-default-mount
  echo planted > /var/lib/os-rec-default-mount/secret
  chmod 0644 /var/lib/os-rec-default-mount/secret
  asrt mkdir -p "/var/lib/$RT/.config/containers"
  [ -e "$UMOUNTS" ] && die "$UMOUNTS is there already; the recorder does not change it"
  asrt sh -c "echo '/var/lib/os-rec-default-mount:$DMOUNT' > '$UMOUNTS'"
  restart_service plain
  pm rm -f "$DNAME" >/dev/null 2>&1
fi
body_for "$IMAGE" | jq --arg n "$DNAME" '.name = $n' > "$WORK/create-default-mount.json"
chmod 0644 "$WORK/create-default-mount.json"
status=$(ashub curl -sS -o /dev/null -w '%{http_code}' -X POST --unix-socket "$SOCK" \
  -H 'Content-Type: application/json' --data-binary "@$WORK/create-default-mount.json" "http://d$PREFIX/containers/create")
need default-mount-create "the create was accepted" "$status" 201
record inspect-default-mount-created inspect "$dargs" GET "$PREFIX/containers/$DNAME/json"
status=$(ashub curl -sS -o /dev/null -w '%{http_code}' -X POST --unix-socket "$SOCK" "http://d$PREFIX/containers/$DNAME/init")
need default-mount-init "init answers 204" "$status" 204
record inspect-default-mount-initialized inspect "$dargs" GET "$PREFIX/containers/$DNAME/json"
status=$(ashub curl -sS -o /dev/null -w '%{http_code}' -X POST --unix-socket "$SOCK" "http://d$PREFIX/containers/$DNAME/start")
need default-mount-start "the start was accepted" "$status" 204
sleep 1
record inspect-default-mount-started inspect "$dargs" GET "$PREFIX/containers/$DNAME/json"
if [ -z "$DRY" ]; then
  need default-mount-control "the default mount's file inside the started container" \
    "$(pm exec "$DNAME" cat "$DMOUNT/secret" 2>/dev/null)" planted
fi
for f in inspect-default-mount-created inspect-default-mount-initialized inspect-default-mount-started; do
  echo "$f: state $(jq -r '.response.body.State.Status // "absent"' "$OUT/$f.json"); in Mounts: $(jq -r --arg d "$DMOUNT" 'if [.response.body.Mounts // [] | .[] | select(.Destination == $d)] | length > 0 then "yes" else "no" end' "$OUT/$f.json"); anywhere in the answer: $(grep -qF "$DMOUNT" "$OUT/$f.json" && echo yes || echo no)"
done
ashub curl -sS -o /dev/null -X DELETE --unix-socket "$SOCK" "http://d$PREFIX/containers/$DNAME?force=true"
if [ -z "$DRY" ]; then
  rm -f "$UMOUNTS"
  rm -rf /var/lib/os-rec-default-mount
  restart_service plain
fi

# C127(6): every create body names HOME, and the answer must keep the
# body's, never the image's user database. An image whose /etc/passwd
# names the instance's id with another home, and gives root a home other
# than /root: an instance and a maintenance container made from it,
# initialised and inspected. Nothing is recorded; a HOME other than the
# body's fails the recorder.
echo "================ HOME against the image's user database ================"
if [ -z "$DRY" ]; then
  HUID=$(jq -r '.user | split(":")[0]' "$TEMPLATE")
  mkdir -p "$WORK/home"
  printf 'root:x:0:0:root:/elsewhere-root:/bin/sh\nother:x:%s:%s:other:/home/elsewhere:/bin/sh\n' \
    "$HUID" "$HUID" > "$WORK/home/passwd"
  printf 'FROM %s\nCOPY passwd /etc/passwd\n' "$IMAGE" > "$WORK/home/Containerfile"
  chmod -R a+rX "$WORK/home"
  homed=$(pm build -q --pull=never -f "$WORK/home/Containerfile" "$WORK/home" 2>/dev/null | tail -n 1)
  homed=${homed#sha256:}
  need home-image "the image with its own user database was made" "${#homed}" 64
  home_case() { # home_case STEP TEMPLATE NAME: create, init, inspect; HOME must be the body's
    local step=$1 template=$2 name=$3 status want got
    body_for "$homed" "$template" | jq --arg n "$name" '.name = $n' > "$WORK/create-$step.json"
    chmod 0644 "$WORK/create-$step.json"
    want=$(jq -r '.env.HOME // "absent"' "$WORK/create-$step.json")
    status=$(ashub curl -sS -o /dev/null -w '%{http_code}' -X POST --unix-socket "$SOCK" \
      -H 'Content-Type: application/json' --data-binary "@$WORK/create-$step.json" "http://d$PREFIX/containers/create")
    need "$step" "the create was accepted" "$status" 201
    status=$(ashub curl -sS -o /dev/null -w '%{http_code}' -X POST --unix-socket "$SOCK" "http://d$PREFIX/containers/$name/init")
    need "$step" "init answers 204" "$status" 204
    ashub curl -sS -o "$WORK/raw/inspect-$step" --unix-socket "$SOCK" "http://d$PREFIX/containers/$name/json"
    got=$(jq -r '[.Config.Env // [] | .[] | select(startswith("HOME=")) | sub("^HOME="; "")] | join(" ")' \
      "$WORK/raw/inspect-$step" 2>/dev/null)
    need "$step" "HOME once initialised is the body's" "$got" "$want"
    ashub curl -sS -o /dev/null -X DELETE --unix-socket "$SOCK" "http://d$PREFIX/containers/$name?force=true"
  }
  if [ "${#homed}" = 64 ]; then
    need home-instance "the body names HOME, the working directory" \
      "$(body_for "$homed" | jq -r '.env.HOME == .work_dir')" true
    need home-maint "the body names HOME, root's" "$(body_for "$homed" "$MTEMPLATE" | jq -r '.env.HOME')" /root
    home_case home-instance "$TEMPLATE" openseat-rec-home-instance
    home_case home-maint "$MTEMPLATE" openseat-rec-home-maint
  fi
  pm rmi -f "$homed" >/dev/null 2>&1
fi

########################################################################
# The manifest: every answer recorded; the templates stay the references.
names=$(cd "$OUT" && ls -- *.json | jq -R . | jq -s 'map({(.): "recorded"}) | add')
jq -n --arg v "$VERSION" --argjson names "$names" '{
  podman: "4.9.3",
  sources: {
    recorded: ("recorded from Podman " + $v + " by tests/research/record-podman-fixtures.sh"),
    documentation: "written from the documentation, not recorded",
    reference: "a create body made by the kind, not an answer: an instance'"'"'s from tests/research/fixtures/podman-create.json (IMG), a maintenance container'"'"'s from the kind'"'"'s own plan"
  },
  fixtures: ({"create-instance.json": "reference", "maint-body.json": "reference"} + $names)
}' > "$WORK/manifest.json"
mv "$WORK/manifest.json" "$OUT/manifest.json"

# C123(9): the answers searched once more for what names the runner: its
# addresses (of each interface, the default routes' gateways, the
# resolvers), its interfaces' names and hardware addresses, its host
# names, its users (each account from 1000 to 59999 but the recorder's
# own, and the one that ran sudo), the kernel's release and build string.
# Each is matched as a whole token, case aside; a find fails the recorder
# and is named by its kind and file only, never by its value.
echo "================ what names the runner, searched in the answers ================"
runner_facts() {
  ip -o addr show 2>/dev/null | awk '{ sub("/.*", "", $4); print "address=" $4 }' \
    | grep -v -e '^address=127\.' -e '^address=::1$'
  { ip -4 route show default; ip -6 route show default; } 2>/dev/null \
    | awk '{ for (i = 1; i < NF; i++) if ($i == "via") print "address=" $(i + 1) }'
  cat /etc/resolv.conf /run/systemd/resolve/resolv.conf 2>/dev/null \
    | awk '$1 == "nameserver" { print "address=" $2 }' | grep -v '^address=127\.'
  ip -o link show 2>/dev/null | grep -o 'link/ether [0-9a-f:]*' | awk '{ print "hardware=" $2 }' \
    | grep -v '=00:00:00:00:00:00$'
  for n in /sys/class/net/*; do
    n=${n##*/}
    [ "$n" = lo ] || [ "$n" = '*' ] || echo "interface=$n"
  done
  printf '%s\n' "$HOSTNAMES" | awk 'length($0) >= 3 { print "host=" $0 }'
  hostname -d 2>/dev/null | awk 'length($0) >= 3 { print "host=" $0 }'
  awk -F: -v a="$HUB" -v b="$RT" '$3 >= 1000 && $3 < 60000 && $1 != a && $1 != b { print "user=" $1 }' /etc/passwd
  [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ] && echo "user=$SUDO_USER"
  echo "kernel=$KREL"
  echo "kernel=$KBUILD"
}
runner_facts | sort -u > "$WORK/facts"
echo "searched for: $(cut -d= -f1 "$WORK/facts" | sort | uniq -c | awk '{ printf "%s %s, ", $1, $2 }')"
# A user's name is often an ordinary word too (`ubuntu` is also the
# distribution, `docker` begins `docker.io`), so it is not searched as a
# word: it is found where a user's name leaks, as a whole path component
# (`/home/<user>/`), before `@` (`<user>@<host>`), as a whole variable's
# value (`USER=<user>`), or as the whole value of a key that names a user
# or an owner. Every string of the answer, key or value, is looked at.
found=$(python3 -I -c '
import json, re, sys
facts = [l.rstrip("\n").split("=", 1) for l in open(sys.argv[1]) if "=" in l]
USER_KEYS = re.compile("(user|owner|login)(name)?$", re.I)
def strings(node, key=""):
    if isinstance(node, dict):
        for k, v in node.items():
            yield "", k
            yield from strings(v, k)
    elif isinstance(node, list):
        for v in node:
            yield from strings(v, key)
    elif isinstance(node, str):
        yield key, node
def user_in(name, answer):
    n = name.lower()
    for key, text in strings(answer):
        t = text.lower()
        if "/" in t and n in t.split("/"):
            return True
        if re.search("(?<![a-z0-9_.-])" + re.escape(n) + "@", t):
            return True
        if re.search("=" + re.escape(n) + "$", t):
            return True
        if t == n and USER_KEYS.search(key):
            return True
    return False
for path in sys.argv[2:]:
    text = open(path, encoding="utf-8", errors="replace").read()
    try:
        answer = json.loads(text)
    except ValueError:
        answer = text
    for kind, value in facts:
        if not value:
            continue
        if kind == "user":
            hit = user_in(value, answer)
        else:
            edge = "A-Za-z0-9_.:-" if kind in ("address", "hardware") else "A-Za-z0-9_-"
            hit = re.search("(?<![" + edge + "])" + re.escape(value) + "(?![" + edge + "])", text, re.I)
        if hit:
            print(kind, path.rsplit("/", 1)[-1])
' "$WORK/facts" "$OUT"/*.json 2>&1) || found="the search did not run: $found"
if [ -n "$found" ]; then
  while IFS= read -r line; do need runner-facts "a fact of the runner in an answer" "$line" none; done <<< "$found"
else
  need runner-facts "a fact of the runner in an answer" none none
fi

echo
echo "================ summary ================"
for f in "$OUT"/*.json; do
  [ "$(basename "$f")" = manifest.json ] && continue
  echo "RECORDED|$ARCH|$(basename "$f")|$(jq -r '.response.status' "$f")"
done
if [ "$FAILED" = 0 ]; then
  echo "every check passed"
  echo "===== FIXTURES BASE64 BEGIN"
  (cd "$OUT" && tar -czf - -- *.json) | base64 -w 76
  echo "===== FIXTURES BASE64 END"
else
  echo "RECORDER FAILED: $FAILED check(s) failed (the lines \"CHECK FAIL\" above); no block of fixtures is printed"
fi

if [ -z "$DRY" ]; then
  pm rm -a -f >/dev/null 2>&1
  usys disable --now os-rec-podman.service >/dev/null 2>&1
  loginctl disable-linger "$RT" >/dev/null 2>&1
fi
rm -rf "$WORK"
[ "$FAILED" = 0 ] || exit 1
exit 0
