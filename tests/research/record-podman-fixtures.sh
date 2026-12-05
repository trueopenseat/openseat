#!/usr/bin/env bash
# Records the answers of Podman's API that the libpod client's tests read
# (piece 4.3-C, C72): the fifteen calls of the client, the answer to a
# create naming an absent image, and the create and inspect of a container
# whose network is allowed (pasta). Not a test of the Hub: nothing of the Hub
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
#
#   tests/research/record-podman-fixtures.sh --extract <job log> <dir>
#       Takes the tar.gz block out of a saved job log (the timestamps a
#       GitHub log puts before each line are removed) and copies its files
#       into <dir>, normally crates/openseat-exec/tests/fixtures/podman/4.9.3.
#       Only the names of ACCEPTED, each a plain file, are taken; any other
#       member (another name, a directory but the archive's own `./`, a
#       link, a device) refuses the whole block and nothing is copied.
#       Then list the recorded names in `RECORDED` of
#       crates/openseat-exec/tests/podman_api.rs.

set -u
export LC_ALL=C

# The files the recorder writes, and the only ones --extract takes.
ACCEPTED="ping.json info.json version.json image-inspect.json images.json tag.json untag.json
  create.json start.json stop.json kill.json wait.json inspect.json list.json delete.json
  create-absent-image.json create-network.json inspect-network.json manifest.json"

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
printf '[Unit]\nDescription=Podman API for the Hub\n\n[Service]\nType=exec\nKillMode=process\nDelegate=true\nExecStart=/usr/bin/podman system service --time=0 unix://%s\nExecStartPost=/bin/sh -c "for i in $(seq 1 100); do [ -S %s ] && chmod 0666 %s && exit 0; sleep 0.1; done; exit 1"\n\n[Install]\nWantedBy=default.target\n' \
  "$SOCK" "$SOCK" "$SOCK" > "$units/os-rec-podman.service"
chown "$RT:$RT" "$units/os-rec-podman.service"
usys daemon-reload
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

# The create body: the template with its placeholders filled.
body_for() {
  jq --arg image "$1" --arg shim "$SHIM" --arg seccomp "$SECCOMP" '
    walk(if . == "@IMAGE@" then $image elif . == "@SHIM@" then $shim
         elif . == "@SECCOMP@" then $seccomp else . end)' "$TEMPLATE"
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
  [ -s "$OUT/$file.json" ] || echo "record: the answer of $file could not be written" >&2
  echo "===== FIXTURE $file.json BEGIN"
  cat "$OUT/$file.json"
  echo "===== FIXTURE $file.json END"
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
record start start "$idargs" POST "$PREFIX/containers/$NAME/start"
sleep 1
record inspect inspect "$idargs" GET "$PREFIX/containers/$NAME/json"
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

########################################################################
# The manifest: every answer recorded; the template stays the reference.
names=$(cd "$OUT" && ls -- *.json | jq -R . | jq -s 'map({(.): "recorded"}) | add')
jq -n --arg v "$VERSION" --argjson names "$names" '{
  podman: "4.9.3",
  sources: {
    recorded: ("recorded from Podman " + $v + " by tests/research/record-podman-fixtures.sh"),
    documentation: "written from the documentation, not recorded",
    reference: "the create body of an instance, from tests/research/fixtures/podman-create.json (IMG); not an answer"
  },
  fixtures: ({"create-instance.json": "reference"} + $names)
}' > "$WORK/manifest.json"
mv "$WORK/manifest.json" "$OUT/manifest.json"

echo
echo "================ summary ================"
for f in "$OUT"/*.json; do
  [ "$(basename "$f")" = manifest.json ] && continue
  echo "RECORDED|$ARCH|$(basename "$f")|$(jq -r '.response.status' "$f")"
done
echo "===== FIXTURES BASE64 BEGIN"
(cd "$OUT" && tar -czf - -- *.json) | base64 -w 76
echo "===== FIXTURES BASE64 END"

if [ -z "$DRY" ]; then
  pm rm -a -f >/dev/null 2>&1
  usys disable --now os-rec-podman.service >/dev/null 2>&1
  loginctl disable-linger "$RT" >/dev/null 2>&1
fi
rm -rf "$WORK"
exit 0
