#!/usr/bin/env bash
# The installation of True Open Seat Hub, end to end, as docs/install.md
# ("Installing on a server") tells an operator to do it. It is the test of
# target T-1 and of the operator's journey CUJ-O1 of stage 1, and a worked
# example to read beside the guide.
#
#   tests/e2e/install.sh [--keep] [DIR]
#
# DIR holds the package that scripts/build-release.sh built,
# openseat-hub_<version>_amd64.deb. Default: target/dist.
#
# With --keep it stops after the backup and leaves everything in place:
# the package installed, the Hub running, the space serving, the
# administrator signed in with the packaged client. tests/e2e/upgrade.sh
# and the long run (tests/soak/soak.sh --backend systemd) go on from
# there. What they need to know is then in the file kept.env of the work
# directory, as shell assignments; name the directory with
# OPENSEAT_E2E_WORK so that you know where it is.
#
# Run it on a fresh, normally booted Ubuntu 24.04 machine that may be
# thrown away afterwards: it installs the package, starts the services,
# deploys an application, and removes the package again. Run it as an
# ordinary user who may use `sudo` without a password. The commands with
# `sudo` are the operator's; the others are a publisher's. It reaches
# pypi.org.
#
# It stops at the first step that does not work, prints the journal of the
# Hub's units, and exits 1. It always prints how long each step took.
#
# Environment:
#   OPENSEAT_E2E_PORT   the port the Hub listens on, on 127.0.0.1
#                       (default 8080)
#   OPENSEAT_E2E_WORK   the work directory; it must not exist yet.
#                       Default: a new temporary directory.
#   OPENSEAT_E2E_PYTHON the Python interpreter the Hub is configured with,
#                       in a place a unit can see (under /usr, or in a
#                       directory of its own under /opt). Default: the
#                       first that `openseat-hub detect-interpreters` finds
#                       in /usr/bin. The long run names a Python 3.13,
#                       which the Streamlit fixture needs.
#   OPENSEAT_E2E_REHEARSAL=1
#                       For a rehearsal in a systemd whose control groups
#                       have no memory, pids or cpu controller (a systemd
#                       in private namespaces, scripts/boot-systemd-ns.sh):
#                       `resource_limits` is taken out of
#                       `isolation.require` and is not required of `check`.
#                       Never set it on a normally booted host or in CI:
#                       there all six protections must hold.
#   OPENSEAT_E2E_WITHOUT_PAM=1
#                       The package is a release from before openseat-pam
#                       (stage 3c), as tests/e2e/upgrade.sh installs first
#                       when it upgrades from stage 1. The checks of
#                       openseat-pam are then NOT made, and the script says
#                       so; it checks instead that the package has none of
#                       its files. upgrade.sh checks what the new package
#                       brings. Every other installation must have them.
#   OPENSEAT_E2E_WITHOUT_SHIM=1
#                       The package is a release from before the shim of
#                       the `podman` kind (stage 4), as tests/e2e/upgrade.sh
#                       installs first when it upgrades from stage 1. The
#                       script then checks that the package has no
#                       /usr/lib/openseat/shim, and says so; upgrade.sh
#                       checks that the new package brings it. Every other
#                       installation must have it.
#   OPENSEAT_E2E_WITHOUT_MIX=1
#                       The package is a release from before openseat-mix
#                       (the type `elixir`), as tests/e2e/upgrade.sh may
#                       install first. The script then checks that the
#                       package has no /usr/lib/openseat/openseat-mix, and
#                       says so; upgrade.sh checks that the new package
#                       brings it. Every other installation must have it.
#   OPENSEAT_E2E_READABLE_HELPER=1
#                       The package is a release from before the helper's
#                       program had mode 0711 (GX-29), as tests/e2e/upgrade.sh
#                       may install first. The script then checks for the mode
#                       it had, 0755, and says so; upgrade.sh checks that the
#                       new package changes it.
#   OPENSEAT_E2E_WITHOUT_PAGES=1
#                       The package is a release from before the type
#                       `static`, as tests/e2e/upgrade.sh installs first when
#                       it upgrades from stage 1. The script then checks that
#                       the Hub refuses the type, and says so. Every other
#                       installation must publish finished pages.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
keep=0
if [ "${1:-}" = --keep ]; then
    keep=1
    shift
fi
dist=${1:-$repo/target/dist}
rehearsal=${OPENSEAT_E2E_REHEARSAL:-0}
without_pam=${OPENSEAT_E2E_WITHOUT_PAM:-0}
without_shim=${OPENSEAT_E2E_WITHOUT_SHIM:-0}
without_mix=${OPENSEAT_E2E_WITHOUT_MIX:-0}
readable_helper=${OPENSEAT_E2E_READABLE_HELPER:-0}
without_pages=${OPENSEAT_E2E_WITHOUT_PAGES:-0}
port=${OPENSEAT_E2E_PORT:-8080}

hub_host=localhost
content_domain=apps.test
hub_url="http://$hub_host:$port"
admin_password="a long password for the install test"
space=install-e2e
kept_space=install-e2e-kept
fixture=$repo/crates/openseat-hub/tests/fixtures/fastapi
units=(openseat-hub.service openseat-helper.service openseat-helper.socket)

# ---------------------------------------------------------------------------
# Helpers.

say() { echo "install-e2e: $*"; }

fail() {
    echo "install-e2e: FAILED in step \"$step_name\": $*" >&2
    exit 1
}

# step TITLE: starts a step, and notes how long the one before took.
step_name="before the first step"
step_started=$(date +%s)
started=$step_started
timings=()
step() {
    local now
    now=$(date +%s)
    if [ "$step_name" != "before the first step" ]; then
        timings+=("$(printf '%5d s  %s' $((now - step_started)) "$step_name")")
    fi
    step_name=$1
    step_started=$now
    printf '\n=== %s\n' "$step_name"
}

# wait_for SECONDS WHAT COMMAND...: runs the command twice a second until it
# succeeds. No wait in this script is without a limit.
wait_for() {
    local limit=$1 what=$2 deadline
    shift 2
    deadline=$(($(date +%s) + limit))
    until "$@"; do
        [ "$(date +%s)" -lt "$deadline" ] || fail "$what: not within $limit seconds"
        sleep 0.5
    done
}

# expect_path PATH OWNER:GROUP MODE
expect_path() {
    local found
    found=$(sudo stat -c '%U:%G %a' "$1") || fail "$1 does not exist"
    [ "$found" = "$2 $3" ] || fail "$1 is \"$found\"; it must be \"$2 $3\""
}

# set_key FILE KEY VALUE: replaces the value of the one line `KEY = ...`.
set_key() {
    [ "$(grep -c "^$2 = " "$1")" = 1 ] || fail "the example configuration has not exactly one line \`$2 = \`"
    sed -i "s|^$2 = .*|$2 = $3|" "$1"
}

# What a failed run leaves for the reader, and the times in every case.
report() {
    local status=$? now unit
    now=$(date +%s)
    timings+=("$(printf '%5d s  %s' $((now - step_started)) "$step_name")")
    if [ "$status" -ne 0 ]; then
        {
            echo
            echo "=== FAILED in step \"$step_name\" (exit status $status). What the host says:"
            echo "--- units of the Hub"
            sudo systemctl list-units --all --no-pager 'openseat-*' || true
            echo "--- failed units"
            sudo systemctl list-units --failed --no-pager || true
            for unit in $(sudo systemctl list-units --failed --plain --no-legend | awk '{print $1}'); do
                sudo systemctl status --no-pager --lines=30 "$unit" || true
            done
            echo "--- journal of the Hub and the helper since boot (the last 200 lines)"
            sudo journalctl --no-pager --boot --lines=200 "${units[@]/#/--unit=}" || true
            echo "--- journal of the units of instances and builds (the last 100 lines)"
            sudo journalctl --no-pager --boot --lines=100 --unit='openseat-i-*' --unit='openseat-b-*' || true
            echo "--- the work directory is kept: ${work:-none yet}"
        } >&2
    elif [ "$keep" -eq 0 ]; then
        rm -rf "${work:?}"
    fi
    echo
    echo "=== Time taken (target T-1: an installation in under 30 minutes)"
    printf '%s\n' "${timings[@]}"
    printf '%5d s  in all\n' $((now - started))
    if [ "$status" -eq 0 ] && [ "$keep" -eq 1 ]; then
        echo "install-e2e: PASSED; the installation is kept, see $work/kept.env"
    elif [ "$status" -eq 0 ]; then
        echo "install-e2e: PASSED"
    else
        echo "install-e2e: FAILED in step \"$step_name\""
    fi
}
trap report EXIT

# ---------------------------------------------------------------------------
step "0. The machine"

[ "$(id -u)" != 0 ] || fail "run this as an ordinary user who may use sudo: the publisher's steps must not be root's"
sudo -n true || fail "sudo asks for a password; this script cannot answer"
[ -d /run/systemd/system ] || fail "systemd is not this machine's service manager"
for tool in curl apt-get systemctl; do
    command -v "$tool" >/dev/null || fail "\`$tool\` is needed and was not found"
done
mapfile -t packages < <(find "$dist" -maxdepth 1 -name 'openseat-hub_*.deb')
[ "${#packages[@]}" = 1 ] || fail "expected one openseat-hub_*.deb in $dist, found ${#packages[@]}; run scripts/build-release.sh"
package=$(basename "${packages[0]}")
[ ! -e /usr/bin/openseat-hub ] || fail "/usr/bin/openseat-hub exists: this machine is not fresh"
# A package removed without purge leaves its configuration files
# (/etc/pam.d/openseat, the AppArmor profile) and dpkg's record of them; an
# older package installed now would get them as obsolete configuration
# files. A fresh machine has none.
dpkg_state=$(dpkg-query -W -f='${db:Status-Status}' openseat-hub 2>/dev/null || true)
case "$dpkg_state" in
"" | not-installed) ;;
*) fail "dpkg knows openseat-hub in the state \"$dpkg_state\": an earlier installation was not purged, and its configuration files would carry over; purge it first (sudo apt-get purge openseat-hub)" ;;
esac
# shellcheck disable=SC1091
say "$(. /etc/os-release && echo "$PRETTY_NAME"), $(systemctl --version | head -1), $package"
if [ -n "${OPENSEAT_E2E_WORK:-}" ]; then
    [ ! -e "$OPENSEAT_E2E_WORK" ] || fail "the work directory $OPENSEAT_E2E_WORK (OPENSEAT_E2E_WORK) exists already"
    mkdir -p "$OPENSEAT_E2E_WORK"
    work=$(cd "$OPENSEAT_E2E_WORK" && pwd)
else
    work=$(mktemp -d)
fi

# ---------------------------------------------------------------------------
step "1. Install the package"

# apt-get, not dpkg: what the package depends on (passt, libnss-systemd)
# must come from its own `Depends`.
sudo apt-get update
(cd "$dist" && sudo apt-get install -y "./$package")

say "the files, their owners and modes (stage 1, section 1)"
expect_path /usr/bin/openseat-hub root:root 755
expect_path /usr/bin/openseat root:root 755
if [ "$readable_helper" = 1 ]; then
    say "the helper has its mode of before, 0755: OPENSEAT_E2E_READABLE_HELPER=1 says that $package is from before 0711"
    expect_path /usr/lib/openseat/openseat-helper root:root 755
else
    expect_path /usr/lib/openseat/openseat-helper root:root 711
fi
expect_path /usr/lib/openseat/uv root:root 755
if [ "$without_shim" = 1 ]; then
    say "NOT CHECKED: the shim. OPENSEAT_E2E_WITHOUT_SHIM=1 says that $package is from before it (stage 4)"
    # Said, and seen: asked of the package file, as for openseat-pam below.
    if dpkg-deb -c "$dist/$package" | awk '$NF == "./usr/lib/openseat/shim" { found = 1 } END { exit !found }'; then
        fail "OPENSEAT_E2E_WITHOUT_SHIM=1, but the package has /usr/lib/openseat/shim"
    fi
else
    expect_path /usr/lib/openseat/shim root:root 755
fi
if [ "$without_mix" = 1 ]; then
    say "NOT CHECKED: openseat-mix. OPENSEAT_E2E_WITHOUT_MIX=1 says that $package is from before it"
    if dpkg-deb -c "$dist/$package" | awk '$NF == "./usr/lib/openseat/openseat-mix" { found = 1 } END { exit !found }'; then
        fail "OPENSEAT_E2E_WITHOUT_MIX=1, but the package has /usr/lib/openseat/openseat-mix"
    fi
else
    expect_path /usr/lib/openseat/openseat-mix root:root 755
fi
expect_path /usr/share/openseat/hub.toml.example root:root 644
for unit in "${units[@]}"; do
    expect_path "/usr/lib/systemd/system/$unit" root:root 644
done
expect_path /etc/openseat root:root 755
expect_path /etc/openseat/hub.toml root:openseat 640
expect_path /etc/openseat/keys openseat:openseat 700
expect_path /var/lib/openseat openseat:openseat 700
for dir in bundles envs builds spaces logs logs/instances logs/builds logs/deployments; do
    expect_path "/var/lib/openseat/$dir" openseat:openseat 700
done
expect_path /run/openseat openseat:openseat 711
expect_path /run/openseat/i openseat:openseat 711
expect_path /run/openseat/b openseat:openseat 711
expect_path /run/openseat-netns root:root 755
expect_path /run/openseat-helper root:openseat 750
expect_path /run/openseat-helper/helper.sock openseat:openseat 600

say "the Hub's user"
account=$(getent passwd openseat) || fail "the package did not create the user openseat"
IFS=: read -r _ _ hub_uid _ _ hub_home hub_shell <<<"$account"
if [ "$hub_uid" -le 0 ] || [ "$hub_uid" -ge 1000 ]; then fail "openseat is not a system user: its id is $hub_uid"; fi
[ "$hub_home" = /var/lib/openseat ] || fail "the home of openseat is $hub_home"
[ "$hub_shell" = /usr/sbin/nologin ] || fail "openseat has the login shell $hub_shell"

say "what the package depends on is here"
[ -x /usr/bin/pasta ] || fail "/usr/bin/pasta is missing: the package must depend on passt"
grep -Eq '^passwd:.*systemd' /etc/nsswitch.conf ||
    fail "/etc/nsswitch.conf does not list systemd for passwd: the package must depend on libnss-systemd"
/usr/lib/openseat/uv --version
openseat-hub --version
openseat --version

say "systemd accepts the units"
verified=$(sudo systemd-analyze verify "${units[@]/#//usr/lib/systemd/system/}" 2>&1) ||
    fail "systemd-analyze verify refuses the units: $verified"
# It also speaks of other units of the machine; only ours matter here.
if grep openseat <<<"$verified"; then fail "systemd-analyze verify complains about the units"; fi

if [ "$without_pam" = 1 ]; then
    say "NOT CHECKED: openseat-pam. OPENSEAT_E2E_WITHOUT_PAM=1 says that $package is from before it (stage 3c)"
    # Said, and seen: the package itself has none of its files. Its
    # contents are asked of the package file, not of dpkg's database or the
    # file system, which may hold what an earlier installation left.
    pam_files=$(dpkg-deb -c "$dist/$package" | awk '{ print $NF }' |
        grep -E 'openseat-pam|/etc/pam\.d/openseat$|pam\.toml' || true)
    [ -z "$pam_files" ] || fail "OPENSEAT_E2E_WITHOUT_PAM=1, but the package has files of openseat-pam: $pam_files"
else
    say "openseat-pam is installed, and its socket is not enabled: host-account sign-in is optional"
    expect_path /usr/lib/openseat/openseat-pam root:root 755
    expect_path /usr/lib/systemd/system/openseat-pam.socket root:root 644
    expect_path /usr/lib/systemd/system/openseat-pam@.service root:root 644
    expect_path /etc/pam.d/openseat root:root 644
    expect_path /etc/openseat/pam.toml root:root 644
    expect_path /run/openseat-pam root:openseat 750
    expect_path /run/openseat-pam/u root:root 700
    verified=$(sudo systemd-analyze verify /usr/lib/systemd/system/openseat-pam.socket \
        /usr/lib/systemd/system/openseat-pam@.service 2>&1) ||
        fail "systemd-analyze verify refuses the units of openseat-pam: $verified"
    if grep openseat-pam <<<"$verified"; then fail "systemd-analyze verify complains about the units of openseat-pam"; fi
    [ "$(systemctl is-enabled openseat-pam.socket)" = disabled ] || fail "the package enabled openseat-pam.socket"
    if systemctl is-active --quiet openseat-pam.socket; then fail "the package started openseat-pam.socket"; fi
fi

say "the package enabled both units, started the helper's socket, and left the Hub stopped"
[ "$(systemctl is-enabled openseat-helper.socket)" = enabled ] || fail "openseat-helper.socket is not enabled"
[ "$(systemctl is-enabled openseat-hub.service)" = enabled ] || fail "openseat-hub.service is not enabled"
systemctl is-active --quiet openseat-helper.socket || fail "openseat-helper.socket is not active"
if systemctl is-active --quiet openseat-hub.service; then
    fail "the Hub runs before its configuration was written"
fi

# ---------------------------------------------------------------------------
step "2. Write /etc/openseat/hub.toml"

# The interpreter: the first Python that `detect-interpreters` finds in
# /usr/bin, the distribution's own. An operator pastes what it prints.
# Or the one named by OPENSEAT_E2E_PYTHON, with the version it reports.
if [ -n "${OPENSEAT_E2E_PYTHON:-}" ]; then
    python_path=$OPENSEAT_E2E_PYTHON
    python_version=$("$python_path" -c 'import platform; print(platform.python_version())') ||
        fail "the interpreter $python_path (OPENSEAT_E2E_PYTHON) cannot be run"
else
    detected=$(openseat-hub detect-interpreters)
    python_path=$(sed -n 's|^path = "\(/usr/bin/python[^"]*\)"$|\1|p' <<<"$detected" | head -n 1)
    [ -n "$python_path" ] || fail "detect-interpreters found no Python in /usr/bin: $detected"
    python_version=$(grep -B1 -F "path = \"$python_path\"" <<<"$detected" | sed -n 's|^version = "\(.*\)"$|\1|p')
    [ -n "$python_version" ] || fail "detect-interpreters printed no version for $python_path"
fi
say "Python $python_version at $python_path"

# The shipped example with the fewest changes: the Hub's name, plain HTTP
# on the loopback address (so cookies without TLS, for this test only), the
# content domain, and the interpreter. Everything else is the default: the
# `systemd` backend, all six protections required, the package's own uv,
# builds that may reach pypi.org.
cp /usr/share/openseat/hub.toml.example "$work/hub.toml"
set_key "$work/hub.toml" hub_host "\"$hub_host\""
set_key "$work/hub.toml" listen "\"127.0.0.1:$port\""
set_key "$work/hub.toml" allow_insecure_cookies true
set_key "$work/hub.toml" domain "\"$content_domain\""
set_key "$work/hub.toml" version "\"$python_version\""
set_key "$work/hub.toml" path "\"$python_path\""
if [ "$rehearsal" = 1 ]; then
    say "REHEARSAL: resource_limits is not required; this machine cannot enforce it"
    [ "$(grep -c '^    "resource_limits",$' "$work/hub.toml")" = 1 ] || fail "the example configuration does not require resource_limits on a line of its own"
    sed -i '/^    "resource_limits",$/d' "$work/hub.toml"
fi
diff /usr/share/openseat/hub.toml.example "$work/hub.toml" || true
sudo install -o root -g openseat -m 0640 "$work/hub.toml" /etc/openseat/hub.toml

# ---------------------------------------------------------------------------
step "3. Check the host, create the administrator, start the services"

# As the Hub's user: the helper serves nobody else, and what the Hub's
# commands write must belong to it.
check=$(sudo -u openseat openseat-hub check) || {
    echo "$check"
    fail "openseat-hub check found problems"
}
echo "$check"
grep -q ' (Systemd): the six protections$' <<<"$check" || fail "check did not test the systemd backend"
grep -q 'probed now: the helper attempted' <<<"$check" || fail "check did not probe the host"
for protection in fs_isolation distinct_identity resource_limits peer_isolation network_policy survives_hub_restart; do
    if [ "$rehearsal" = 1 ] && [ "$protection" = resource_limits ]; then continue; fi
    line=$(grep "^  $protection: " <<<"$check") || fail "check does not report $protection"
    case "$line" in
    *"instances present"*"builds present"*) ;;
    *) fail "$protection is not present for instances and builds: $line" ;;
    esac
done
if [ "$rehearsal" = 1 ]; then
    # The one protection this machine lacks is reported; nothing else may be.
    checked=$(grep -v -e '^  resource_limits: ' -e 'NOT FIT FOR UNTRUSTED CODE' <<<"$check")
else
    checked=$check
fi
if grep -E 'MISSING|PARTIAL|PENDING|NOT PROBED|NOT FOUND|WRONG VERSION|PROBLEM|NOT FIT FOR UNTRUSTED CODE' <<<"$checked"; then
    fail "check reports something missing"
fi
grep -q "^  python $python_version: found at $python_path " <<<"$check" || fail "check did not find the interpreter"
grep -q '^  uv: found at /usr/lib/openseat/uv ' <<<"$check" || fail "check did not find the package's uv"
if [ "$rehearsal" != 1 ]; then
    [ "$(tail -n 1 <<<"$check")" = "result: ready" ] || fail "check does not end with \"result: ready\""
fi

# While the Hub is stopped: one process holds the database at a time.
one_time_password=$(sudo -u openseat openseat-hub init-admin)
[ -n "$one_time_password" ] || fail "init-admin printed no one-time password"
expect_path /var/lib/openseat/hub.db openseat:openseat 600

sudo systemctl enable --now openseat-helper.socket openseat-hub.service

hub_answers() {
    if sudo systemctl is-failed --quiet openseat-hub.service; then fail "openseat-hub.service failed"; fi
    curl --silent --fail --max-time 5 --output /dev/null "$hub_url/api/v1/meta"
}
wait_for 60 "the Hub answers on $hub_url" hub_answers
for unit in "${units[@]}"; do
    systemctl is-active --quiet "$unit" || fail "$unit is not active"
done
expect_path /var/lib/openseat/layout_version openseat:openseat 600
hub_pid=$(systemctl show --property=MainPID --value openseat-hub.service)
[ "$(ps -o user= -p "$hub_pid")" = openseat ] || fail "the Hub does not run as openseat"
helper_pid=$(systemctl show --property=MainPID --value openseat-helper.service)
[ "$(ps -o user= -p "$helper_pid")" = root ] || fail "the helper does not run as root"

# ---------------------------------------------------------------------------
step "4. A publisher signs in, deploys and opens the application"

# From here on without sudo, with the packaged client. Its token goes to a
# directory of this run, not to ~/.config.
export OPENSEAT_CONFIG_DIR="$work/client"

# The one-time password on the first line, the new password on the second.
printf '%s\n%s\n' "$one_time_password" "$admin_password" |
    openseat login --server "$hub_url" --username admin --password-stdin

mkdir "$work/$space"
cp "$fixture"/* "$work/$space/"
cd "$work/$space"
openseat init --name "$space"
timeout 900 openseat deploy || fail "the deployment failed"

# The space is private: a request needs a token.
token=$(openseat tokens create --label install-e2e --scope read | awk '$1 == "token:" { print $2 }')
[ -n "$token" ] || fail "\`openseat tokens create\` printed no token"

# ask SPACE: what the application answers through the Hub. The content
# domain does not resolve, so the space is named in the Host header.
answer=
ask() {
    answer=$(curl --silent --fail --max-time 10 -H "Host: $1.$content_domain:$port" \
        -H "Authorization: Bearer $token" "http://127.0.0.1:$port/")
}
# instance_of ANSWER: the id of the instance that answered.
instance_of() {
    "$python_path" -c 'import json, sys; print(json.loads(sys.argv[1])["instance"])' "$1"
}
# same_json A B
same_json() {
    "$python_path" -c 'import json, sys; sys.exit(json.loads(sys.argv[1]) != json.loads(sys.argv[2]))' "$1" "$2"
}

wait_for 60 "the application answers through the Hub" ask "$space"
say "the application answers: $answer"
instance=$(instance_of "$answer")
[[ "$instance" =~ ^[a-z2-7]{12}$ ]] || fail "the instance id \"$instance\" is not 12 base-32 characters"
expected="{\"fixture\": \"fastapi\", \"version\": \"1\", \"instance\": \"$instance\", \"greeting\": \"hello\", \"secret\": \"\"}"
same_json "$answer" "$expected" || fail "the application answered $answer, not $expected"

# Without the token nobody gets in.
refused=$(curl --silent --max-time 10 --output /dev/null --write-out '%{http_code}' \
    -H "Host: $space.$content_domain:$port" "http://127.0.0.1:$port/")
[ "$refused" = 401 ] || fail "a request without a token got status $refused, not 401"

status=$(openseat status)
echo "$status"
grep -q "$space" <<<"$status" || fail "\`openseat status\` does not name the space"
grep -q "$instance" <<<"$status" || fail "\`openseat status\` does not list the instance $instance"

logs_show_the_server() { openseat logs | grep -q "Uvicorn running"; }
wait_for 30 "\`openseat logs\` shows the application's output" logs_show_the_server
openseat logs --limit 5

say "the instance is a unit of its own, of an unprivileged user, in its own network namespace"
instance_unit=openseat-i-$instance.service
systemctl is-active --quiet "$instance_unit" || fail "$instance_unit is not active"
instance_pid=$(systemctl show --property=MainPID --value "$instance_unit")
instance_uid=$(ps -o uid= -p "$instance_pid" | tr -d ' ')
if [ "$instance_uid" -lt 61184 ] || [ "$instance_uid" -gt 65519 ]; then
    fail "the instance runs as user id $instance_uid, outside isolation.uid_range"
fi
[ "$instance_uid" != "$hub_uid" ] || fail "the instance runs as the Hub's user"
host_network=$(sudo readlink /proc/1/ns/net)
instance_network=$(sudo readlink "/proc/$instance_pid/ns/net")
[ "$instance_network" != "$host_network" ] || fail "the instance is in the host's network namespace"
systemctl is-active --quiet "openseat-n-i-$instance.service" || fail "the instance's network unit is not active"
systemctl status --no-pager --lines=0 "$instance_unit"

say "what the deployment left on disk has the owners and modes of stage 1, section 1"
data_dir=$(sudo find /var/lib/openseat/spaces -mindepth 2 -maxdepth 2 -name data -printf '%U %m\n')
[ "$data_dir" = "$instance_uid 700" ] || fail "the space's data directory is \"$data_dir\"; it must be \"$instance_uid 700\""
loose=$(sudo find /var/lib/openseat/logs -type f \( ! -user openseat -o ! -perm 600 \))
[ -z "$loose" ] || fail "log files that are not openseat's with mode 0600: $loose"
# Environments, envs/<key>, and unpacked bundles, bundles/<space>/<bundle>.
read_only() { sudo find "$@" \( ! -user openseat -o -perm /222 \) ! -type l -print -quit; }
loose=$(read_only /var/lib/openseat/envs -mindepth 1)
[ -z "$loose" ] || fail "an environment is not the Hub's and read-only: $loose"
loose=$(read_only /var/lib/openseat/bundles -mindepth 2)
[ -z "$loose" ] || fail "a bundle is not the Hub's and read-only: $loose"

# The type `static` needs no tool: its deployment is a run whose output is
# handed over as a rendered document's is. The host tests run the helper and
# the Hub outside their packaged units, so what those units refuse, such as
# openat2, is met here alone.
pages=install-e2e-pages
mkdir -p "$work/$pages/parts"
printf 'schema_version = 1\n\n[space]\nname = "%s"\ntype = "static"\n' "$pages" >"$work/$pages/openseat.toml"
printf '<p>install-e2e page</p>\n' >"$work/$pages/index.html"
printf 'p { color: black }\n' >"$work/$pages/parts/style.css"
if [ "$without_pages" = 1 ]; then
    say "finished pages are refused: OPENSEAT_E2E_WITHOUT_PAGES=1 says that $package is from before the type static"
    if refusal=$(cd "$work/$pages" && timeout 300 openseat deploy 2>&1); then
        fail "the Hub took finished pages, which $package is said not to know"
    fi
    grep -q 'has no content type `static`' <<<"$refusal" || fail "finished pages were refused for another reason: $refusal"
else
    say "a published output is taken over by the helper and served by the Hub, each in its packaged unit"
    (cd "$work/$pages" && timeout 300 openseat deploy) || fail "the deployment of finished pages failed"
    # page PATH: a file of that space through the Hub.
    page() {
        curl --silent --fail --max-time 10 -H "Host: $pages.$content_domain:$port" \
            -H "Authorization: Bearer $token" "http://127.0.0.1:$port$1"
    }
    [ "$(page /)" = '<p>install-e2e page</p>' ] || fail "the published page is not served"
    [ "$(page /parts/style.css)" = 'p { color: black }' ] || fail "a file below the published page is not served"
    loose=$(read_only /var/lib/openseat/outputs -mindepth 3)
    [ -z "$loose" ] || fail "a published output is not the Hub's and read-only: $loose"
    (cd "$work/$pages" && openseat delete --yes)
fi

# ---------------------------------------------------------------------------
step "5. Restart the Hub, back up, delete, remove the package"

say "the instance outlives a restart of the Hub (gate G-6)"
sudo systemctl restart openseat-hub.service
wait_for 60 "the Hub answers again" hub_answers
wait_for 60 "the application answers after the restart" ask "$space"
[ "$(instance_of "$answer")" = "$instance" ] || fail "after the restart another instance answers: $answer"
[ "$(systemctl show --property=MainPID --value "$instance_unit")" = "$instance_pid" ] ||
    fail "the instance was restarted with the Hub"

say "a backup, while the Hub runs"
sudo install -d -o openseat -g openseat -m 0700 /var/backups/openseat
sudo -u openseat openseat-hub backup /var/backups/openseat/install-e2e
for file in hub.db layout_version keys; do
    sudo test -e "/var/backups/openseat/install-e2e/$file" || fail "the backup has no $file"
done

if [ "$keep" -eq 1 ]; then
    # What the scripts that go on from here need, as shell assignments.
    {
        printf 'port=%q\n' "$port"
        printf 'hub_url=%q\n' "$hub_url"
        printf 'content_domain=%q\n' "$content_domain"
        printf 'space=%q\n' "$space"
        printf 'project=%q\n' "$work/$space"
        printf 'instance=%q\n' "$instance"
        printf 'token=%q\n' "$token"
        printf 'python_path=%q\n' "$python_path"
        printf 'client_dir=%q\n' "$OPENSEAT_CONFIG_DIR"
        printf 'admin_password=%q\n' "$admin_password"
    } >"$work/kept.env"
    chmod 0600 "$work/kept.env"
    cd "$repo"
    exit 0
fi

# A second space, left running on purpose: removing the package must stop
# its instance. The environment is the one already built.
mkdir "$work/$kept_space"
cp "$fixture"/* "$work/$kept_space/"
(cd "$work/$kept_space" && openseat init --name "$kept_space" && timeout 900 openseat deploy) ||
    fail "the second deployment failed"
wait_for 60 "the second application answers" ask "$kept_space"
kept_unit=openseat-i-$(instance_of "$answer").service
systemctl is-active --quiet "$kept_unit" || fail "$kept_unit is not active"
kept_run_dir=/run/openseat/i/$(instance_of "$answer")
sudo test -d "$kept_run_dir" || fail "the instance has no runtime directory $kept_run_dir"

say "deleting a space stops its instance"
openseat delete --yes
instance_is_gone() { ! systemctl is-active --quiet "$instance_unit"; }
wait_for 30 "$instance_unit stops" instance_is_gone
systemctl is-active --quiet "$kept_unit" || fail "deleting one space stopped the other's instance"
cd "$repo"

say "removing the package stops the Hub, the helper and every instance"
sudo apt-get remove -y openseat-hub
for unit in "${units[@]}" "$kept_unit"; do
    if systemctl is-active --quiet "$unit"; then fail "$unit is still active after the removal"; fi
done
left=$(systemctl list-units --all --plain --no-legend 'openseat-*' | awk '$3 != "inactive" && $3 != "failed"')
[ -z "$left" ] || fail "units of the Hub are left running: $left"
left=$(pgrep --list-full --uid openseat || true)
[ -z "$left" ] || fail "processes of the user openseat are left: $left"
left=$(ps -e -o uid=,pid=,args= | awk '$1 >= 61184 && $1 <= 65519')
[ -z "$left" ] || fail "processes of instance users are left: $left"
left=$(pgrep --list-full --full '^/usr/bin/pasta .*openseat' || true)
[ -z "$left" ] || fail "pasta processes of instances are left: $left"
left=$(find /run/userdb -name 'openseat-u*')
[ -z "$left" ] || fail "accounts of instance users are left: $left"
# The instance that was left running had a runtime directory.
left=$(sudo find /run/openseat/i /run/openseat/b /run/openseat/p -mindepth 1 2>/dev/null || true)
[ -z "$left" ] || fail "runtime directories of instances, builds or probes are left: $left"
[ ! -e /usr/bin/openseat-hub ] || fail "/usr/bin/openseat-hub is still there"
[ ! -e /usr/lib/systemd/system/openseat-hub.service ] || fail "the Hub's unit file is still there"
# Removal keeps what cannot be made again.
expect_path /var/lib/openseat/hub.db openseat:openseat 600
expect_path /etc/openseat/hub.toml root:openseat 640
expect_path /etc/openseat/keys openseat:openseat 700
