#!/usr/bin/env bash
# The long run of the release checklist: "a 24-hour run with the fixtures
# under light load shows no growth in the Hub's memory and no leaked units
# or runtime directories" (stage 1, "Release").
#
#   tests/soak/soak.sh [--duration 24h] [--backend process|systemd] [--out DIR] ...
#
# It deploys the FastAPI, Shiny for Python and Streamlit fixtures, drives
# light load for the duration (load.py says what), writes one row a minute
# of what the Hub uses and holds to DIR/samples.csv (sample.py), deletes
# the spaces, waits, and prints a verdict from stated rules (verdict.py).
# It exits 1 if a rule failed and 2 if the run could not be done.
#
# --backend process (the default)
#     The script starts a Hub of its own with the testing-only `process`
#     backend in a scratch directory, from the binaries in --bin-dir
#     (default target/release), and removes it afterwards. Needs no root.
#     This judges the Hub's memory, descriptors and threads; units,
#     network namespaces and userdb records do not exist with this backend.
#
# --backend systemd
#     The Hub is the installed package, already running and with an
#     administrator signed in with the packaged client, as
#     `tests/e2e/install.sh --keep` leaves it. The script restarts
#     openseat-hub.service with `sudo systemctl`, and samples as root.
#     This is the run the release checklist means.
#
# Options:
#   --duration D      how long the load runs: 24h, 90m, 5h20m, 600s. Default 24h.
#   --out DIR         where samples.csv, load.json, verdict.txt and the logs go.
#                     Default: soak-results in the current directory.
#   --bin-dir DIR     process backend: where openseat-hub and openseat are.
#   --work DIR        process backend: the scratch directory. Keep the path
#                     short: socket paths are limited. Default: a new
#                     directory under /tmp.
#   --url URL         systemd backend: the Hub. Default http://localhost:8080.
#   --domain NAME     systemd backend: content.domain. Default apps.test.
#   --config-dir DIR  systemd backend: the client's configuration directory
#                     with the administrator's token (OPENSEAT_CONFIG_DIR).
#   --warmup D        what the verdict leaves out after the Hub's last
#                     restart, which is a third into the run. Default 10m.
#   --speed F         do everything F times as often. Default 1, the light
#                     load. For finding in minutes a leak that the light
#                     load shows in hours; not for the release's run.
#   --settle D        how long to wait after the spaces are deleted before
#                     the last sample. Default 3m.
#   --sample-every D  Default 60s.
#   --slope-limit N   memory growth allowed, kB an hour. Default 512.
#   --keep            process backend: leave the scratch directory.
#
# Needs uv (the load uses the `websockets` package), python3, curl, and a
# network that reaches the Python package index for the first builds.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)

die() {
    echo "soak: $*" >&2
    exit 2
}
say() { echo "soak: $*"; }

# seconds D: 24h, 90m, 5h20m, 600s or 600 as seconds.
seconds() {
    local text=$1 total=0
    [[ "$text" =~ ^([0-9]+[hms]?)+$ ]] || die "cannot read the duration '$text'; write it like 24h, 90m, 5h20m or 600s"
    while [[ "$text" =~ ^([0-9]+)([hms]?)(.*)$ ]]; do
        case "${BASH_REMATCH[2]}" in
        h) total=$((total + 10#${BASH_REMATCH[1]} * 3600)) ;;
        m) total=$((total + 10#${BASH_REMATCH[1]} * 60)) ;;
        *) total=$((total + 10#${BASH_REMATCH[1]})) ;;
        esac
        text=${BASH_REMATCH[3]}
    done
    echo "$total"
}

duration=24h
backend=process
out=soak-results
bin_dir=$repo/target/release
work=
url=http://localhost:8080
domain=apps.test
config_dir=${OPENSEAT_CONFIG_DIR:-}
warmup=10m
speed=1
settle=3m
every=60s
slope_limit=512
keep=0
while [ $# -gt 0 ]; do
    case "$1" in
    --keep) keep=1 ;;
    -h | --help)
        sed -n '2,52p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    --duration | --backend | --out | --bin-dir | --work | --url | --domain | --config-dir | --warmup | --speed | --settle | --sample-every | --slope-limit)
        [ $# -ge 2 ] || die "$1 needs a value"
        case "$1" in
        --duration) duration=$2 ;;
        --backend) backend=$2 ;;
        --out) out=$2 ;;
        --bin-dir) bin_dir=$2 ;;
        --work) work=$2 ;;
        --url) url=$2 ;;
        --domain) domain=$2 ;;
        --config-dir) config_dir=$2 ;;
        --warmup) warmup=$2 ;;
        --speed) speed=$2 ;;
        --settle) settle=$2 ;;
        --sample-every) every=$2 ;;
        --slope-limit) slope_limit=$2 ;;
        esac
        shift
        ;;
    *) die "unknown argument '$1'; see --help" ;;
    esac
    shift
done

duration_s=$(seconds "$duration")
settle_s=$(seconds "$settle")
every_s=$(seconds "$every")
warmup_s=$(seconds "$warmup")
[[ "$speed" =~ ^[0-9]+(\.[0-9]+)?$ ]] || die "--speed must be a number, not '$speed'"
# The verdict needs eight samples of one Hub process after its warm-up:
# the last restart is a third into the run.
[ $((duration_s * 2 / 3 - warmup_s)) -ge $((every_s * 8)) ] ||
    die "a run of $duration is too short to judge: after the last restart, a third into it, and a warm-up of $warmup, fewer than 8 samples (one every $every) are left. With the defaults the shortest run is 30m"
[ "$settle_s" -ge $((every_s * 2)) ] || die "--settle must be at least two samples long"
for tool in uv python3 curl; do
    command -v "$tool" >/dev/null || die "'$tool' is needed and was not found"
done

mkdir -p "$out"
out=$(cd "$out" && pwd)
rm -f "$out/samples.csv" "$out/load.json" "$out/verdict.txt"
target=$out/target.json
phase_file=$out/phase
sampler=
as_root=()
started_hub=0

case "$backend" in
process)
    for name in openseat-hub openseat; do
        [ -x "$bin_dir/$name" ] || die "$bin_dir/$name is missing; build with: cargo build --release -p openseat-hub -p openseat-cli"
    done
    work=${work:-$(mktemp -d /tmp/ossoak.XXXXXX)}
    "$here/hub-process.sh" "$work" "$bin_dir" setup
    "$here/hub-process.sh" "$work" "$bin_dir" start
    started_hub=1
    port=$(cat "$work/port")
    url=http://localhost:$port
    cli=$bin_dir/openseat
    config_dir=$work/cli
    projects=$work/projects
    data_dir=$work/data
    run_dir=$work/data/run
    restart="[\"$here/hub-process.sh\", \"$work\", \"$bin_dir\", \"restart\"]"
    ;;
systemd)
    [ -d /run/systemd/system ] || die "systemd is not this machine's service manager"
    systemctl is-active --quiet openseat-hub.service || die "openseat-hub.service is not active; install and start it first (tests/e2e/install.sh --keep does)"
    if [ -z "$config_dir" ] || [ ! -f "$config_dir/config.toml" ]; then
        die "--config-dir must name the client's configuration directory, with the administrator signed in"
    fi
    cli=$(command -v openseat) || die "the packaged client 'openseat' is not on the PATH"
    if [ "$(id -u)" != 0 ]; then
        sudo -n true || die "sudo asks for a password; this script cannot answer"
        as_root=(sudo)
    fi
    port=${url##*:}
    port=${port%%/*}
    projects=$out/projects
    rm -rf "$projects"
    data_dir=/var/lib/openseat
    run_dir=/run/openseat
    if [ "$(id -u)" = 0 ]; then
        restart='["systemctl", "restart", "openseat-hub.service"]'
    else
        restart='["sudo", "systemctl", "restart", "openseat-hub.service"]'
    fi
    ;;
*) die "--backend is 'process' or 'systemd', not '$backend'" ;;
esac

cat >"$target" <<JSON
{
  "backend": "$backend",
  "origin": "$url",
  "port": $port,
  "domain": "$domain",
  "cli": "$cli",
  "config_dir": "$config_dir",
  "projects_dir": "$projects",
  "data_dir": "$data_dir",
  "run_dir": "$run_dir",
  "pid_file": "${work:-}/hub.pid",
  "hub_unit": "openseat-hub.service",
  "restart_command": $restart,
  "uid_range": [61184, 65519]
}
JSON

status=2
finish() {
    if [ -n "$sampler" ]; then "${as_root[@]}" kill "$sampler" 2>/dev/null || true; fi
    if [ "$started_hub" -eq 1 ]; then
        "$here/hub-process.sh" "$work" "$bin_dir" stop || true
        # Instances outlive the Hub by design; theirs are the processes
        # whose command line names the scratch directory.
        pkill -9 -f "$work/" 2>/dev/null || true
        cp "$work/hub.log" "$out/hub.log" 2>/dev/null || true
        if [ "$keep" -eq 0 ]; then
            chmod -R u+w "$work" 2>/dev/null || true
            rm -rf "$work"
        else
            say "the scratch directory is kept: $work"
        fi
    fi
    exit "$status"
}
trap finish EXIT

wait_for_hub() {
    local tries=0
    until curl --silent --fail --max-time 5 --output /dev/null "$url/api/v1/meta"; do
        tries=$((tries + 1))
        [ "$tries" -lt 120 ] || die "the Hub does not answer on $url"
        sleep 0.5
    done
}
wait_for_hub

if [ "$backend" = process ]; then
    printf '%s\n%s\n' "$(cat "$work/otp")" "a long password for the soak test" |
        OPENSEAT_CONFIG_DIR=$config_dir "$cli" login --server "$url" --username admin \
            --password-stdin --admin >/dev/null 2>&1 || die "could not sign in to the Hub the script started"
fi

load() {
    (cd "$out" && uv run --quiet --no-project --with websockets "$here/load.py" --target "$target" "$@")
}
# wait_samples N: until N more rows are in the CSV.
wait_samples() {
    local wanted
    wanted=$(($(wc -l <"$out/samples.csv") + $1))
    while [ "$(wc -l <"$out/samples.csv")" -lt "$wanted" ]; do sleep 1; done
}

say "$("$cli" --version), backend $backend, load for $duration ($duration_s s) at speed $speed, results in $out"
echo baseline >"$phase_file"
"${as_root[@]}" python3 "$here/sample.py" --target "$target" --csv "$out/samples.csv" \
    --phase-file "$phase_file" --every "$every_s" &
sampler=$!
sleep 2
[ -s "$out/samples.csv" ] || die "the sampler wrote nothing"
# The sampler under sudo is a child of sudo; the row count shows it lives.
wait_samples 1

echo deploy >"$phase_file"
load deploy || die "the fixtures could not be deployed"

echo load >"$phase_file"
say "load begins: $(date '+%Y-%m-%d %H:%M:%S')"
load run --seconds "$duration_s" --speed "$speed" --out "$out/load.json" || die "the load ended with an error"
say "load ended: $(date '+%Y-%m-%d %H:%M:%S')"

echo deleting >"$phase_file"
load delete || die "the spaces could not be deleted"
echo settle >"$phase_file"
say "the spaces are deleted; waiting $settle before the last sample"
sleep "$settle_s"
wait_samples 1

status=0
python3 "$here/verdict.py" --csv "$out/samples.csv" --load "$out/load.json" \
    --warmup "$warmup_s" --slope-limit "$slope_limit" | tee "$out/verdict.txt" || status=1
