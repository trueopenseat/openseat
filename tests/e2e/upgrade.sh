#!/usr/bin/env bash
# An upgrade of True Open Seat Hub from one package version to the next,
# and the way back, as docs/upgrade.md tells an operator to do them. It is
# the test of the operator's journey CUJ-O5 of stage 1 and of "Rollout and
# upgrade" of the core, and a worked example to read beside the guide.
#
#   tests/e2e/upgrade.sh [OLD_DIR [NEW_DIR]]
#
# OLD_DIR holds the package to upgrade from, NEW_DIR the one to upgrade
# to; each holds one openseat-hub_<version>_amd64.deb. Defaults:
# target/dist and target/dist-next. To build two versions of one source:
#
#   scripts/build-release.sh
#   OPENSEAT_RELEASE_VERSION=0.1.1 scripts/build-release.sh --out target/dist-next
#
# By default both packages come from this source, so the database migration
# of the upgrade is the empty one: the new Hub finds every migration applied.
#
# OPENSEAT_E2E_OLD_SOURCE names the source tree the OLD package was built
# from, when that is another one; the NEW package must be built from the
# source this script is part of. The script reads the database migrations
# of each tree (crates/openseat-store/migrations/sqlite) and requires that
# the old Hub applied exactly its own, and the new Hub, when it started,
# all of its own. CI builds the old package from the last commit of stage 1,
# which has migration 1 only, so the upgrade applies the migrations of
# stage 2a (2 to 5) to a database with a space in use:
#
#   git worktree add ../stage-1 779cd4f0bb07bd62eff971518a4fe264320250b9
#   (cd ../stage-1 && scripts/build-release.sh --out "$PWD/target/dist-stage-1")
#   OPENSEAT_RELEASE_VERSION=0.1.1 scripts/build-release.sh --out target/dist-next
#   OPENSEAT_E2E_OLD_SOURCE=../stage-1 tests/e2e/upgrade.sh ../stage-1/target/dist-stage-1 target/dist-next
#
# On the upgraded Hub the script also deploys and runs a job, with the local
# administrator signed in again. Where the old Hub had no jobs, it first
# requires that the publisher's token of before is refused a run: such a
# token has no `run` scope (docs/upgrade.md).
#
# Run it as tests/e2e/install.sh is run: on a fresh, normally booted
# Ubuntu 24.04 machine that may be thrown away, as an ordinary user who
# may use `sudo` without a password. It installs the old package with
# `tests/e2e/install.sh --keep` (see there for the environment variables,
# which apply here too), and ends with the package removed.
#
# It stops at the first step that does not work and exits 1.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
old_dist=${1:-$repo/target/dist}
new_dist=${2:-$repo/target/dist-next}
old_source=${OPENSEAT_E2E_OLD_SOURCE:-$repo}
units=(openseat-hub.service openseat-helper.service openseat-helper.socket)
backup=/var/backups/openseat/before-upgrade

say() { echo "upgrade-e2e: $*"; }

step_name="before the first step"
fail() {
    echo "upgrade-e2e: FAILED in step \"$step_name\": $*" >&2
    exit 1
}
step() {
    step_name=$1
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

client=
pg_cluster=
report() {
    local status=$?
    if [ -n "$client" ]; then kill "$client" 2>/dev/null || true; fi
    if [ "$status" -ne 0 ]; then
        {
            echo
            echo "=== FAILED in step \"$step_name\" (exit status $status). What the host says:"
            sudo systemctl list-units --all --no-pager 'openseat-*' || true
            echo "--- journal of the Hub and the helper (the last 150 lines)"
            sudo journalctl --no-pager --boot --lines=150 "${units[@]/#/--unit=}" || true
            if [ -n "$pg_cluster" ]; then
                # Step 3b: the PostgreSQL server's state and its own log.
                echo "--- PostgreSQL: the clusters, their units and the last 80 lines of the log of $pg_cluster"
                pg_lsclusters || true
                sudo systemctl status --no-pager --lines=0 'postgresql*' || true
                sudo journalctl --no-pager --boot --lines=40 --unit='postgresql*' || true
                sudo tail -n 80 "/var/log/postgresql/postgresql-${pg_cluster/ /-}.log" || true
            fi
            echo "--- the work directory is kept: ${work:-none yet}"
        } >&2
        echo "upgrade-e2e: FAILED in step \"$step_name\""
    else
        rm -rf "${work:?}"
        echo "upgrade-e2e: PASSED"
    fi
}
trap report EXIT

# ---------------------------------------------------------------------------
step "0. The two packages"

# one_package DIR: the one package in a directory.
one_package() {
    local found
    mapfile -t found < <(find "$1" -maxdepth 1 -name 'openseat-hub_*.deb')
    [ "${#found[@]}" = 1 ] || fail "expected one openseat-hub_*.deb in $1, found ${#found[@]}; see the top of this script"
    echo "${found[0]}"
}
old_package=$(one_package "$old_dist")
new_package=$(one_package "$new_dist")
old_version=$(dpkg-deb --field "$old_package" Version)
new_version=$(dpkg-deb --field "$new_package" Version)
dpkg --compare-versions "$new_version" gt "$old_version" ||
    fail "$new_package has version $new_version, which is not above $old_version"
say "from $old_version to $new_version"

# migration_numbers SOURCE: the numbers of the database migrations a source
# tree has, in order, separated by spaces.
migration_numbers() {
    local dir=$1/crates/openseat-store/migrations/sqlite
    [ -d "$dir" ] || fail "$dir does not exist: is $1 a source tree of the Hub?"
    find "$dir" -maxdepth 1 -name '[0-9][0-9][0-9][0-9]_*.sql' -printf '%f\n' |
        sed 's/_.*//; s/^0*//' | sort -n | paste -s -d ' ' -
}
old_migrations=$(migration_numbers "$old_source")
new_migrations=$(migration_numbers "$repo")
[ -n "$old_migrations" ] || fail "$old_source has no migrations"
say "migrations of the old source ($old_source): $old_migrations; of the new: $new_migrations"
case " $new_migrations " in
*" $old_migrations "*) ;;
*) fail "the new source does not have every migration of the old one" ;;
esac
# openseat-pam (stage 3c): in the new package always; in the old one only
# if it was built from a source that has it. A package from before it is
# installed without the checks of openseat-pam (install.sh says so), and
# the upgrade must bring its files.
has_pam() { # has_pam PACKAGE: prints 1 if the package has the program, else 0
    if dpkg-deb -c "$1" | awk '$NF == "./usr/lib/openseat/openseat-pam" { found = 1 } END { exit !found }'; then
        echo 1
    else
        echo 0
    fi
}
old_has_pam=$(has_pam "$old_package")
[ "$(has_pam "$new_package")" = 1 ] || fail "$new_package has no /usr/lib/openseat/openseat-pam"
if [ -d "$old_source/crates/openseat-pam" ]; then source_has_pam=1; else source_has_pam=0; fi
[ "$old_has_pam" = "$source_has_pam" ] ||
    fail "$old_package does not match its source $old_source: openseat-pam in the package: $old_has_pam, in the source: $source_has_pam"
if [ "$old_has_pam" = 0 ]; then
    say "$old_version has no openseat-pam: the upgrade must bring it, with its socket neither enabled nor started"
fi
# The shim of the `podman` kind (stage 4), by the same rule.
has_shim() { # has_shim PACKAGE: prints 1 if the package has the shim, else 0
    if dpkg-deb -c "$1" | awk '$NF == "./usr/lib/openseat/shim" { found = 1 } END { exit !found }'; then
        echo 1
    else
        echo 0
    fi
}
old_has_shim=$(has_shim "$old_package")
[ "$(has_shim "$new_package")" = 1 ] || fail "$new_package has no /usr/lib/openseat/shim"
if [ -d "$old_source/crates/openseat-shim" ]; then source_has_shim=1; else source_has_shim=0; fi
[ "$old_has_shim" = "$source_has_shim" ] ||
    fail "$old_package does not match its source $old_source: the shim in the package: $old_has_shim, in the source: $source_has_shim"
if [ "$old_has_shim" = 0 ]; then
    say "$old_version has no shim: the upgrade must bring it"
fi
# The program of Elixir builds, by the same rule.
has_mix() { # has_mix PACKAGE: prints 1 if the package has openseat-mix, else 0
    if dpkg-deb -c "$1" | awk '$NF == "./usr/lib/openseat/openseat-mix" { found = 1 } END { exit !found }'; then
        echo 1
    else
        echo 0
    fi
}
old_has_mix=$(has_mix "$old_package")
[ "$(has_mix "$new_package")" = 1 ] || fail "$new_package has no /usr/lib/openseat/openseat-mix"
if [ -d "$old_source/crates/openseat-mix" ]; then source_has_mix=1; else source_has_mix=0; fi
[ "$old_has_mix" = "$source_has_mix" ] ||
    fail "$old_package does not match its source $old_source: openseat-mix in the package: $old_has_mix, in the source: $source_has_mix"
if [ "$old_has_mix" = 0 ]; then
    say "$old_version has no openseat-mix: the upgrade must bring it"
fi
# The helper's program, which others than root may read in a package from
# before mode 0711 (GX-29).
readable_helper() { # readable_helper PACKAGE: prints 1 if they may, else 0
    if dpkg-deb -c "$1" | awk '$NF == "./usr/lib/openseat/openseat-helper" && $1 == "-rwxr-xr-x" { found = 1 } END { exit !found }'; then
        echo 1
    else
        echo 0
    fi
}
old_readable_helper=$(readable_helper "$old_package")
if [ "$old_readable_helper" = 1 ]; then
    say "others than root may read the helper's program of $old_version: the upgrade must end that"
fi
# The type of finished pages, which stage 1 did not have.
old_without_pages=0
if [ ! -e "$old_source/crates/openseat-content/builtin/static.star" ]; then old_without_pages=1; fi
work=$(mktemp -d)

# ---------------------------------------------------------------------------
step "1. Install $old_version, start it, deploy (tests/e2e/install.sh --keep)"

OPENSEAT_E2E_WORK=$work/install OPENSEAT_E2E_WITHOUT_PAM=$((1 - old_has_pam)) \
    OPENSEAT_E2E_WITHOUT_SHIM=$((1 - old_has_shim)) \
    OPENSEAT_E2E_WITHOUT_MIX=$((1 - old_has_mix)) \
    OPENSEAT_E2E_READABLE_HELPER=$old_readable_helper \
    OPENSEAT_E2E_WITHOUT_PAGES=$old_without_pages \
    "$repo/tests/e2e/install.sh" --keep "$old_dist"
# Assigned here, so that every name used below is known to be set.
port='' hub_url='' content_domain='' space='' project='' instance='' token='' python_path='' client_dir='' admin_password=''
# shellcheck disable=SC1091
. "$work/install/kept.env"
export OPENSEAT_CONFIG_DIR=$client_dir
[ "$(openseat-hub --version | awk '{print $NF}')" = "$old_version" ] || fail "the installed Hub is not version $old_version"

# What an instance is to systemd: its unit, its first process, when the
# unit became active, and how often systemd restarted it.
unit_facts() {
    systemctl show --property=MainPID,ActiveEnterTimestampMonotonic,NRestarts,ActiveState "$1" | sort | tr '\n' ' '
}
main_pid() { systemctl show --property=MainPID --value "$1"; }
# sudo python: the database and the keys are the Hub's, mode 0600.
# query SQL: the rows of a read-only query, one line each, the columns
# separated by spaces.
query() {
    sudo "$python_path" -c '
import sqlite3, sys
db = sqlite3.connect("file:/var/lib/openseat/hub.db?mode=ro", uri=True)
for row in db.execute(sys.argv[1]).fetchall():
    print(" ".join(str(value) for value in row))' "$1"
}
# The numbers of the migrations the database has, as migration_numbers
# prints them.
migrations() {
    query "SELECT number FROM schema_migrations ORDER BY number" | paste -s -d ' ' -
}
# The configuration and the keys: of every file its content, owner, mode
# and time of change; of every directory its owner and mode. (A directory's
# time of change moves when an entry is added to it.)
operator_files() {
    sudo find /etc/openseat -type f -exec sha256sum {} + | sort -k 2
    sudo find /etc/openseat -type f -exec stat -c '%n %U:%G %a %Y' {} + | sort
    sudo find /etc/openseat -type d -exec stat -c '%n %U:%G %a' {} + | sort
}
# Only the content of the files, for a comparison across a restore, which
# copies the keys anew.
file_contents() { grep -E '^[0-9a-f]{64} ' "$@"; }
answer=
ask() {
    answer=$(curl --silent --fail --max-time 10 -H "Host: $space.$content_domain:$port" \
        -H "Authorization: Bearer $token" "http://127.0.0.1:$port/")
}
field() { # field ANSWER NAME
    "$python_path" -c 'import json, sys; print(json.loads(sys.argv[1])[sys.argv[2]])' "$1" "$2"
}
hub_answers() {
    if sudo systemctl is-failed --quiet openseat-hub.service; then fail "openseat-hub.service failed"; fi
    curl --silent --fail --max-time 5 --output /dev/null "$hub_url/api/v1/meta"
}
served_version() {
    curl --silent --fail --max-time 5 "$hub_url/api/v1/meta" |
        "$python_path" -c 'import json, sys; print(json.load(sys.stdin)["server_version"])'
}

instance_unit=openseat-i-$instance.service
network_unit=openseat-n-i-$instance.service
instance_before=$(unit_facts "$instance_unit")
network_before=$(unit_facts "$network_unit")
instance_pid=$(main_pid "$instance_unit")
hub_pid_before=$(main_pid openseat-hub.service)
helper_pid_before=$(main_pid openseat-helper.service)
[ "$helper_pid_before" != 0 ] || fail "the helper does not run before the upgrade"
migrations_before=$(migrations)
layout_before=$(sudo cat /var/lib/openseat/layout_version)
operator_files >"$work/operator-files.before"
say "instance $instance: $instance_before"
say "migrations applied: $migrations_before; layout_version $layout_before"
[ "$migrations_before" = "$old_migrations" ] ||
    fail "the old Hub applied the migrations \"$migrations_before\", not those of its source, \"$old_migrations\""

# ---------------------------------------------------------------------------
step "2. A client that keeps asking, and the backup the guide prescribes"

# One request every 200 ms through the whole upgrade, each on a new
# connection: the time, the status, and which instance answered.
(
    while :; do
        if body=$(curl --silent --fail --max-time 5 -H "Host: $space.$content_domain:$port" \
            -H "Authorization: Bearer $token" "http://127.0.0.1:$port/" 2>/dev/null); then
            echo "$(date +%s.%N) ok $(field "$body" instance)"
        else
            echo "$(date +%s.%N) failed -"
        fi
        sleep 0.2
    done
) >"$work/client.log" 2>/dev/null &
client=$!

# docs/upgrade.md, "Backup": the command, then the bundles and the
# spaces' data with ordinary file tools.
sudo install -d -o openseat -g openseat -m 0700 /var/backups/openseat
sudo -u openseat openseat-hub backup --config /etc/openseat/hub.toml "$backup"
sudo cp -a /var/lib/openseat/bundles /var/lib/openseat/spaces "$backup/"
for item in hub.db layout_version keys bundles spaces; do
    sudo test -e "$backup/$item" || fail "the backup has no $item"
done

# ---------------------------------------------------------------------------
step "3. Install $new_version over it"

upgrade_began=$(date +%s.%N)
(cd "$new_dist" && sudo apt-get install -y "./$(basename "$new_package")")
wait_for 60 "the Hub answers after the upgrade" hub_answers
wait_for 60 "the application answers after the upgrade" ask
upgrade_ended=$(date +%s.%N)

say "the new programs are installed and are the ones running"
[ "$(openseat-hub --version | awk '{print $NF}')" = "$new_version" ] || fail "openseat-hub --version is not $new_version"
[ "$(openseat --version | awk '{print $NF}')" = "$new_version" ] || fail "openseat --version is not $new_version"
[ "$(served_version)" = "$new_version" ] || fail "the running Hub reports version $(served_version), not $new_version"
for unit in "${units[@]}"; do
    systemctl is-active --quiet "$unit" || fail "$unit is not active after the upgrade"
done
[ "$(systemctl is-enabled openseat-hub.service)" = enabled ] || fail "openseat-hub.service is no longer enabled"
hub_pid=$(main_pid openseat-hub.service)
helper_pid=$(main_pid openseat-helper.service)
[ "$hub_pid" != "$hub_pid_before" ] || fail "the Hub was not restarted: it is still process $hub_pid"
# The helper is the first program of every unit; a helper process from
# before the upgrade would be the old program.
[ "$helper_pid" != "$helper_pid_before" ] || fail "the helper was not restarted: it is still process $helper_pid"
for pid in "$hub_pid" "$helper_pid"; do
    program=$(sudo readlink "/proc/$pid/exe")
    case "$program" in
    *"(deleted)") fail "process $pid still runs a replaced program: $program" ;;
    esac
done

# expect_path PATH OWNER:GROUP MODE, as in install.sh.
expect_path() {
    local found
    found=$(sudo stat -c '%U:%G %a' "$1") || fail "$1 does not exist"
    [ "$found" = "$2 $3" ] || fail "$1 is \"$found\"; it must be \"$2 $3\""
}
if [ "$old_has_pam" = 0 ]; then
    say "the upgrade brought openseat-pam, and neither enabled nor started its socket"
else
    say "openseat-pam is still installed, and its socket is neither enabled nor started"
fi
expect_path /usr/lib/openseat/openseat-pam root:root 755
expect_path /usr/lib/openseat/openseat-helper root:root 711
if [ "$old_has_shim" = 0 ]; then say "the upgrade brought the shim"; fi
expect_path /usr/lib/openseat/shim root:root 755
if [ "$old_has_mix" = 0 ]; then say "the upgrade brought openseat-mix"; fi
expect_path /usr/lib/openseat/openseat-mix root:root 755
expect_path /usr/lib/systemd/system/openseat-pam.socket root:root 644
expect_path /usr/lib/systemd/system/openseat-pam@.service root:root 644
expect_path /etc/pam.d/openseat root:root 644
expect_path /etc/openseat/pam.toml root:root 644
expect_path /run/openseat-pam root:openseat 750
expect_path /run/openseat-pam/u root:root 700
[ "$(systemctl is-enabled openseat-pam.socket)" = disabled ] || fail "the upgrade enabled openseat-pam.socket"
if systemctl is-active --quiet openseat-pam.socket; then fail "the upgrade started openseat-pam.socket"; fi

say "the instance kept running: the same unit, the same process, never restarted"
[ "$(unit_facts "$instance_unit")" = "$instance_before" ] ||
    fail "the instance's unit changed: before \"$instance_before\", after \"$(unit_facts "$instance_unit")\""
[ "$(unit_facts "$network_unit")" = "$network_before" ] ||
    fail "the instance's network unit changed: before \"$network_before\", after \"$(unit_facts "$network_unit")\""
sudo test -d "/proc/$instance_pid" || fail "the instance's process $instance_pid is gone"
[ "$(field "$answer" instance)" = "$instance" ] || fail "after the upgrade another instance answers: $answer"
[ "$(field "$answer" version)" = 1 ] || fail "after the upgrade another version answers: $answer"
sudo journalctl --no-pager --boot --unit=openseat-hub.service | grep "instances adopted" | tail -n 1

say "the database: the new Hub applied its migrations; the layout version is the same"
migrations_after=$(migrations)
[ "$migrations_after" = "$new_migrations" ] ||
    fail "the migrations applied after the upgrade are \"$migrations_after\", not those of the new source, \"$new_migrations\""
if [ "$migrations_after" = "$migrations_before" ]; then
    say "  no migration was applied: both sources have $migrations_after"
else
    say "  applied by the upgrade: $(comm -13 <(tr ' ' '\n' <<<"$migrations_before" | sort) \
        <(tr ' ' '\n' <<<"$migrations_after" | sort) | sort -n | paste -s -d ' ' -)"
    sudo journalctl --no-pager --boot --unit=openseat-hub.service | grep -i "migration" | tail -n 5 || true
fi
[ "$(sudo cat /var/lib/openseat/layout_version)" = "$layout_before" ] || fail "layout_version changed"
# Since migration 4 a space is served at the addresses of the table
# `addresses`: the space of before has its name there, as its primary,
# generated address, and was answered through it above.
addresses=$(query "SELECT a.kind, a.is_primary, a.value FROM addresses a JOIN spaces s ON s.id = a.space_id WHERE s.name = '$space'")
[ "$addresses" = "generated 1 $space" ] ||
    fail "the space's addresses after the upgrade are \"$addresses\", not its name as its one primary address"

say "the configuration and the keys are untouched"
operator_files >"$work/operator-files.after"
# What may be added: a directory that the new package's tmpfiles.d entry
# makes, with the owner and mode it names there, such as
# /etc/openseat/content-types for the operator's content types of stage 2a.
made_by_package=$(awk '$1 == "d" && $2 ~ "^/etc/openseat/" { print $2 " " $4 ":" $5 " " $3 }' \
    /usr/lib/tmpfiles.d/openseat.conf | sed 's/ 0\([0-7]\{3\}\)$/ \1/')
# And, on an upgrade from a release without openseat-pam, its
# configuration: the new package's postinst writes /etc/openseat/pam.toml
# from its example where there is none, root's, mode 0644. Its content
# and owner are checked; the time of change is the installation's.
pam_example_sum=$(sha256sum /usr/share/openseat/pam.toml.example | awk '{print $1}')
added_pam_config() { # added_pam_config LINE: whether the line is that file's
    [ "$old_has_pam" = 0 ] || return 1
    case "$1" in
    "$pam_example_sum  /etc/openseat/pam.toml") return 0 ;;
    "/etc/openseat/pam.toml root:root 644 "*) [[ "${1##* }" =~ ^[0-9]+$ ]] ;;
    *) return 1 ;;
    esac
}
changed=$(diff "$work/operator-files.before" "$work/operator-files.after" | grep '^[<>]' || true)
while IFS= read -r line; do
    [ -n "$line" ] || continue
    case "$line" in
    "> "*) if grep -qxF "${line#> }" <<<"$made_by_package"; then
        say "  added by the new package's tmpfiles.d entry: ${line#> }"
        continue
    fi
    if added_pam_config "${line#> }"; then
        say "  added by the new package's postinst, from its example: ${line#> }"
        continue
    fi ;;
    esac
    echo "$changed"
    fail "the upgrade changed the configuration or the keys: $line"
done <<<"$changed"

say "what the client saw"
# A request that began while the Hub restarted may still be open; the
# client must be seen to succeed again before it is stopped.
client_recovered() {
    [ "$(tail -n 1 "$work/client.log" | awk '{print $2}')" = ok ]
}
wait_for 30 "the client's requests succeed again" client_recovered
kill "$client"
wait "$client" 2>/dev/null || true
client=
"$python_path" - "$work/client.log" "$upgrade_began" "$upgrade_ended" "$instance" <<'PYTHON'
import sys
path, began, ended, instance = sys.argv[1], float(sys.argv[2]), float(sys.argv[3]), sys.argv[4]
rows = [line.split() for line in open(path) if len(line.split()) == 3]
rows = [(float(at), state, who) for at, state, who in rows]
during = [r for r in rows if began <= r[0] <= ended]
failed = [r for r in during if r[1] != "ok"]
others = sorted({r[2] for r in rows if r[1] == "ok" and r[2] != instance})
before_failed = [r for r in rows if r[0] < began and r[1] != "ok"]
gap = (max(r[0] for r in failed) - min(r[0] for r in failed)) if failed else 0.0
print(f"  {len(rows)} requests in all; {len(during)} while the package was installed "
      f"({ended - began:.1f} s), of which {len(failed)} failed, within {gap:.1f} s")
problems = []
if others:
    problems.append(f"another instance answered: {others}")
if before_failed:
    problems.append(f"{len(before_failed)} requests failed before the upgrade began")
if not [r for r in during if r[1] == "ok"]:
    problems.append("no request succeeded while the package was installed")
# Open connections drop and the listener is away while the Hub restarts
# (core, CUJ 5). That is seconds, not the length of the installation.
if gap > 30:
    problems.append(f"the space did not answer for {gap:.1f} s")
if rows and rows[-1][1] != "ok":
    problems.append("the last request failed")
if problems:
    sys.exit("  " + "; ".join(problems))
PYTHON

say "the new Hub and the new helper start a new instance: a second version is deployed"
echo "# changed after the upgrade" >>"$project/main.py"
(cd "$project" && timeout 900 openseat deploy) || fail "the deployment after the upgrade failed"
version_is() {
    ask && [ "$(field "$answer" version)" = "$1" ]
}
wait_for 60 "version 2 answers" version_is 2
new_instance=$(field "$answer" instance)
[ "$new_instance" != "$instance" ] || fail "version 2 is served by the old instance"
systemctl is-active --quiet "openseat-i-$new_instance.service" || fail "the new instance is not a running unit"

if [ -e "$repo/crates/openseat-store/migrations/sqlite/0003_jobs.sql" ]; then
    say "a job is deployed and run on the upgraded Hub"
    # A script of a space that did not exist before. The publisher's token
    # was made before the upgrade, by the old Hub: it deploys, and a
    # token from a release without jobs has no \`run\` scope.
    job=upgrade-e2e-job
    mkdir "$work/$job"
    # shellcheck disable=SC2016 # expanded by the run, not here
    printf 'echo "upgrade-e2e: the job ran as user $(id -u)"\n' >"$work/$job/main.sh"
    (cd "$work/$job" && openseat init --name "$job" && timeout 300 openseat deploy) ||
        fail "the deployment of a job after the upgrade failed"
    if [ ! -e "$old_source/crates/openseat-store/migrations/sqlite/0003_jobs.sql" ]; then
        if refused=$(cd "$work/$job" && openseat run --follow 2>&1); then
            fail "a token made before the upgrade, by a Hub without jobs, started a run: $refused"
        fi
        grep -q 'auth.forbidden' <<<"$refused" || fail "the run was refused for another reason: $refused"
        say "  as docs/upgrade.md says, a token from before jobs cannot start runs: $refused"
    fi
    # The local administrator signs in again with the password of before,
    # into a client directory of its own: the token of before stays for
    # the way back below.
    export OPENSEAT_CONFIG_DIR=$work/client-after-upgrade
    printf '%s\n' "$admin_password" |
        openseat login --server "$hub_url" --username admin --password-stdin ||
        fail "the local administrator cannot sign in after the upgrade"
    ran=$(cd "$work/$job" && timeout 300 openseat run --follow) || fail "the run failed: $ran"
    echo "$ran"
    grep -q '^upgrade-e2e: the job ran as user [0-9]' <<<"$ran" || fail "the run did not print what its script prints"
    runs=$(cd "$work/$job" && openseat runs)
    echo "$runs"
    grep -q succeeded <<<"$runs" || fail "\`openseat runs\` lists no succeeded run"
    (cd "$work/$job" && openseat delete --yes) || fail "the job's space cannot be deleted"
    export OPENSEAT_CONFIG_DIR=$client_dir
    left=$(systemctl list-units --all --plain --no-legend 'openseat-r-*' | awk '$3 != "inactive"')
    [ -z "$left" ] || fail "units of runs are left: $left"
fi

# ---------------------------------------------------------------------------
# docs/upgrade.md, "Moving to PostgreSQL" (stage 5, piece 5.1-D1): the
# upgraded installation is copied into a PostgreSQL server on this machine
# with `openseat-hub db copy`, and the Hub on PostgreSQL serves every
# space. OPENSEAT_E2E_POSTGRES=0 leaves the step out; so does a new package
# without `db copy`.
moved=0
if [ "${OPENSEAT_E2E_POSTGRES:-1}" != 0 ] && openseat-hub db copy --help >/dev/null 2>&1; then
    step "3b. Move to PostgreSQL with db copy, and a Hub on PostgreSQL"
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y postgresql
    # The package does not promise a running server: on a runner image the
    # server is installed with its service stopped, and installing the
    # package again starts nothing. The newest server version, its cluster
    # `main` (made when there is none), started and waited for by state.
    pg_version=$(find /usr/lib/postgresql -mindepth 1 -maxdepth 1 -printf '%f\n' | sort -n | tail -n 1)
    [ -n "$pg_version" ] || fail "no PostgreSQL server was installed"
    pg_cluster="$pg_version main"
    if ! sudo pg_lsclusters --no-header "$pg_version" main >/dev/null 2>&1; then
        sudo pg_createcluster "$pg_version" main || fail "the cluster $pg_cluster could not be made"
    fi
    sudo systemctl start "postgresql@$pg_version-main.service" ||
        fail "the cluster $pg_cluster did not start"
    pg_port=$(sudo pg_lsclusters --no-header "$pg_version" main | awk '{print $3}')
    [ -n "$pg_port" ] || fail "the cluster $pg_cluster has no port"
    pg_ready() { pg_isready --quiet --host=/var/run/postgresql --port="$pg_port"; }
    wait_for 60 "the cluster $pg_cluster accepts connections" pg_ready
    say "PostgreSQL $pg_version, cluster main on port $pg_port"
    # The Hub signs in over the server's socket with a password: a line
    # before the package's own `peer` lines, once.
    hba="/etc/postgresql/$pg_version/main/pg_hba.conf"
    hba_line='local openseat openseat_hub scram-sha-256'
    if ! sudo grep -qxF "$hba_line" "$hba"; then
        sudo sed -i "1i $hba_line" "$hba"
    fi
    sudo pg_ctlcluster "$pg_version" main reload || fail "the cluster $pg_cluster did not reload"
    wait_for 60 "the cluster $pg_cluster accepts connections after the reload" pg_ready
    # A throwaway password, made here and never printed.
    db_password=$(openssl rand -hex 24)
    # docs/postgres.md, "Preparing the server", made so that the step can
    # run again on the same host: the role is made once and gets the new
    # password; the database is made anew, because `db copy` copies only
    # into an empty schema.
    sudo -u postgres psql --quiet --port="$pg_port" -v ON_ERROR_STOP=1 -v password="$db_password" <<'SQL' ||
SELECT 'CREATE ROLE openseat_hub' WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'openseat_hub')\gexec
ALTER ROLE openseat_hub LOGIN PASSWORD :'password';
DROP DATABASE IF EXISTS openseat WITH (FORCE);
CREATE DATABASE openseat ENCODING 'UTF8' TEMPLATE template0;
\c openseat
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
CREATE SCHEMA openseat AUTHORIZATION openseat_hub;
ALTER ROLE openseat_hub IN DATABASE openseat SET search_path = openseat;
GRANT CONNECT ON DATABASE openseat TO openseat_hub;
SQL
        fail "the role, the database and the schema could not be made"
    sudo install -m 600 -o openseat -g openseat /dev/null /etc/openseat/database.password
    printf '%s\n' "$db_password" | sudo tee /etc/openseat/database.password >/dev/null
    sudo cp -a /etc/openseat/hub.toml /etc/openseat/hub-postgres.toml
    printf '%s\n' '' '[database]' 'kind = "postgres"' 'host = "/var/run/postgresql"' "port = $pg_port" \
        'name = "openseat"' 'user = "openseat_hub"' 'schema = "openseat"' \
        'password_file = "/etc/openseat/database.password"' 'tls = "disable"' |
        sudo tee -a /etc/openseat/hub-postgres.toml >/dev/null

    # The copy, with the Hub stopped.
    sudo systemctl stop openseat-hub.service
    copied=$(sudo -u openseat openseat-hub db copy --config /etc/openseat/hub.toml \
        --to /etc/openseat/hub-postgres.toml) || fail "db copy failed"
    echo "$copied"
    grep -q '^Copied ' <<<"$copied" || fail "db copy did not say what it copied"
    if grep -qF "$db_password" <<<"$copied"; then fail "db copy printed the password"; fi
    sudo test -e /var/lib/openseat/database_moved || fail "db copy wrote no database_moved"
    sudo mv /etc/openseat/hub.toml /etc/openseat/hub-sqlite.toml
    sudo mv /etc/openseat/hub-postgres.toml /etc/openseat/hub.toml
    moved=1

    say "the old configuration is refused, and check reports it"
    if sudo -u openseat openseat-hub backup --config /etc/openseat/hub-sqlite.toml "$work/refused-backup" 2>"$work/refused.txt"; then
        fail "backup with the old configuration was not refused"
    fi
    grep -q 'storage.database_moved' "$work/refused.txt" || fail "backup was refused for another reason: $(cat "$work/refused.txt")"
    # `check` exits 1 on a problem, which the move is for the old one.
    checked=$(sudo -u openseat openseat-hub check --config /etc/openseat/hub-sqlite.toml || true)
    grep -q 'MOVED' <<<"$checked" || fail "check with the old configuration does not report the move: $checked"
    checked=$(sudo -u openseat openseat-hub check --config /etc/openseat/hub.toml || true)
    grep '^database: postgres' <<<"$checked" ||
        fail "check with the configuration on PostgreSQL does not name the database: $checked"

    say "the Hub on PostgreSQL serves every space without a deployment"
    sudo systemctl start openseat-hub.service
    wait_for 60 "the Hub on PostgreSQL answers" hub_answers
    wait_for 120 "the space answers through the Hub on PostgreSQL" version_is 2
    spaces=$(curl --silent --fail --max-time 10 -H "Authorization: Bearer $token" "$hub_url/api/v1/spaces" |
        "$python_path" -c 'import json, sys; print(" ".join(s["name"] for s in json.load(sys.stdin)["items"]))')
    for name in $spaces; do
        served=$(curl --silent --max-time 10 --output /dev/null --write-out '%{http_code}' \
            -H "Host: $name.$content_domain:$port" -H "Authorization: Bearer $token" "http://127.0.0.1:$port/")
        case "$served" in
        2??) say "  $name: $served" ;;
        *) fail "the space $name answers $served on PostgreSQL" ;;
        esac
    done

    # docs/upgrade.md, the twenty-first migration (stage 5, C120(1)): a
    # Hub that finds the schema of the release before on PostgreSQL
    # serves at its first start. The schema is put back to migration 20
    # by removing what the migrations after it added, and the service is
    # started once.
    # The service manager starts a Hub that ended again after 2 seconds,
    # so an answer alone proves nothing: the journal must not show that
    # the Hub's process ended since the start.
    pg_sql() {
        sudo -u postgres psql --quiet --tuples-only --no-align --port="$pg_port" \
            --dbname=openseat -v ON_ERROR_STOP=1 "$@"
    }
    if [ "$(pg_sql -c 'SELECT count(*) FROM openseat.schema_migrations WHERE number = 21')" = 1 ]; then
        say "a Hub on the PostgreSQL schema of the release before serves at its first start"
        sudo systemctl stop openseat-hub.service
        # The release's own schema version, to be seen again below.
        schema_before=$(pg_sql -c 'SELECT max(number) FROM openseat.schema_migrations')
        # Undoing migration 24 forgets the names `<key>.<claim>` of the
        # environments' trees, and a release from before it names a tree by
        # the bare key and has no other name in its data directory. So each
        # tree the spaces run from is put there under that name too, and
        # its programs, whose first line is the interpreter's whole path,
        # name that tree: an instance sees no other. A copy,
        # not a move: the instances that still run and the backup restored
        # in step 4 use the name with the claim.
        trees=$(pg_sql --field-separator=' ' -c "SELECT e.key, COALESCE(c.proved_tree, c.tree)
            FROM openseat.environments e JOIN openseat.environment_claims c ON c.environment_id = e.id
            WHERE COALESCE(c.proved_tree, c.tree) IS NOT NULL") || fail "the environments' trees could not be read"
        while read -r key tree; do
            [ -n "$key" ] || continue
            # sudo must not read the list the loop reads.
            if sudo test -e "/var/lib/openseat/envs/$key" </dev/null; then continue; fi
            {
                sudo cp -a "/var/lib/openseat/envs/$tree" "/var/lib/openseat/envs/$key" &&
                    sudo grep -rlIZF "/envs/$tree/" "/var/lib/openseat/envs/$key/bin" |
                    sudo xargs -0 -r sed -i "s|/envs/$tree/|/envs/$key/|g"
            } </dev/null ||
                fail "the environment $tree could not be put back to its name of before migration 24"
        done <<<"$trees"
        # The statements are in two files that the Hub's own test runs too
        # (crates/openseat-hub/tests/e2e_postgres.rs), so that a new
        # migration nobody took out here fails that test first. In one
        # transaction: all of it or nothing.
        {
            echo 'SET search_path TO openseat;'
            cat "$repo/crates/openseat-store/src/undo_galaxies_postgres.sql" "$repo/tests/e2e/undo-to-20.sql"
        } | pg_sql --single-transaction >/dev/null || fail "the schema could not be put back to migration 20"
        [ "$(pg_sql -c 'SELECT max(number) FROM openseat.schema_migrations')" = 20 ] ||
            fail "the schema was not put back to migration 20: migrations after it are still recorded"
        # The lines of the stop above are a second older than `since`.
        sleep 1
        since=$(date '+%Y-%m-%d %H:%M:%S')
        sudo systemctl start openseat-hub.service
        wait_for 60 "the Hub answers on the schema it migrated" hub_answers
        [ "$(pg_sql -c 'SELECT count(*) FROM openseat.schema_migrations WHERE number IN (21, 22, 23, 25, 26)')" = 5 ] ||
            fail "the Hub did not migrate the schema of the release before as far as 23, 25 and 26"
        [ "$(pg_sql -c 'SELECT max(number) FROM openseat.schema_migrations')" = "$schema_before" ] ||
            fail "the schema the Hub migrated to is not the release's own version"
        first_start=$(sudo journalctl --no-pager --unit=openseat-hub.service --since="$since")
        if grep -qE 'could not join|Main process exited|Scheduled restart job' <<<"$first_start"; then
            fail "the Hub did not serve at its first start on the schema of the release before: $first_start"
        fi
        wait_for 120 "the space answers after that start" version_is 2
    fi
fi

# ---------------------------------------------------------------------------
step "4. The way back: $old_version again, and the backup restored"

# docs/upgrade.md, "If the upgrade fails".
sudo systemctl stop openseat-hub.service
(cd "$old_dist" && sudo apt-get install -y --allow-downgrades "./$(basename "$old_package")")
if systemctl is-active --quiet openseat-hub.service; then
    fail "installing the old package started the Hub, which the operator had stopped"
fi
[ "$(openseat-hub --version | awk '{print $NF}')" = "$old_version" ] || fail "openseat-hub --version is not $old_version"

# Back from PostgreSQL first (docs/upgrade.md, "Moving to PostgreSQL"):
# the configuration on SQLite again, without the marker. What the Hub
# wrote on PostgreSQL is lost, as the guide says.
if [ "$moved" = 1 ]; then
    sudo mv /etc/openseat/hub-sqlite.toml /etc/openseat/hub.toml
    sudo rm -f /etc/openseat/database.password /var/lib/openseat/database_moved
fi

# docs/upgrade.md, "Restore".
sudo rm -f /var/lib/openseat/hub.db-wal /var/lib/openseat/hub.db-shm
sudo cp -a "$backup/hub.db" /var/lib/openseat/hub.db
sudo cp -a "$backup/keys/." /etc/openseat/keys/
sudo cp -a "$backup/layout_version" /var/lib/openseat/layout_version
sudo rm -rf /var/lib/openseat/bundles /var/lib/openseat/spaces
sudo cp -a "$backup/bundles" "$backup/spaces" /var/lib/openseat/
sudo systemctl start openseat-hub.service

wait_for 60 "the old Hub answers on the restored data" hub_answers
[ "$(served_version)" = "$old_version" ] || fail "the running Hub reports version $(served_version), not $old_version"
wait_for 120 "the space serves again" version_is 1
say "after the way back the application answers: $answer"
# The token is from before the backup, so the client is still signed in.
status=$(openseat status --space "$space")
echo "$status"
restored_instance=$(field "$answer" instance)
grep -q "$restored_instance" <<<"$status" || fail "\`openseat status\` does not list the instance that answers"
operator_files | file_contents >"$work/operator-files.restored"
if [ "$old_has_pam" = 0 ]; then
    # /etc/openseat/pam.toml, which the new package's postinst wrote, is
    # the operator's file now: no package removes it. It stays, unchanged.
    grep -qxF "$pam_example_sum  /etc/openseat/pam.toml" "$work/operator-files.restored" ||
        fail "/etc/openseat/pam.toml is not what the new package wrote"
    say "  /etc/openseat/pam.toml, written by the new package, stays after the way back"
    grep -vxF "$pam_example_sum  /etc/openseat/pam.toml" "$work/operator-files.restored" \
        >"$work/operator-files.restored-without-pam" || true
    mv "$work/operator-files.restored-without-pam" "$work/operator-files.restored"
fi
file_contents "$work/operator-files.before" | diff - "$work/operator-files.restored" ||
    fail "the restored configuration or keys differ from those before the upgrade"

say "what was started after the backup is known to the old Hub and is not served from"
# The instance of version 2 was started after the backup was taken: the
# restored database has no record of it. The Hub finds its unit, lists
# it, sends it no request (version 1 answered above), and drains it.
instances() { # instances FILTER: ids of the listed instances whose state passes the filter
    curl --silent --fail --max-time 10 -H "Authorization: Bearer $token" \
        "$hub_url/api/v1/spaces/$space/instances" |
        "$python_path" -c '
import json, sys
print(" ".join(i["id"] for i in json.load(sys.stdin)["items"] if eval(sys.argv[1], {"state": i["state"]})))' "$1"
}
unlisted_units() {
    local unit id listed
    listed=$(instances True)
    for unit in $(systemctl list-units --plain --no-legend --state=active 'openseat-i-*.service' | awk '{print $1}'); do
        id=${unit#openseat-i-}
        id=${id%.service}
        case " $listed " in *" $id "*) ;; *) echo "$unit" ;; esac
    done
}
left=$(unlisted_units)
[ -z "$left" ] || fail "units of instances run that the Hub does not list: $left"
case " $(instances 'state == "ready"') " in
*" $new_instance "*) fail "the instance of version 2, which the restored database does not know, is served from" ;;
esac
[ "$(instances 'state == "ready"')" = "$restored_instance" ] || fail "the ready instances are \"$(instances 'state == "ready"')\", not the one that answers"

# ---------------------------------------------------------------------------
step "5. Remove the package"

sudo apt-get remove -y openseat-hub
left=$(systemctl list-units --all --plain --no-legend 'openseat-*' | awk '$3 != "inactive" && $3 != "failed"')
[ -z "$left" ] || fail "units of the Hub are left running: $left"
[ ! -e /usr/bin/openseat-hub ] || fail "/usr/bin/openseat-hub is still there"
