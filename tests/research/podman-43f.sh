#!/usr/bin/env bash
# The checks of piece 4.3-F that need a real Podman: the `podman` kind
# itself, on a host with the set-up. Each check prints one line
#
#   F43|<arch>|<check>|<verdict>|<what was observed>
#
# with verdict PASS or FAIL, or INFO for a measurement, or LEFT-OUT for
# a test of the neutral suite that the fixed list leaves out whole on
# this kind (never counted as passed). A failed check
# never stops the others; the script's status is 1 when one failed. A
# check passes only on what it observed: a command that failed for
# another reason (it did not run, the configuration was refused, a file
# it needs is not there) is a FAIL that says so.
#
# Run as root on a disposable, normally booted host (a CI runner):
#
#   sudo tests/research/podman-43f.sh [SECTION...]
#
# Sections (default: all, in order; BUILD and SETUP are needed by the
# others and run first whatever is asked):
#   BUILD    the Hub, the conformance test and the static shim, built from
#            this checkout with the cargo of the user that ran sudo
#            (OPENSEAT_HUB and OPENSEAT_SHIM name prebuilt ones); what the
#            package installs under /usr/lib/openseat for the kind, put
#            there as scripts/build-release.sh puts it: the shim and the
#            system-call filter (packaging/seccomp.json, checked against
#            the pin of scripts/verify-release.sh)
#   SETUP    the host set-up as the Hub prints it (podman-step0b.sh V U Z,
#            kept in place), then the runtime user's manager and socket
#   IMAGE    the test image (tests/images/podman-test.Containerfile), as the
#            runtime user
#   SUITE    the exec crate's `podman_conformance` test as the Hub's user:
#            the lifecycle, adoption, every protection Tested
#
# Every check that runs `check` first requires that the backend was
# established (`check` printed no "NOT PROBED"): a backend left PENDING
# because it refused its runtime proves nothing about the protection a
# check looks at. The output of a failed check is printed, prefixed
# with "  | ".
#   RECORD   a start with nothing changed takes the record and starts no
#            probe container (the suite's own test of it, which takes the
#            record in one process as a serving Hub does); `check --again`
#            says that it stores nothing
#   RESTART  `systemctl restart user@<uid>.service`: `check --again` passes
#            or names `containers recover --print`
#   NET      the suite's test of the allowed network, both halves of C135:
#            with the rules nothing is reached and `network_policy` is
#            Tested (NET-BASE); with both drop-ins of the rules removed
#            (the manager's and the slice's) and the slice made anew, a
#            listener the Hub opened on an address of the host is reached
#            and `allow` is refused (NET). The rules in force on each unit
#            above the containers, and each target with what the probe got,
#            are printed for both
#   DELEGATE the `Delegate=` drop-in removed (shown: systemd 252 and later
#            delegate the three controllers by default) and the delegation
#            narrowed to `pids` by a test drop-in, the manager restarted:
#            the runtime is refused for a controller that is not delegated,
#            by name (C116), or established without `resource_limits`
#            Tested; a refusal for any other reason fails
#   READ     as the runtime user, outside a container: the Hub's data
#            directory and configuration cannot be read (each first shown
#            readable to the Hub's user)
#   ENV      piece 4.3-G: the image is present (IMG-PRESENT) and passes its
#            self-test (IMG-SELFTEST); a small Python environment is built
#            in it through the relay and the proxy (ENV-BUILD), finished
#            read-only, recorded and reused (ENV-RECORD) and removed
#            (ENV-REMOVE); an image the runtime does not hold has no id
#            and a build naming it fails with `backend.image_missing`
#            (IMG-MISSING), and no pull happened (IMG-NOPULL: the runtime
#            user's image store lists the same ids and references before and
#            after the test and the absent reference resolves to nothing,
#            after a control that loading a second tag changes the listing;
#            Podman's events only as an INFO line); the builds have probes of their own
#            (BUILD-PROBES). The suite's
#            test `images_and_a_python_build_on_the_real_podman` prints
#            one `F43-CHECK|<check>|<detail>` line per check that passed;
#            a check it did not reach is a FAIL with its panic
#   RUNS     piece 4.3-H: runs (jobs) in containers. A run that ends by
#            itself with its output handed over (RUN-SUCCESS), one that
#            fails (RUN-FAIL), one cut by its time limit (RUN-LIMIT), one
#            ended at its moving deadline (RUN-DEADLINE), one
#            stopped (RUN-CANCEL), one taken up by a new backend object as
#            after a restart of the Hub (RUN-RESTART), outputs that hold
#            what an output may not (RUN-OUTPUT-REFUSED), an output past
#            its limit ended by the shim's watch (RUN-TREE-WATCH), a log
#            bounded by the Hub (RUN-LOG-BOUND), a published output removed by
#            retention (RUN-RETENTION), nothing left after removal
#            (RUN-REMOVED). The test `runs_on_the_real_podman` prints an
#            `F43-RUN-CASE` line before each check, then its `F43-CHECK`
#            line or its `F43-FAILED|<check>|<detail>` line, and goes on
#            to the next; it fails at the end. A check it did not reach
#            is a FAIL with its panic
#   VOLUMES  the volumes of galaxies (GX4). First a host of before volumes:
#            the record says version 1 and the backend's directory of
#            volumes is not there. The test
#            `a_set_up_of_before_volumes_is_raised_with_an_app_running`
#            starts an app and is refused a volume, with the command that
#            helps (VOL-UPGRADE-BEFORE); the set-up is printed and run
#            again, and the app's container is the same process as before
#            (VOL-UPGRADE-SETUP); the app still answers and a volume works
#            (VOL-UPGRADE-AFTER). VOL-GROUPADD: `inspect` gives a
#            container's groups as the numbers it was made with, which the
#            Hub compares before each start. Then
#            `volumes_on_the_real_podman`, with three images made from the
#            test image: the cases every kind passes (VOL-CASES), ids,
#            groups and mask in the container (VOL-IDS), read-only enforced
#            (VOL-READ-ONLY), a socket and a pipe in a volume (VOL-SOCKET),
#            an image with files in /mnt (VOL-MNT-HIDDEN) or a link in its
#            place (VOL-MNT-LINK), an image with groups named by numbers
#            (VOL-GROUP-NAME) and a run ended at its deadline
#            (VOL-DEADLINE). It prints as the test of RUNS does. The
#            directory of volumes is $VOLUMES, made here and removed at the
#            end. Hard quotas are in the helper's own tests
#            (scripts/host-tests.sh). A test that says `skipped` is a FAIL
#   LIVE     piece 4.3-I, CUJ-C3: living with an image whose reference
#            moves. Two images are built in the job, both FROM the test
#            image: the first under $CUJ_IMAGE, the second under its tag
#            `next`. The test `living_with_images_on_the_real_podman` and
#            this section take turns through gate files: the test finds
#            the first id (CUJ-OLD-ID), starts an instance on it, which
#            alone keeps the id with a keep tag, and stops it
#            (CUJ-STARTED); here the keep tag is seen on that id
#            (CUJ-KEEP), the reference moves to the second id, no
#            container holds the old id, and `podman image prune` removes
#            a dangling control image but nothing a version needs
#            (CUJ-PRUNE: without the keep tag the old id is dangling and
#            the check fails); the image's
#            id is the second (CUJ-NEWID), a new instance of the old
#            version starts on the old id (CUJ-OLD-START), and once only
#            the new id is needed, as after `rebuild --image`, the keep tag
#            moves (CUJ-REBUILD); here the old id's keep tag is seen gone
#            and the new id's present (CUJ-UNKEPT), and the old id is
#            removed; the test then finds it absent and a start on it is
#            `backend.image_missing` (CUJ-GONE). The test prints one
#            `F43-CHECK` or `F43-FAILED|<check>|<detail>` line per check;
#            each check of this section prints what it saw. A gate not
#            opened in time is a FAIL that says which
#   MOVE     piece 4.3-K, C78, C142: real moves between the two kinds.
#            The helper (built here) runs as a transient unit named for
#            this run, on a configuration with a `systemd` backend `sys`
#            (the default) and the `podman` backend `pod`, in a data
#            directory of its own and the namespace `podtest`
#            (`isolation.namespace`, C156): its units are
#            `openseat-ns-podtest-*`, its runtime directory
#            /run/openseat-ns-podtest and the helper's socket
#            /run/openseat-ns-podtest-helper/helper.sock, so an
#            installation's helper and units are neither used nor
#            stopped; another process listening on that socket is a
#            FAIL, never used. The Hub's test
#            `e2e_move` runs as the Hub's user in a scope named for this
#            run, stopped at a bound of $OPENSEAT_MOVE_BOUND seconds (5400
#            by default); each move in it has a bound of twenty minutes. A
#            FastAPI space writes a tree under its data directory on `sys`
#            (MOVE-SETUP); a pipe makes the helper refuse the hand-over
#            (MOVE-FAIL-HANDOVER); a second hard link is handed over and
#            refused by name by the take on `pod` (MOVE-FAIL-TAKE); the
#            space moves to `pod` with its files, modes, times and links
#            unchanged (MOVE-TO-PODMAN) and its instance writes there
#            (MOVE-PODMAN-WRITES); a pipe on `pod` is refused by the count
#            before anything stops (MOVE-FAIL-COUNT); a pipe the instance
#            makes as it stops is refused by the hand-over on `pod`, past
#            the count (MOVE-FAIL-HANDOVER-PODMAN); a directory under
#            `spaces/` the helper did not make makes it refuse its take,
#            and the undo gives the data back to `pod` once the test
#            removes it (MOVE-FAIL-TAKE-SYSTEMD); the deployment on
#            `sys` fails after the helper took the data, and the undo
#            gives it back to `pod` (MOVE-FAIL-DEPLOY-SYSTEMD); it moves
#            back (MOVE-TO-SYSTEMD) and its instance reads and writes
#            (MOVE-SYSTEMD-WRITES); the deployment on `pod` fails after
#            the take, and the `podman` kind's hand-over gives it back
#            (MOVE-FAIL-DEPLOY-PODMAN); the Hub is killed while the take
#            on `pod` of a file of 300 MiB is under way (its note says
#            `take`, the neutral form is there) and started again; it
#            says it repeated that take, undoes the move, and the space
#            serves on `sys` with the whole tree (MOVE-RESTART); nothing of the
#            moves is left in the Hub's data directory (MOVE-NOTHING-LEFT).
#            After each move the test asks what is left on the `podman`
#            side through files in a directory of gates, and this section
#            answers as root (data directory, new operation directories,
#            maintenance containers of this Hub). Each failed check prints
#            what it saw and the test's, the helper's and the Hub's logs.
#            At the end only this run's units are stopped, and the
#            containers of this run's Hub and the data of its spaces are
#            removed from the `podman` side (MOVE-CLEAN: a FAIL when the
#            test passed and something was left). Needs uv on the PATH, a
#            Python 3 under /usr or /opt, `pasta` (package passt) and `ss`
#            (iproute2), as scripts/host-tests.sh does. The test prints one
#            `F43-CHECK` or `F43-FAILED|<check>|<detail>` line per check
#   NEUTRAL  piece 4.3-L, C86: the neutral suite (C46) with
#            OPENSEAT_TEST_BACKEND=podman, as the Hub's user, on a
#            configuration of its own (the `podman` backend `pod` and the
#            neutral image, tests/images/podman-neutral.Containerfile:
#            Python 3.13 on glibc, so the fixtures' packages come as
#            wheels) in a data directory of its own. Each test of each
#            file of piece 4.0-A runs alone, under a time limit, and prints
#            one line NEUTRAL-<file>::<test>; one that fails does not stop
#            the others. What a test leaves out is printed as an INFO line
#            NEUTRAL-LEFT with the decision that excludes it: `LEFT OUT on
#            podman (<row>)` from the test, or `SKIPPED (names a
#            mechanism)` (C46). These lines are compared with the fixed
#            list `neutral_left_out` (C145(3)), which also says which tests
#            are left out whole: a difference either way is a FAIL
#            (NEUTRAL-LIST), a test left out whole is LEFT-OUT and not PASS,
#            and NEUTRAL counts tests run and tests left out apart. A
#            failed test prints its panics, the end of
#            its output (with the end of its Hub's log), and the runtime's
#            containers and events of its time; the containers of the
#            suite's installation are then removed
#   CUJ      piece 4.3-L, C141(5): CUJ-C3 through a running Hub. Two images
#            are built here FROM the test image; the Hub's test
#            `e2e_images` deploys two spaces on the first, and this section
#            does the operator's part through gate files: it sees the keep
#            tag on the first id as soon as the image was chosen
#            (CUJ-HUB-KEEP), moves the reference to the second id
#            (CUJ-HUB-MOVE), prunes with no container on the first id and
#            finds it kept (CUJ-HUB-PRUNE), sees a new instance of the old
#            version on the first id with its keep tag
#            (CUJ-HUB-OLD-CONTAINER), and after the rebuild and the end of
#            the versions on the first id sees its keep tag gone
#            (CUJ-HUB-UNKEPT) and prunes it away (CUJ-HUB-GONE). The test
#            prints one `F43-CHECK` or `F43-FAILED|<check>|<detail>` line
#            per check of the Hub's side (CUJ-HUB-START to CUJ-HUB-AFTER)
#
# NEUTRAL and CUJ each print the runtime's containers before they begin,
# bound every step with `timeout`, start no unit, and remove the
# containers of their own installations when they end; they need no
# section but BUILD, SETUP and IMAGE, and run before MOVE.

# The sections are called by name ("s_$s").
# shellcheck disable=SC2317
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
SOCKDIR=/run/openseat-podman
SHIM_PATH=/usr/lib/openseat/shim
SECCOMP_PATH=/usr/lib/openseat/seccomp.json
CLEAN_PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
WORK=$(mktemp -d /tmp/os-43f.XXXXXX)
chmod 755 "$WORK"
DATA=$WORK/hub-data
KEYS=$WORK/hub-keys
CONFIG=$WORK/hub.toml
IMAGE=localhost/openseat-test:1
VOLUME_IMAGE=localhost/openseat-test-volumes
# What BUILD leaves, where the Hub's user can run it.
HUBBIN=$WORK/openseat-hub
# The namespace of every configuration the Hub's tests read here
# (`isolation.namespace`, C156): those tests refuse a configuration
# without one (`host_prefix`, tests/common/mod.rs), so that nothing they
# list, wait for or stop bears a name of the default prefix, which an
# installation on this host may hold. Not `t` or `hostile`, which are
# those of scripts/host-tests.sh. With it the units, the runtime
# directory and the helper's socket of MOVE are this prefix's.
TEST_NS=podtest
TEST_PREFIX=openseat-ns-$TEST_NS
SUITEBIN=$WORK/podman_conformance
# The volumes of every configuration written here (`storage.volumes_dir`):
# outside each data directory, on a way that others may pass.
VOLUMES=/var/lib/openseat-$TEST_NS-volumes
FAILED=0
# A Podman outside the tested line (4.9.x) on a test host: the exact
# version, which every configuration this script writes then names as
# `accept_version` of its `podman` entry, and which the tests it runs
# pass on to the configurations they write. Unset, nothing changes.
ACCEPT_VERSION=${OPENSEAT_TEST_PODMAN_ACCEPT_VERSION:-}
if [ -n "$ACCEPT_VERSION" ] && ! [[ $ACCEPT_VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "OPENSEAT_TEST_PODMAN_ACCEPT_VERSION=$ACCEPT_VERSION is not a version as Podman writes it, such as 5.4.2" >&2
  exit 2
fi
export OPENSEAT_TEST_PODMAN_ACCEPT_VERSION=$ACCEPT_VERSION
# The `[backends.podman]` table of a `podman` entry under the switch,
# written right after the entry; nothing without it.
podman_table() {
  [ -n "$ACCEPT_VERSION" ] && printf '\n[backends.podman]\naccept_version = "%s"\n' "$ACCEPT_VERSION"
  return 0
}

# Where the volumes are, for every configuration.
storage_table() {
  printf '[storage]\nvolumes_dir = "%s"\nmeasured_quotas = true\n' "$VOLUMES"
}

res() {
  echo "F43|$ARCH|$1|$2|$3"
  if [ "$2" = FAIL ]; then FAILED=1; fi
}
# The last lines of a log of the work directory, for a failed check (the
# directory is removed at the end).
show() { tail -n "${2:-40}" "$WORK/$1.log" 2>/dev/null | sed 's/^/  | /'; }
sec() { echo; echo "================ $* ================"; }
ruid() { id -u "$RT"; }
# asrt, pm and ashub are functions, which `timeout` cannot run: a call
# is bounded by CALL_LIMIT=<seconds> before it (none when unset).
asrt() {
  local u
  u=$(ruid)
  (cd / && sudo -u "$RT" env -i PATH="$CLEAN_PATH" HOME="/var/lib/$RT" USER="$RT" LOGNAME="$RT" \
    XDG_RUNTIME_DIR="/run/user/$u" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$u/bus" \
    timeout -k 10 "${CALL_LIMIT:-0}" "$@")
}
pm() { asrt podman "$@"; }
ashub() {
  (cd / && sudo -u "$HUB" env -i PATH="$CLEAN_PATH" HOME=/ \
    ${ACCEPT_VERSION:+OPENSEAT_TEST_PODMAN_ACCEPT_VERSION="$ACCEPT_VERSION"} \
    timeout -k 10 "${CALL_LIMIT:-0}" "$@")
}

# The cargo of the user that ran sudo, run as that user with its own
# directory first in PATH: sudo's secure_path does not hold it.
CARGO_USER=${SUDO_USER:-root}
cargo_bin() {
  local home cargo
  home=$(getent passwd "$CARGO_USER" | cut -d: -f6)
  cargo=$home/.cargo/bin/cargo
  [ -x "$cargo" ] || cargo=$(command -v cargo || true)
  echo "$cargo"
}
as_builder() {
  local cargo
  cargo=$(cargo_bin)
  if [ -z "$cargo" ] || [ ! -x "$cargo" ]; then
    echo "no cargo for $CARGO_USER" >&2
    return 1
  fi
  sudo -u "$CARGO_USER" -H env PATH="$(dirname "$cargo"):/usr/bin:/bin" CARGO_INCREMENTAL=0 \
    CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 "$@"
}

# The runtime user's manager, its bus and the API's socket, waited for.
runtime_up() {
  local u
  u=$(ruid) || return 1
  systemctl start "user-runtime-dir@$u.service" "user@$u.service" >/dev/null 2>&1
  for _ in $(seq 1 60); do [ -S "/run/user/$u/bus" ] && break; sleep 1; done
  env -i PATH="$CLEAN_PATH" systemctl --user -M "$RT@" start podman.socket >/dev/null 2>&1
  for _ in $(seq 1 60); do [ -S "$SOCKDIR/podman.sock" ] && break; sleep 1; done
  [ -S "/run/user/$u/bus" ] && [ -S "$SOCKDIR/podman.sock" ]
}

# A configuration the Hub's parser takes: the required [server] and
# [content] keys, the data and keys directories under the work directory,
# the `podman` entry and the test image. Readable by the Hub's group
# only, as the package installs /etc/openseat/hub.toml.
write_config() {
  install -d -m 0700 -o "$HUB" -g "$HUB" "$DATA" "$KEYS"
  cat > "$CONFIG" <<EOF
[server]
hub_host = "localhost"
listen = "127.0.0.1:8080"
data_dir = "$DATA"
keys_dir = "$KEYS"
allow_insecure_cookies = true

[content]
mode = "subdomain"
domain = "apps.test"

$(storage_table)

[[backends]]
name = "pod"
kind = "podman"
default = true
$(podman_table)

[[images]]
name = "default"
reference = "$IMAGE"
python = [{ version = "3.13", path = "/usr/local/bin/python3.13" }]
tools = { uv = "/opt/uv" }
EOF
  chown "root:$HUB" "$CONFIG"
  chmod 0640 "$CONFIG"
}

# `check` as the Hub's user, its output in $WORK/$1.log; fails unless the
# configuration was taken. Further arguments go to `check`.
hub_check() {
  local name=$1
  shift
  [ -x "$HUBBIN" ] || { echo "no Hub was built" > "$WORK/$name.log"; return 2; }
  ashub "$HUBBIN" check --config "$CONFIG" "$@" > "$WORK/$name.log" 2>&1
  local rc=$?
  grep -q '^configuration: valid' "$WORK/$name.log" || return 2
  return "$rc"
}
# The line of `check` for one protection.
protection_line() { grep -E "^ *$2:" "$WORK/$1.log" | head -n 1; }
# Whether that `check` established the backend: it probed now or took
# the record, and printed no "NOT PROBED" (the runtime was refused).
established() {
  ! grep -q 'NOT PROBED:' "$WORK/$1.log" \
    && grep -qE '^  probed now:|recorded for this Hub and runtime are taken' "$WORK/$1.log"
}
# Why it did not: the line `check` printed.
not_probed() { grep -m1 'NOT PROBED:' "$WORK/$1.log" | sed 's/^ *//'; }
# A panic of the conformance test, with its message (the next line).
panics() {
  local found
  found=$(grep -A1 -E 'panicked at|^skipped' "$WORK/$1.log" 2> /dev/null | grep -v '^--$' | head -n 6 | tr '\n' ' ')
  # No panic: the program may not have started at all; its last words.
  [ -n "$found" ] || found="no panic; the log ends: $(tail -n 3 "$WORK/$1.log" 2> /dev/null | tr '\n' ' ' | cut -c1-300)"
  echo "$found"
}
# Each panic of a test log in full, one INFO line per line of it: the
# place, the message and an assertion's `left` and `right`, up to the
# blank line or the backtrace note that ends it.
panic_lines() {
  local check=$1 name=$2 line
  awk '/panicked at/ { on = 1 } on && (/^$/ || /^note: /) { on = 0 } on' "$WORK/$name.log" \
    | head -n 80 | while IFS= read -r line; do
      echo "F43|$ARCH|$check-PANIC|INFO|$line"
    done
}

# After an establishment that failed: the probe containers Podman still
# has, and Podman's events of the probes since $2 (their ends and any
# `oom` event), so that a run explains itself. A probe's raw answer and
# Podman's state of it are in the pending reason, which the panic lines
# print.
probe_state() {
  local check=$1 since=$2 line
  {
    pm ps -a --filter label=openseat.role=probe \
      --format 'left: {{.Names}} {{.Status}}' 2>&1 | head -n 10
    journalctl -q --since "@$since" _UID="$(ruid)" -o export 2>/dev/null \
      | awk -F= '/^PODMAN_EVENT=/ { e = $2 } /^PODMAN_NAME=/ { n = $2 }
          /^CONTAINER_EXIT_CODE=/ { c = $2 }
          /^$/ { if (n ~ /^openseat-probe-/ && (e == "died" || e == "oom"))
                   print "event: " e " " n " " c; e = n = c = "" }' | tail -n 30
  } | while IFS= read -r line; do
    echo "F43|$ARCH|$check-PROBES|INFO|$line"
  done
}

s_BUILD() {
  sec "BUILD: the Hub, the conformance test and the shim from this checkout"
  if [ -n "${OPENSEAT_HUB:-}" ]; then
    install -m 0755 "$OPENSEAT_HUB" "$HUBBIN"
  elif as_builder cargo build -q --locked -p openseat-hub --bin openseat-hub \
    --manifest-path "$ROOT/Cargo.toml" > "$WORK/build-hub.log" 2>&1; then
    install -m 0755 "$ROOT/target/debug/openseat-hub" "$HUBBIN"
  fi
  if [ -x "$HUBBIN" ]; then
    res BUILD-HUB PASS "$("$HUBBIN" --version 2>&1)"
  else
    res BUILD-HUB FAIL "$(tail -n 3 "$WORK/build-hub.log" 2>/dev/null | tr '\n' ' ')"
  fi
  local bin
  if as_builder cargo test -q --locked -p openseat-exec --test podman_conformance --no-run \
    --message-format=json --manifest-path "$ROOT/Cargo.toml" > "$WORK/build.json" 2> "$WORK/build-suite.log"; then
    bin=$(grep -o '"executable":"[^"]*podman_conformance[^"]*"' "$WORK/build.json" | tail -n 1 | cut -d'"' -f4)
    [ -n "$bin" ] && install -m 0755 "$bin" "$SUITEBIN"
  fi
  if [ -x "$SUITEBIN" ]; then
    res BUILD-SUITE PASS "the conformance test is built"
  else
    res BUILD-SUITE FAIL "$(tail -n 3 "$WORK/build-suite.log" 2>/dev/null | tr '\n' ' ')"
  fi
  # The shim, static for musl as the release builds it: every container of
  # the kind binds it as its entrypoint.
  local src=${OPENSEAT_SHIM:-} target=$ARCH-unknown-linux-musl
  if [ -z "$src" ]; then
    local rustup
    rustup=$(dirname "$(cargo_bin)")/rustup
    [ -x "$rustup" ] && as_builder "$rustup" target add "$target" > "$WORK/build-shim.log" 2>&1
    as_builder cargo build -q --locked --profile shim --target "$target" -p openseat-shim --bin shim \
      --manifest-path "$ROOT/Cargo.toml" >> "$WORK/build-shim.log" 2>&1 \
      && src=$ROOT/target/$target/shim/shim
  fi
  # Static as scripts/build-release.sh checks it: no program interpreter
  # and no shared library (`ldd` answers 0 for a static-pie program on
  # some hosts), and it runs here.
  local why=""
  if [ -z "$src" ] || [ ! -x "$src" ]; then
    why="not built: $(tail -n 3 "$WORK/build-shim.log" 2>/dev/null | tr '\n' ' ')"
  elif ! command -v readelf > /dev/null; then
    why="readelf (binutils) is not installed, so the shim cannot be shown static"
  elif readelf -lW "$src" | grep -q 'program interpreter'; then
    why="$src has a program interpreter"
  elif readelf -dW "$src" | grep -q '(NEEDED)'; then
    why="$src needs a shared library"
  elif ! "$src" selftest > /dev/null 2>&1; then
    why="$src selftest does not run"
  fi
  if [ -z "$why" ]; then
    install -d -m 0755 "$(dirname "$SHIM_PATH")"
    install -m 0755 -o root -g root "$src" "$SHIM_PATH"
    res BUILD-SHIM PASS "the static shim at $SHIM_PATH"
  else
    res BUILD-SHIM FAIL "no static shim: $why"
    show build-shim 20
  fi
  # The kind's system-call filter, as the package installs it.
  local pin
  pin=$(sed -n 's/^SECCOMP_SHA256="\([0-9a-f]*\)"$/\1/p' "$ROOT/scripts/verify-release.sh")
  if [ -n "$pin" ] && [ "$(sha256sum "$ROOT/packaging/seccomp.json" | cut -d' ' -f1)" = "$pin" ]; then
    install -d -m 0755 "$(dirname "$SECCOMP_PATH")"
    install -m 0644 -o root -g root "$ROOT/packaging/seccomp.json" "$SECCOMP_PATH"
    res BUILD-SECCOMP PASS "the system-call filter at $SECCOMP_PATH"
  else
    res BUILD-SECCOMP FAIL "packaging/seccomp.json does not have the pinned SHA-256 (${pin:-no pin})"
  fi
}

# Prints the set-up for $CONFIG, which names a directory for volumes, and
# runs it. Its log is setup-volumes.log.
setup_with_volumes() {
  write_config
  install -d -m 0711 -o "$HUB" -g "$HUB" "$VOLUMES"
  "$HUBBIN" containers setup --print --config "$CONFIG" > "$WORK/setup-volumes.sh" 2> "$WORK/setup-volumes.log" \
    && bash "$WORK/setup-volumes.sh" >> "$WORK/setup-volumes.log" 2>&1
}
s_SETUP() {
  sec "SETUP: the host set-up as the Hub prints it"
  if [ ! -x "$HUBBIN" ]; then
    res SETUP FAIL "no Hub was built to print the set-up"
    return
  fi
  # Packages, users and the printed set-up, run twice; kept in place.
  OS_S0B_KEEP=1 OPENSEAT_HUB="$HUBBIN" "$ROOT/tests/research/podman-step0b.sh" V U Z
  if ! getent passwd "$RT" > /dev/null; then
    res SETUP FAIL "the set-up made no runtime user"
  elif ! [ -s /etc/openseat/podman-setup ]; then
    res SETUP FAIL "the set-up's record /etc/openseat/podman-setup is not there"
  elif ! runtime_up; then
    res SETUP FAIL "the runtime user's manager or the runtime's socket did not come up ($(systemctl is-active "user@$(ruid).service"); linger $(loginctl show-user "$RT" -p Linger --value 2>&1))"
  elif ! setup_with_volumes || ! runtime_up; then
    res SETUP FAIL "the set-up with a directory for volumes: $(tail -n 3 "$WORK/setup-volumes.log" | tr '\n' ' ')"
  else
    res SETUP PASS "the runtime's socket is there; the runtime user's manager is active; $(stat -c '%n %U %a' "$VOLUMES/podman" "$VOLUMES/podman/pod" | tr '\n' ' ')"
  fi
}

s_IMAGE() {
  sec "IMAGE: the test image as the runtime user"
  install -d -m 0755 "$WORK/image"
  install -m 0644 "$ROOT/tests/images/podman-test.Containerfile" "$WORK/image/Containerfile"
  install -m 0644 "$ROOT/tests/images/setuid-id.c" "$WORK/image/setuid-id.c"
  if ! runtime_up; then
    res IMAGE FAIL "the runtime user's manager is not up"
  elif pm build -q -t "$IMAGE" -f "$WORK/image/Containerfile" "$WORK/image" > "$WORK/image.log" 2>&1; then
    res IMAGE PASS "$(pm image inspect -f '{{.Id}}' "$IMAGE" | cut -c1-12)"
  else
    res IMAGE FAIL "$(tail -n 3 "$WORK/image.log" | tr '\n' ' ')"
  fi
}

# The conformance test as the Hub's user; its output in $WORK/$1.log.
suite() {
  local name=$1
  shift
  ashub env OPENSEAT_PODMAN_CONFIG="$CONFIG" "$SUITEBIN" --test-threads=1 "$@" > "$WORK/$name.log" 2>&1
}

s_SUITE() {
  sec "SUITE: the conformance suite on the podman kind"
  write_config
  if [ ! -x "$SUITEBIN" ]; then
    res SUITE FAIL "the test was not built"
    return
  fi
  local since
  since=$(date +%s)
  if suite suite && ! grep -q '^skipped' "$WORK/suite.log"; then
    res SUITE PASS "$(grep 'test result' "$WORK/suite.log" | tail -n 1)"
  else
    res SUITE FAIL "$(panics suite) $(grep 'test result' "$WORK/suite.log" | tail -n 1)"
    # The checks of `runs_on_the_real_podman` that failed, each by name
    # with what it saw: the panic alone does not say which run it was.
    local line
    while IFS= read -r line; do
      res SUITE-CHECK INFO "$line"
    done < <(grep -o 'F43-FAILED|.*' "$WORK/suite.log" | cut -c1-600)
    panic_lines SUITE suite
    probe_state SUITE "$since"
    show suite 60
  fi
}

# Probe containers started since $1 (a time Podman's events read).
# Podman writes its events to the journal; a user below 1000 has none of
# its own, so `podman events` as the runtime user shows nothing. Root
# reads them in the system journal.
probes_started() {
  journalctl -q --since "@$1" _UID="$(ruid)" PODMAN_EVENT=start -o export 2>/dev/null \
    | grep -c '^PODMAN_NAME=openseat-probe-'
}

s_RECORD() {
  sec "RECORD: a start with nothing changed takes the record"
  write_config
  local started
  started=$(date +%s)
  if [ ! -x "$SUITEBIN" ]; then
    res RECORD FAIL "the test was not built"
  elif suite record a_start_with_nothing_changed_takes_the_record --exact \
    && grep -q '1 passed' "$WORK/record.log"; then
    res RECORD PASS "the second establishment took the record and ran no probe"
  else
    res RECORD FAIL "$(panics record) $(grep 'test result' "$WORK/record.log" | tail -n 1)"
    panic_lines RECORD record
    probe_state RECORD "$started"
    show record
  fi
  local since n
  since=$(date +%s)
  hub_check again --again
  local rc=$?
  n=$(probes_started "$since")
  # It passes when the backend was established by probing (probe
  # containers started) and `check` says that it stores nothing.
  local why=""
  if [ "$rc" = 2 ]; then
    why="check did not run: $(tail -n 2 "$WORK/again.log" | tr '\n' ' ')"
  elif ! established again; then
    why="the backend was not established: $(not_probed again)"
  elif [ "$n" -eq 0 ]; then
    why="check --again started no probe container"
  elif ! grep -q 'stores nothing' "$WORK/again.log"; then
    why="check --again does not say that it stores nothing"
  fi
  if [ -z "$why" ]; then
    res RECORD-AGAIN PASS "check --again probed ($n probe containers) and says it stores nothing"
  else
    res RECORD-AGAIN FAIL "$why"
    show again
  fi
}

s_RESTART() {
  sec "RESTART: the runtime user's manager restarted"
  write_config
  local u
  u=$(ruid)
  systemctl restart "user@$u.service"
  runtime_up
  hub_check restart --again
  local rc=$?
  # Established again after the restart, or refused with the way out.
  if [ "$rc" = 2 ]; then
    res RESTART FAIL "check did not run: $(tail -n 2 "$WORK/restart.log" | tr '\n' ' ')"
  elif established restart; then
    res RESTART PASS "the backend is established again after the restart (check exit $rc)"
  elif grep -q 'containers recover --print' "$WORK/restart.log"; then
    res RESTART PASS "check names containers recover --print: $(not_probed restart)"
  else
    res RESTART FAIL "the backend was not established: $(not_probed restart)"
    show restart
  fi
}

# The address rules in force on every unit above the runtime user's
# containers, as systemd reports them (C135: shown for both halves).
rules_in_force() {
  local u unit
  u=$(ruid)
  for unit in "user@$u.service" "user-$u.slice" user.slice -.slice; do
    printf '%s: deny=[%s] allow=[%s]; ' "$unit" \
      "$(systemctl show -p IPAddressDeny --value -- "$unit" 2>&1)" \
      "$(systemctl show -p IPAddressAllow --value -- "$unit" 2>&1)"
  done
}

# The suite's test of the allowed network, expecting $2 (none or reach);
# its output, which names each target and what the probe got, in
# $WORK/$1.log.
net_test() {
  ashub env OPENSEAT_PODMAN_CONFIG="$CONFIG" OPENSEAT_PODMAN_EXPECT_REACH="$2" "$SUITEBIN" \
    --test-threads=1 --nocapture --exact the_allowed_network_is_judged_as_the_rules_say \
    > "$WORK/$1.log" 2>&1 && grep -q '1 passed' "$WORK/$1.log"
}
net_targets() { grep -m1 '^allow-reach:' "$WORK/$1.log"; }

# The runtime user's manager and slice stopped and started again, so that
# the slice's rules are made anew from the files.
restart_slice() {
  local u
  u=$(ruid)
  systemctl daemon-reload
  systemctl stop "user@$u.service" "user-$u.slice" > /dev/null 2>&1
  runtime_up
}

s_NET() {
  sec "NET: with the address rules, then without them (C135)"
  write_config
  local u files f
  u=$(ruid)
  if [ ! -x "$SUITEBIN" ]; then
    res NET-BASE FAIL "the test was not built"
    return
  fi
  # With the rules: nothing reached, network_policy tested.
  res NET-RULES INFO "with the rules: $(rules_in_force)"
  if net_test net-base none; then
    res NET-BASE PASS "with the rules nothing is reached: $(net_targets net-base)"
  else
    res NET-BASE FAIL "$(net_targets net-base) $(panics net-base)"
    show net-base
  fi
  # The rules are in two drop-ins: the runtime user's manager and its
  # slice (the set-up's step 5); both go.
  files=$(ls /etc/systemd/system/user@"$u".service.d/openseat-network.conf \
    /etc/systemd/system/user-"$u".slice.d/openseat-network.conf 2>/dev/null)
  if [ -z "$files" ]; then
    res NET FAIL "no drop-in with the address rules"
    return
  fi
  install -d "$WORK/rules-saved"
  for f in $files; do
    install -D -m 0644 "$f" "$WORK/rules-saved$f"
    rm -f "$f"
  done
  restart_slice
  local left
  left=$(rules_in_force)
  res NET-NORULES INFO "without the rules: $left"
  if echo "$left" | grep -qE 'deny=\[[^]]'; then
    res NET FAIL "rules are still in force after their drop-ins were removed: $left"
  elif net_test net reach; then
    res NET PASS "without the rules the probe reaches a listener of the Hub and allow is refused: $(net_targets net)"
  else
    res NET FAIL "$(net_targets net) $(panics net)"
    show net
  fi
  for f in $files; do
    install -D -m 0644 "$WORK/rules-saved$f" "$f"
  done
  restart_slice
  res NET-RESTORED INFO "the rules back: $(rules_in_force)"
}

s_DELEGATE() {
  sec "DELEGATE: the controllers not delegated"
  write_config
  local u dropin line test_dropin cg
  u=$(ruid)
  cg=/sys/fs/cgroup/user.slice/user-$u.slice/user@$u.service
  dropin=$(grep -l '^Delegate=' /etc/systemd/system/user@"$u".service.d/*.conf 2>/dev/null | head -n 1)
  if [ -z "$dropin" ]; then
    res DELEGATE FAIL "no drop-in with Delegate="
    return
  fi
  # systemd 252 and later delegate cpu, memory and pids to every user
  # manager in its own user@.service: the set-up's drop-in alone removed
  # changes nothing there. Shown, then the delegation narrowed to pids by
  # a drop-in of this test (an empty Delegate= resets the list).
  mv "$dropin" "$WORK/delegate-saved"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
  runtime_up
  res DELEGATE-DEFAULT INFO "without the set-up's drop-in: $(systemctl show "user@$u.service" -p Delegate -p DelegateControllers | tr '\n' ' ')controllers $(cat "$cg/cgroup.controllers" 2>&1), subtree $(cat "$cg/cgroup.subtree_control" 2>&1)"
  test_dropin=/etc/systemd/system/user@$u.service.d/zz-openseat-43f-test.conf
  printf '[Service]\nDelegate=\nDelegate=pids\n' > "$test_dropin"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
  runtime_up
  res DELEGATE-NARROW INFO "with Delegate=pids: $(systemctl show "user@$u.service" -p DelegateControllers | tr '\n' ' ')controllers $(cat "$cg/cgroup.controllers" 2>&1), subtree $(cat "$cg/cgroup.subtree_control" 2>&1)"
  hub_check delegate --again
  local rc=$?
  line=$(protection_line delegate resource_limits)
  if [ "$rc" = 2 ]; then
    res DELEGATE FAIL "check did not run: $(tail -n 2 "$WORK/delegate.log" | tr '\n' ' ')"
  elif ! established delegate; then
    # Refused: the finding only when the refusal is for the controllers.
    if not_probed delegate | grep -qE 'controller .(cpu|memory|pids). is not delegated'; then
      res DELEGATE PASS "the runtime is refused: $(not_probed delegate)"
    else
      res DELEGATE FAIL "the backend was not established, not for the controllers: $(not_probed delegate)"
      show delegate
    fi
  elif [ -z "$line" ]; then
    res DELEGATE FAIL "check names no resource_limits"
  elif echo "$line" | grep -q 'present (tested)'; then
    res DELEGATE FAIL "resource_limits still tested with Delegate=pids: $line"
    show delegate
  else
    res DELEGATE PASS "$line"
  fi
  rm -f "$test_dropin"
  mv "$WORK/delegate-saved" "$dropin"
  systemctl daemon-reload
  systemctl restart "user@$u.service"
  runtime_up
}

s_READ() {
  sec "READ: the runtime user outside a container"
  write_config
  # Each first shown readable to the Hub's user: a refusal for the
  # runtime user then says something.
  if ! ashub ls "$DATA" > /dev/null 2>&1; then
    res READ FAIL "the Hub's user cannot list its own data directory either"
  elif asrt ls "$DATA" > /dev/null 2>&1; then
    res READ FAIL "the runtime user lists the Hub's data directory"
  else
    res READ PASS "the Hub's data directory is closed to the runtime user"
  fi
  if ! ashub cat "$CONFIG" > /dev/null 2>&1; then
    res READ-CONFIG FAIL "the Hub's user cannot read its configuration either"
  elif asrt cat "$CONFIG" > /dev/null 2>&1; then
    res READ-CONFIG FAIL "the runtime user reads the Hub's configuration"
  else
    res READ-CONFIG PASS "the Hub's configuration is closed to the runtime user"
  fi
}

# The runtime user's image store: one line per image id and reference,
# sorted. The evidence of IMG-NOPULL (C138(7)): it is the same before and
# after the test, whatever Podman's events backend records.
store_listing() {
  pm images --all --no-trunc --format '{{.ID}} {{.Repository}}:{{.Tag}}' 2>&1 | sort
}

# The control of IMG-NOPULL: the listing does change when an image is
# loaded on purpose (a second tag of the test image, from an archive),
# and is as before once that tag is removed. Prints `changed`, or why
# not.
CONTROL_TAG=localhost/openseat-control-43g:1
store_control() {
  local dir before loaded after
  dir=$(asrt mktemp -d) || { echo "no directory for the archive"; return; }
  if ! pm tag "$IMAGE" "$CONTROL_TAG" > /dev/null 2>&1 \
    || ! pm save -q -o "$dir/control.tar" "$CONTROL_TAG" > /dev/null 2>&1 \
    || ! pm rmi "$CONTROL_TAG" > /dev/null 2>&1; then
    pm rmi "$CONTROL_TAG" > /dev/null 2>&1
    asrt rm -rf "$dir"
    echo "the control's archive could not be made"
    return
  fi
  before=$(store_listing)
  pm load -q -i "$dir/control.tar" > /dev/null 2>&1
  loaded=$(store_listing)
  pm rmi "$CONTROL_TAG" > /dev/null 2>&1
  after=$(store_listing)
  asrt rm -rf "$dir"
  if [ "$before" = "$loaded" ]; then
    echo "the listing did not change when the control was loaded ($(echo "$before" | wc -l) lines)"
  elif [ "$before" != "$after" ]; then
    echo "the listing is not as before once the control was removed: $(diff <(echo "$before") <(echo "$after") | grep '^[<>]' | head -n 3 | tr '\n' ' ')"
  else
    echo changed
  fi
}

s_ENV() {
  sec "ENV: images and a Python environment (piece 4.3-G)"
  write_config
  if [ ! -x "$SUITEBIN" ]; then
    res ENV FAIL "the test was not built"
    return
  fi
  local since until check line failed control before after
  control=$(store_control)
  before=$(store_listing)
  since=$(date +%s)
  suite env images_and_a_python_build_on_the_real_podman --nocapture || true
  after=$(store_listing)
  if grep -q '^skipped' "$WORK/env.log"; then
    res ENV FAIL "the test was skipped: $(grep -m1 '^skipped' "$WORK/env.log")"
    return
  fi
  until=$(date +%s)
  for check in BUILD-PROBES IMG-PRESENT IMG-SELFTEST ENV-BUILD ENV-RECORD ENV-REMOVE IMG-MISSING; do
    # Anywhere on a line: the harness's `test … ` may stand before it.
    line=$(grep -m1 -o "F43-CHECK|$check|.*" "$WORK/env.log" | cut -d'|' -f3-)
    failed=$(grep -m1 -o "F43-FAILED|$check|.*" "$WORK/env.log" | cut -d'|' -f3-)
    if [ -n "$line" ]; then
      res "$check" PASS "$line"
    elif [ -n "$failed" ]; then
      res "$check" FAIL "$failed"
    else
      res "$check" FAIL "not reached: $(panics env)"
    fi
  done
  # Nothing pulled: the image store is the same before and after the test
  # and the absent reference resolves to nothing; the control shows the
  # same listing changes when an image is loaded on purpose (C138(7)).
  if [ "$control" != changed ]; then
    res IMG-NOPULL FAIL "the control: $control"
  elif [ "$before" != "$after" ]; then
    res IMG-NOPULL FAIL "the image store changed in the test ($(echo "$before" | wc -l) lines before, $(echo "$after" | wc -l) after): $(diff <(echo "$before") <(echo "$after") | grep '^[<>]' | head -n 5 | tr '\n' ' ')"
  elif pm image exists localhost/openseat-absent-43g:1; then
    res IMG-NOPULL FAIL "the absent reference resolves to an image after the test"
  else
    res IMG-NOPULL PASS "the image store is as before ($(echo "$after" | wc -l) lines) and the absent reference resolves to nothing; loading the control changed it"
  fi
  # Podman's events, for the record only.
  res IMG-NOPULL-EVENTS INFO "pull events in the test's window: $(pm events --stream=false --since "$since" --until "$until" --filter event=pull --format '{{.Name}}' 2>&1 | head -n 3 | tr '\n' ' ')"
  if grep -q 'test result: FAILED' "$WORK/env.log"; then
    panic_lines ENV env
    show env 80
  fi
}

s_RUNS() {
  sec "RUNS: runs in containers (piece 4.3-H)"
  write_config
  if [ ! -x "$SUITEBIN" ]; then
    res RUNS FAIL "the test was not built"
    return
  fi
  local check line failed
  suite runs runs_on_the_real_podman --nocapture || true
  if grep -q '^skipped' "$WORK/runs.log"; then
    res RUNS FAIL "the test was skipped: $(grep -m1 '^skipped' "$WORK/runs.log")"
    return
  fi
  for check in RUN-SUCCESS RUN-FAIL RUN-LIMIT RUN-DEADLINE RUN-CANCEL RUN-OUTPUT-REFUSED RUN-RESTART RUN-TREE-WATCH RUN-LOG-BOUND RUN-RETENTION RUN-REMOVED; do
    line=$(grep -m1 -o "F43-CHECK|$check|.*" "$WORK/runs.log" | cut -d'|' -f3-)
    failed=$(grep -m1 -o "F43-FAILED|$check|.*" "$WORK/runs.log" | cut -d'|' -f3-)
    if [ -n "$line" ]; then
      res "$check" PASS "$line"
    elif [ -n "$failed" ]; then
      res "$check" FAIL "$failed"
    else
      res "$check" FAIL "not reached: $(panics runs)"
    fi
  done
  if grep -q 'test result: FAILED' "$WORK/runs.log"; then
    panic_lines RUNS runs
    show runs 80
  fi
}

# The image of CUJ-C3 (LIVE), as the runtime user names it.
CUJ_IMAGE=localhost/openseat-cuj-43i:1
CUJ_NEXT=localhost/openseat-cuj-43i:next
KEEP_REPO=localhost/openseat/keep
# The kind's keep tags name the installation (C144): the new form, and
# any form (the old one included) for the checks that no tag is left.
KEEP_OWN="$KEEP_REPO/hub-[0-9a-f]+"
KEEP_ANY="$KEEP_REPO(/hub-[0-9a-f]+)?"

# Waits until the test opens the gate $1 or ends (its process $2 is
# gone): 0 when the gate is open. A poll, bounded by ten minutes; nothing
# is decided by the time it takes.
gate_wait() {
  local gate=$1 pid=$2
  for _ in $(seq 1 6000); do
    [ -e "$GATES/$gate" ] && return 0
    kill -0 "$pid" 2> /dev/null || { [ -e "$GATES/$gate" ]; return; }
    sleep 0.1
  done
  return 1
}
# Opens the gate $1 for the test, with the text $2.
gate_open() {
  printf '%s' "${2:-}" > "$GATES/$1.tmp"
  chown "$HUB" "$GATES/$1.tmp"
  mv "$GATES/$1.tmp" "$GATES/$1"
}
# The tags the runtime user's store has on the id $1, one line. When the
# runtime does not answer, it says so and fails: no answer is never "no
# keep tag".
tags_of() {
  local out
  if ! out=$(pm image inspect -f '{{range .RepoTags}}{{.}} {{end}}' "$1" 2>&1); then
    echo "(no answer of the runtime: $(printf '%s' "$out" | tr '\n' ' '))"
    return 1
  fi
  printf '%s' "$out" | tr '\n' ' '
}
# Whether the id $1 has a tag that matches the pattern $2: 0 yes, 1 no,
# 2 the runtime did not answer.
has_tag() {
  local tags
  tags=$(tags_of "$1") || return 2
  grep -qE "$2" <<< "$tags"
}
# The verdict of a check that the id $old has no keep tag left and the id
# $new has its own, for the check $1, with the words $2 before the
# observation. Judged only on answers: the old id must still be there (it
# goes with the operator's prune, after this), and a runtime that does not
# answer is a FAIL, never a PASS.
judge_unkept() {
  local check=$1 when=$2 st
  if ! pm image exists "$old"; then
    res "$check" FAIL "the old id $old is not there to be judged, or the runtime did not answer"
    return
  fi
  has_tag "$old" "$KEEP_ANY:"
  st=$?
  if [ "$st" = 0 ]; then
    res "$check" FAIL "$when the old id keeps a keep tag: $(tags_of "$old")"
    return
  elif [ "$st" != 1 ]; then
    res "$check" FAIL "$when the runtime did not answer for the old id's tags: $(tags_of "$old")"
    return
  fi
  has_tag "$new" "$KEEP_OWN:$new"
  st=$?
  if [ "$st" = 0 ]; then
    res "$check" PASS "$when the old id's tags: '$(tags_of "$old")'; the new id's: $(tags_of "$new")"
  elif [ "$st" = 1 ]; then
    res "$check" FAIL "$when the new id has no keep tag: $(tags_of "$new")"
  else
    res "$check" FAIL "$when the runtime did not answer for the new id's tags: $(tags_of "$new")"
  fi
}

# The lines of a log of the conformance test for each of the named checks.
volume_checks() { # log, checks
  local log=$1 check line failed
  shift
  for check in "$@"; do
    line=$(grep -m1 -o "F43-CHECK|$check|.*" "$WORK/$log.log" | cut -d'|' -f3-)
    failed=$(grep -m1 -o "F43-FAILED|$check|.*" "$WORK/$log.log" | cut -d'|' -f3-)
    if [ -n "$line" ]; then
      res "$check" PASS "$line"
    elif [ -n "$failed" ]; then
      res "$check" FAIL "$failed"
    else
      res "$check" FAIL "not reached: $(panics "$log")"
    fi
  done
  if ! grep -q 'test result: ok. 1 passed' "$WORK/$log.log"; then
    res "VOLUMES-$log" FAIL "the test did not pass: $(panics "$log")"
    show "$log" 80
  fi
}
# The process and the start of the container of the app that the note names.
upgrade_container() {
  pm inspect -f '{{.State.Pid}} {{.State.StartedAt}}' "openseat-$(sed 's/.* //' "$WORK/upgrade/note")" 2>&1
}
s_VOLUMES() {
  sec "VOLUMES: the volumes of galaxies (GX4)"
  write_config
  if [ ! -x "$SUITEBIN" ]; then
    res VOLUMES FAIL "the test was not built"
    return
  fi
  local raise=a_set_up_of_before_volumes_is_raised_with_an_app_running before after n groups
  install -d -m 0700 -o "$HUB" -g "$HUB" "$WORK/upgrade"
  # A host of before volumes. What is in the backend's directory is of this
  # script's earlier sections.
  find "$VOLUMES/podman" -mindepth 2 -delete 2> /dev/null
  rmdir "$VOLUMES/podman/pod" "$VOLUMES/podman"
  echo 1 > /etc/openseat/podman-setup
  raised() {
    ashub env OPENSEAT_PODMAN_CONFIG="$CONFIG" OPENSEAT_PODMAN_UPGRADE="$1" \
      OPENSEAT_PODMAN_UPGRADE_NOTE="$WORK/upgrade/note" \
      "$SUITEBIN" --test-threads=1 --nocapture --exact "$raise" > "$WORK/upgrade-$1.log" 2>&1
  }
  CALL_LIMIT=600 raised before
  volume_checks upgrade-before VOL-UPGRADE-BEFORE
  before=$(upgrade_container)
  if ! setup_with_volumes || ! runtime_up; then
    res VOL-UPGRADE-SETUP FAIL "the set-up, run again: $(tail -n 3 "$WORK/setup-volumes.log" | tr '\n' ' ')"
  else
    after=$(upgrade_container)
    if [ "$(cat /etc/openseat/podman-setup)" = 2 ] && [ -n "$before" ] && [ "$before" = "$after" ] \
      && kill -0 "${before%% *}" 2> /dev/null; then
      res VOL-UPGRADE-SETUP PASS "the set-up is of version 2, and the app's container is the same process: $after"
    else
      res VOL-UPGRADE-SETUP FAIL "version $(cat /etc/openseat/podman-setup); the app's container before: $before; after: $after"
    fi
  fi
  CALL_LIMIT=600 raised after
  volume_checks upgrade-after VOL-UPGRADE-AFTER
  # How `inspect` writes the groups of a container.
  pm rm -f openseat-podtest-groups > /dev/null 2>&1
  pm create -q --network=none --name openseat-podtest-groups --group-add 61001 --group-add 61002 "$IMAGE" true > "$WORK/groups.log" 2>&1
  groups=$(pm inspect -f '{{json .HostConfig.GroupAdd}}' openseat-podtest-groups 2>&1)
  pm rm -f openseat-podtest-groups > /dev/null 2>&1
  if [ "$groups" = '["61001","61002"]' ]; then
    res VOL-GROUPADD PASS "HostConfig.GroupAdd is $groups"
  else
    res VOL-GROUPADD FAIL "HostConfig.GroupAdd is $groups, not the two numbers as text: a start with a volume would be refused"
  fi
  # The three images of the test.
  install -d -m 0755 "$WORK/volume-images"
  printf 'FROM %s\nRUN mkdir -p /mnt/of-the-image && echo x > /mnt/of-the-image/file\n' "$IMAGE" > "$WORK/volume-images/1"
  printf 'FROM %s\nRUN rmdir /mnt; mkdir -p /srv/real && echo x > /srv/real/of-the-image && ln -s /srv/real /mnt\n' "$IMAGE" > "$WORK/volume-images/2"
  # shellcheck disable=SC2016
  printf 'FROM %s\nRUN for g in $(seq 61000 61060); do echo "$g:x:4242:" >> /etc/group; done\n' "$IMAGE" > "$WORK/volume-images/3"
  for n in 1 2 3; do
    if ! CALL_LIMIT=300 pm build -q --pull=never -t "$VOLUME_IMAGE:$n" -f "$WORK/volume-images/$n" "$WORK/volume-images" > "$WORK/volume-image.log" 2>&1; then
      res VOLUMES FAIL "the image $n was not built: $(tail -n 3 "$WORK/volume-image.log" | tr '\n' ' ')"
      return
    fi
  done
  CALL_LIMIT=1800 ashub env OPENSEAT_PODMAN_CONFIG="$CONFIG" \
    OPENSEAT_PODMAN_VOLUME_IMAGES="$VOLUME_IMAGE:1 $VOLUME_IMAGE:2 $VOLUME_IMAGE:3" \
    "$SUITEBIN" --test-threads=1 --nocapture --exact volumes_on_the_real_podman > "$WORK/volumes.log" 2>&1
  volume_checks volumes VOL-CASES VOL-IDS VOL-READ-ONLY VOL-SOCKET VOL-MNT-HIDDEN VOL-MNT-LINK VOL-GROUP-NAME VOL-DEADLINE
  pm rmi "$VOLUME_IMAGE:1" "$VOLUME_IMAGE:2" "$VOLUME_IMAGE:3" > /dev/null 2>&1
}
s_LIVE() {
  sec "LIVE: CUJ-C3, living with an image whose reference moves (piece 4.3-I)"
  write_config
  if [ ! -x "$SUITEBIN" ]; then
    res LIVE FAIL "the test was not built"
    return
  fi
  if ! pm image exists "$IMAGE"; then
    res LIVE FAIL "the test image $IMAGE is not there (the section IMAGE builds it)"
    return
  fi
  # Two images with two ids: only a label differs. Built here, never
  # pulled: both are FROM the test image, which is local.
  install -d -m 0755 "$WORK/cuj"
  local n
  for n in 1 2; do
    printf 'FROM %s\nLABEL cuj43i="%s"\n' "$IMAGE" "$n" > "$WORK/cuj/Containerfile.$n"
  done
  pm rmi -f "$CUJ_IMAGE" "$CUJ_NEXT" > /dev/null 2>&1
  if ! pm build -q --pull=never -t "$CUJ_IMAGE" -f "$WORK/cuj/Containerfile.1" "$WORK/cuj" > "$WORK/cuj-build.log" 2>&1 \
    || ! pm build -q --pull=never -t "$CUJ_NEXT" -f "$WORK/cuj/Containerfile.2" "$WORK/cuj" >> "$WORK/cuj-build.log" 2>&1; then
    res LIVE FAIL "the two images were not built: $(tail -n 3 "$WORK/cuj-build.log" | tr '\n' ' ')"
    return
  fi
  local old new
  old=$(pm image inspect -f '{{.Id}}' "$CUJ_IMAGE")
  new=$(pm image inspect -f '{{.Id}}' "$CUJ_NEXT")
  if [ -z "$old" ] || [ "$old" = "$new" ]; then
    res LIVE FAIL "the two images do not have two ids: '$old' and '$new'"
    return
  fi
  res LIVE-IMAGES INFO "$CUJ_IMAGE is $old; $CUJ_NEXT is $new"
  GATES=$WORK/gates
  install -d -m 0700 -o "$HUB" -g "$HUB" "$GATES"
  ashub env OPENSEAT_PODMAN_CONFIG="$CONFIG" OPENSEAT_PODMAN_GATES="$GATES" \
    OPENSEAT_PODMAN_CUJ_IMAGE="$CUJ_IMAGE" "$SUITEBIN" --test-threads=1 --exact \
    living_with_images_on_the_real_podman --nocapture > "$WORK/live.log" 2>&1 &
  local pid=$! seen
  # Step 2: the keep tag; the reference moves; the prune.
  if ! gate_wait kept "$pid"; then
    res CUJ-KEEP FAIL "the test did not open the gate kept: $(panics live)"
  else
    seen=$(cat "$GATES/kept")
    if [ "$seen" != "$old" ]; then
      res CUJ-KEEP FAIL "the test found the id '$seen', the image is $old"
    elif tags_of "$old" | grep -qE "$KEEP_OWN:$old"; then
      res CUJ-KEEP PASS "$old has the tags $(tags_of "$old")"
    else
      res CUJ-KEEP FAIL "$old has no keep tag: its tags are $(tags_of "$old")"
    fi
  fi
  pm tag "$new" "$CUJ_IMAGE" > "$WORK/cuj-move.log" 2>&1
  pm untag "$new" "$CUJ_NEXT" >> "$WORK/cuj-move.log" 2>&1
  if [ "$(pm image inspect -f '{{.Id}}' "$CUJ_IMAGE" 2>&1)" != "$new" ]; then
    res CUJ-MOVE FAIL "the reference did not move: $(tr '\n' ' ' < "$WORK/cuj-move.log")"
  fi
  # C141(1): only the keep tag may hold the old id in the prune. No
  # container is on it (the test stopped its instance before the gate),
  # and its only name is the keep tag; without the tag it is dangling and
  # the prune removes it. A third image, dangling on purpose, shows that
  # this prune removes what nothing holds.
  local holders control
  holders=$(pm ps -a --filter "ancestor=$old" --format '{{.Names}}' 2>&1 | tr '\n' ' ')
  printf 'FROM %s\nLABEL cuj43i="control"\n' "$IMAGE" > "$WORK/cuj/Containerfile.3"
  control=$(pm build -q --pull=never -f "$WORK/cuj/Containerfile.3" "$WORK/cuj" 2> "$WORK/cuj-control.log" | tail -n 1)
  pm image prune -f > "$WORK/cuj-prune.log" 2>&1
  if [ -n "${holders// /}" ]; then
    res CUJ-PRUNE FAIL "containers still hold the old id, so the prune proves nothing about the keep tag: $holders"
  elif [ -z "$control" ] || pm image exists "$control"; then
    res CUJ-PRUNE FAIL "the prune did not remove a dangling image ('$control'), so it proves nothing: $(tr '\n' ' ' < "$WORK/cuj-prune.log" | cut -c1-200)"
  elif pm image exists "$old"; then
    res CUJ-PRUNE PASS "no container on the old id, and it is still there after the prune, which removed the dangling control image; the prune removed: $(tr '\n' ' ' < "$WORK/cuj-prune.log" | cut -c1-200)"
  else
    res CUJ-PRUNE FAIL "the prune removed the old id a version needs; its output: $(tr '\n' ' ' < "$WORK/cuj-prune.log" | cut -c1-300); the old id's tags before: see CUJ-KEEP"
  fi
  gate_open moved
  # Step 4: the keep tag moved; the old id goes.
  if ! gate_wait rebuilt "$pid"; then
    res CUJ-UNKEPT FAIL "the test did not open the gate rebuilt: $(panics live)"
  else
    judge_unkept CUJ-UNKEPT "after the rebuild"
  fi
  if ! pm rmi "$old" > "$WORK/cuj-rmi.log" 2>&1; then
    res CUJ-GONE-SETUP INFO "the old id was not removed: $(tr '\n' ' ' < "$WORK/cuj-rmi.log"); containers on it: $(pm ps -a --filter "ancestor=$old" --format '{{.Names}} {{.Status}}' 2>&1 | tr '\n' ' ')"
  fi
  gate_open gone
  wait "$pid"
  local check line failed
  for check in CUJ-OLD-ID CUJ-STARTED CUJ-NEWID CUJ-OLD-START CUJ-REBUILD CUJ-GONE; do
    line=$(grep -m1 -o "F43-CHECK|$check|.*" "$WORK/live.log" | cut -d'|' -f3-)
    failed=$(grep -m1 -o "F43-FAILED|$check|.*" "$WORK/live.log" | cut -d'|' -f3-)
    if [ -n "$line" ]; then
      res "$check" PASS "$line"
    elif [ -n "$failed" ]; then
      res "$check" FAIL "$failed"
    elif grep -q '^skipped' "$WORK/live.log"; then
      res "$check" FAIL "the test was skipped: $(grep -m1 '^skipped' "$WORK/live.log")"
    else
      res "$check" FAIL "not reached: $(panics live)"
    fi
  done
  if grep -q 'test result: FAILED' "$WORK/live.log"; then
    panic_lines LIVE live
    show live 80
  fi
  pm rmi -f "$CUJ_IMAGE" "$CUJ_NEXT" "$old" "$new" ${control:+"$control"} > /dev/null 2>&1
}

# The configuration of MOVE: the helper's and the Hub's, with both
# backends on one data directory of its own. The helper reads it as root;
# the test gives the Hub its own port.
MOVE_DATA=$WORK/move-data
MOVE_CONFIG=$WORK/move.toml
write_move_config() { # python version, python path, uv
  install -d -m 0700 -o "$HUB" -g "$HUB" "$MOVE_DATA" "$KEYS" "$WORK/move-home"
  local d
  for d in bundles envs builds spaces moving runs logs logs/instances logs/builds logs/deployments logs/runs; do
    install -d -m 0700 -o "$HUB" -g "$HUB" "$MOVE_DATA/$d"
  done
  cat > "$MOVE_CONFIG" <<EOF
[server]
hub_host = "localhost"
listen = "127.0.0.1:18090"
data_dir = "$MOVE_DATA"
keys_dir = "$KEYS"
allow_insecure_cookies = true

[content]
mode = "subdomain"
domain = "apps.test"

$(storage_table)

[isolation]
uid_range = [61184, 63999]
namespace = "$TEST_NS"

[repositories]
allowed_hosts = ["pypi.org", "files.pythonhosted.org"]

[tools]
uv = "$3"

[[interpreters.python]]
version = "$1"
path = "$2"

[[backends]]
name = "sys"
kind = "systemd"
default = true

[[backends]]
name = "pod"
kind = "podman"
$(podman_table)

[[images]]
name = "default"
reference = "$IMAGE"
python = [{ version = "3.13", path = "/usr/local/bin/python3.13" }]
tools = { uv = "/opt/uv" }
EOF
  chown "root:$HUB" "$MOVE_CONFIG"
  chmod 0640 "$MOVE_CONFIG"
}

# The units of MOVE have names of this run: the helper's unit, and the
# scope of the test with the Hubs and CLIs it starts. The helper itself
# listens where the Hubs of this script's namespace look for it (an
# installation's helper has the default prefix's socket and is not asked);
# another process there is a FAIL, never used.
MOVE_UNIT=openseat-move-helper-$$
MOVE_SCOPE=openseat-move-test-$$
HELPER_SOCK=/run/$TEST_PREFIX-helper/helper.sock
PODMAN_ROOT=/var/lib/openseat-podman
# The bound of the test as a whole, in seconds; each move in it has its
# own bound of twenty minutes.
MOVE_BOUND=${OPENSEAT_MOVE_BOUND:-5400}

# `pm` with a bound of $1 seconds.
tpm() {
  local t=$1 u
  shift
  u=$(ruid)
  (cd / && timeout "$t" sudo -u "$RT" env -i PATH="$CLEAN_PATH" HOME="/var/lib/$RT" USER="$RT" LOGNAME="$RT" \
    XDG_RUNTIME_DIR="/run/user/$u" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$u/bus" podman "$@")
}

# The installation id of MOVE's Hub, once its first start wrote it.
move_installation() { cat "$MOVE_DATA/podman-installation-id" 2> /dev/null; }

# What the `podman` side holds of the space $1, as root sees it: its data
# directory, operation directories of crossings made since the section
# began, maintenance containers of this Hub. "nothing" when none.
podman_left() {
  local id=$1 found="" op inst c
  if [ -e "$PODMAN_ROOT/data/spaces/$id" ]; then
    found="$PODMAN_ROOT/data/spaces/$id ($(find "$PODMAN_ROOT/data/spaces/$id" 2> /dev/null | wc -l) entries);"
  fi
  for op in "$PODMAN_ROOT"/transfer/op-*; do
    [ -e "$op" ] || continue
    grep -qxF "${op##*/}" "$WORK/move-ops-before" && continue
    found="$found $op;"
  done
  inst=$(move_installation)
  if [ -n "$inst" ]; then
    c=$(podman_maint_of "$inst")
    [ -n "$c" ] && found="$found maintenance containers: $c"
  fi
  echo "${found:-nothing}"
}
podman_maint_of() {
  tpm 60 ps -a --filter "label=openseat.hub=$1" --filter label=openseat.role=maint \
    --format '{{.Names}} {{.Status}}' 2>&1 | tr '\n' ';'
}

# Answers the test's questions about the `podman` side (see `e2e_move`'s
# `podman_side_empty`): `look-<n>` holds a space's id, `seen-<n>` the
# answer.
answer_looks() {
  local req n id
  for req in "$GATES"/look-*; do
    [ -e "$req" ] || continue
    n=${req##*/look-}
    [ -e "$GATES/seen-$n" ] && continue
    id=$(head -c 64 "$req")
    if [[ $id =~ ^[0-9a-zA-Z-]+$ ]]; then
      gate_open "seen-$n" "$(podman_left "$id")"
    else
      gate_open "seen-$n" "a question with an id that is not one: '$id'"
    fi
  done
}

# The units of this run that are still there: the test's scope (its Hubs
# and CLIs with it), the helper's unit, and the units the helper started
# for this run's data directory since the section began. Units of others
# are left alone.
stop_move_units() {
  systemctl stop "$MOVE_SCOPE.scope" 2> /dev/null
  systemctl stop "$MOVE_UNIT.service" 2> /dev/null
  local unit
  for unit in $(systemctl list-units --all --plain --no-legend "$TEST_PREFIX-[ibprn]-*" 2> /dev/null | awk '{print $1}'); do
    grep -qxF "$unit" "$WORK/move-units-before" 2> /dev/null && continue
    systemctl cat "$unit" 2> /dev/null | grep -qF "$MOVE_DATA" || continue
    timeout 120 systemctl stop "$unit" 2> /dev/null
    systemctl reset-failed "$unit" 2> /dev/null
  done
  systemctl reset-failed "$MOVE_UNIT.service" 2> /dev/null
}

# What a run of MOVE left on the `podman` side, removed: the containers of
# this run's Hub (its installation id), and the data and bundles of the
# spaces the test made (`F43-INFO|space|<id>`), and new operation
# directories. A run whose test passed must leave nothing: its space was
# deleted; what is found then is a FAIL.
clean_move() {
  local passed=$1 inst ids id removed="" c
  inst=$(move_installation)
  if [ -n "$inst" ]; then
    c=$(tpm 60 ps -a -q --filter "label=openseat.hub=$inst" 2> /dev/null | tr '\n' ' ')
    if [ -n "$c" ]; then
      # shellcheck disable=SC2086
      tpm 300 rm -f -t 10 $c > /dev/null 2>&1
      removed="containers of the installation $inst: $c;"
    fi
  fi
  ids=$(grep -o 'F43-INFO|space|[0-9a-zA-Z-]*' "$WORK/move.log" 2> /dev/null | cut -d'|' -f3 | sort -u)
  for id in $ids; do
    for d in "$PODMAN_ROOT/data/spaces/$id" "$PODMAN_ROOT/data/bundles/$id"; do
      if [ -e "$d" ]; then
        rm -rf --one-file-system "$d"
        removed="$removed $d;"
      fi
    done
  done
  for d in "$PODMAN_ROOT"/transfer/op-*; do
    [ -e "$d" ] || continue
    grep -qxF "${d##*/}" "$WORK/move-ops-before" && continue
    rm -rf --one-file-system "$d"
    removed="$removed $d;"
  done
  if [ -z "$removed" ]; then
    res MOVE-CLEAN PASS "nothing of the run was left on the podman side"
  elif [ "$passed" = 1 ]; then
    res MOVE-CLEAN FAIL "left after the space's deletion, now removed: $removed"
  else
    res MOVE-CLEAN INFO "left by the failed run, now removed: $removed"
  fi
}

s_MOVE() {
  sec "MOVE: a space with data moves between systemd and podman (piece 4.3-K)"
  local why="" python uv version
  python=$(command -v python3.13 || command -v python3.12 || command -v python3 || true)
  [ -n "$python" ] && python=$(readlink -f "$python")
  uv=$(command -v uv || true)
  [ -d /run/systemd/system ] || why="systemd is not the service manager here"
  [ -x /usr/bin/pasta ] || why="${why:+$why; }/usr/bin/pasta is missing (package passt)"
  [ -n "$uv" ] || why="${why:+$why; }uv is not on the PATH"
  case "$python" in /usr/* | /opt/*/*/*) ;; *) why="${why:+$why; }no Python 3 under /usr or /opt (found '$python')" ;; esac
  [ -S "$SOCKDIR/podman.sock" ] || why="${why:+$why; }the runtime user's socket $SOCKDIR/podman.sock is not there"
  tpm 60 image exists "$IMAGE" || why="${why:+$why; }the test image $IMAGE is not there (the section IMAGE builds it)"
  # Another helper must not answer this run's Hub.
  local listener
  listener=$(ss -xlpn 2> /dev/null | grep -F " $HELPER_SOCK " | head -n 1)
  [ -z "$listener" ] || why="${why:+$why; }another process listens on $HELPER_SOCK already: $listener"
  if [ -n "$why" ]; then
    res MOVE FAIL "cannot run: $why"
    return
  fi
  version=$("$python" -c 'import platform; print(platform.python_version())')
  # The helper, the CLI and the test, from this checkout.
  local bin=""
  if as_builder timeout 3600 cargo build -q --locked -p openseat-helper -p openseat-cli \
    --manifest-path "$ROOT/Cargo.toml" > "$WORK/move-build.log" 2>&1 \
    && as_builder timeout 3600 cargo test -q --locked -p openseat-hub --test e2e_move --no-run \
      --message-format=json --manifest-path "$ROOT/Cargo.toml" > "$WORK/move-build.json" 2>> "$WORK/move-build.log"; then
    bin=$(grep -o '"executable":"[^"]*e2e_move[^"]*"' "$WORK/move-build.json" | tail -n 1 | cut -d'"' -f4)
  fi
  if [ -z "$bin" ] || [ ! -x "$bin" ]; then
    res MOVE FAIL "the helper, the CLI or the test was not built: $(tail -n 5 "$WORK/move-build.log" | tr '\n' ' ')"
    return
  fi
  install -d -m 0755 "$WORK/bin"
  install -m 0755 "$uv" "$WORK/bin/uv"
  write_move_config "$version" "$python" "$WORK/bin/uv"
  # What is there before the section: units and operation directories of
  # others are never stopped or removed.
  systemctl list-units --all --plain --no-legend "$TEST_PREFIX-[ibprn]-*" 2> /dev/null | awk '{print $1}' \
    > "$WORK/move-units-before"
  find "$PODMAN_ROOT/transfer" -maxdepth 1 -name 'op-*' -printf '%f\n' 2> /dev/null > "$WORK/move-ops-before"
  # The runtime directories of the namespace, made only when they are not
  # there: one an earlier run left keeps its owner and modes.
  [ -d "/run/$TEST_PREFIX" ] || install -d -o "$HUB" -g "$HUB" -m 0711 "/run/$TEST_PREFIX"
  [ -d "/run/$TEST_PREFIX/i" ] || install -d -o "$HUB" -g "$HUB" -m 0711 "/run/$TEST_PREFIX/i"
  [ -d "/run/$TEST_PREFIX-helper" ] || install -d -o root -g "$HUB" -m 0750 "/run/$TEST_PREFIX-helper"
  res MOVE-RUNDIRS INFO "$(stat -c '%n %U:%G %a' "/run/$TEST_PREFIX" "/run/$TEST_PREFIX/i" "/run/$TEST_PREFIX-helper" | tr '\n' ' ')"
  if ! systemd-run --quiet --unit="$MOVE_UNIT" --collect \
    -p StandardOutput="append:$WORK/move-helper.log" -p StandardError="append:$WORK/move-helper.log" \
    "$ROOT/target/debug/openseat-helper" --config "$MOVE_CONFIG" --socket "$HELPER_SOCK"; then
    res MOVE FAIL "the helper's unit $MOVE_UNIT did not start"
    return
  fi
  # A poll for the socket, bounded by thirty seconds; the listener must be
  # this run's helper.
  local main=""
  for _ in $(seq 1 300); do
    main=$(systemctl show -p MainPID --value "$MOVE_UNIT.service" 2> /dev/null)
    listener=$(ss -xlpn 2> /dev/null | grep -F " $HELPER_SOCK " | head -n 1)
    [ -n "$listener" ] && break
    sleep 0.1
  done
  if [ -z "$listener" ] || [ -z "$main" ] || [ "$main" = 0 ] || ! grep -q "pid=$main," <<< "$listener"; then
    res MOVE FAIL "the helper $MOVE_UNIT (main process ${main:-none}) does not listen on $HELPER_SOCK; the listener: '${listener:-none}'; its log: $(tail -n 5 "$WORK/move-helper.log" 2> /dev/null | tr '\n' ' ')"
    stop_move_units
    return
  fi
  GATES=$WORK/move-gates
  install -d -m 0700 -o "$HUB" -g "$HUB" "$GATES"
  # The test runs in a scope of its own, so that stopping it ends the Hubs
  # and CLIs it started; it is stopped at the bound.
  (cd / && exec systemd-run --quiet --scope --unit="$MOVE_SCOPE" \
    sudo -u "$HUB" env -i PATH="$CLEAN_PATH" HOME="$WORK/move-home" OPENSEAT_HOST_CONFIG="$MOVE_CONFIG" \
    OPENSEAT_CLI_BINARY="$ROOT/target/debug/openseat" OPENSEAT_MOVE_GATES="$GATES" \
    ${ACCEPT_VERSION:+OPENSEAT_TEST_PODMAN_ACCEPT_VERSION="$ACCEPT_VERSION"} \
    "$bin" --test-threads=1 --nocapture) > "$WORK/move.log" 2>&1 &
  local pid=$! began=$SECONDS timed_out=0
  while kill -0 "$pid" 2> /dev/null; do
    answer_looks
    if [ $((SECONDS - began)) -gt "$MOVE_BOUND" ]; then
      echo "the test did not end within $MOVE_BOUND s; its scope is stopped" >> "$WORK/move.log"
      timed_out=1
      systemctl stop "$MOVE_SCOPE.scope" 2> /dev/null
      break
    fi
    sleep 0.2
  done
  wait "$pid"
  res MOVE-TIME INFO "the test took $((SECONDS - began)) s (bound $MOVE_BOUND s)"
  local check line failed passed=1
  for check in MOVE-SETUP MOVE-FAIL-HANDOVER MOVE-FAIL-TAKE MOVE-TO-PODMAN MOVE-PODMAN-WRITES \
    MOVE-FAIL-COUNT MOVE-FAIL-HANDOVER-PODMAN MOVE-FAIL-TAKE-SYSTEMD \
    MOVE-FAIL-DEPLOY-SYSTEMD MOVE-TO-SYSTEMD MOVE-SYSTEMD-WRITES \
    MOVE-FAIL-DEPLOY-PODMAN MOVE-RESTART MOVE-NOTHING-LEFT MOVE-VOLUME; do
    line=$(grep -m1 -o "F43-CHECK|$check|.*" "$WORK/move.log" | cut -d'|' -f3-)
    failed=$(grep -m1 -o "F43-FAILED|$check|.*" "$WORK/move.log" | cut -d'|' -f3-)
    if [ -n "$line" ]; then
      res "$check" PASS "$line"
    elif [ -n "$failed" ]; then
      res "$check" FAIL "$failed"
      passed=0
    elif [ "$timed_out" = 1 ]; then
      res "$check" FAIL "not reached: the test was stopped at its bound of $MOVE_BOUND s"
      passed=0
    elif grep -q '^SKIPPED' "$WORK/move.log"; then
      res "$check" FAIL "the test was skipped: $(grep -m1 '^SKIPPED' "$WORK/move.log")"
      passed=0
    else
      res "$check" FAIL "not reached: $(panics move)"
      passed=0
    fi
  done
  if [ "$passed" = 0 ] || grep -q 'test result: FAILED' "$WORK/move.log"; then
    passed=0
    panic_lines MOVE move
    show move 200
    echo "  | the helper's log:"
    show move-helper 60
    echo "  | the units of the run and the containers of its Hub:"
    {
      systemctl list-units --all --plain --no-legend "$TEST_PREFIX-*" 2> /dev/null | grep -vxFf "$WORK/move-units-before"
      [ -n "$(move_installation)" ] && tpm 60 ps -a --filter "label=openseat.hub=$(move_installation)" \
        --format '{{.Names}} {{.Status}} {{.Labels}}' 2>&1
    } | head -n 40 | sed 's/^/  | /'
  fi
  stop_move_units
  clean_move "$passed"
}

# ---------------------------------------------------------------- 4.3-L

# The files of the neutral suite (piece 4.0-A, C46), in the order
# scripts/host-tests.sh runs them.
NEUTRAL_FILES=(e2e_fastapi e2e_sessions e2e_per_user e2e_jobs e2e_hub_socket e2e_unstable_parts
  e2e_variants e2e_scheduler e2e_rebuild e2e_volumes)
# The longest one test of the neutral suite may take, and the longest the
# test of CUJ-C3 may take, in seconds. Bounds, not expectations.
NEUTRAL_LIMIT=1500
# The directory of content types of the neutral suite's tests
# (tests/common/types_dir.rs).
NEUTRAL_TYPES=/run/openseat-podman-test-types
CUJ_LIMIT=3000
# Bounds of the builds, in seconds.
BUILD_LIMIT=3600

# The runtime's containers, one INFO line each, under the check $1.
containers_now() {
  local line n=0
  while IFS= read -r line; do
    n=$((n + 1))
    res "$1" INFO "$line"
  done < <(CALL_LIMIT=60 asrt podman ps -a --format '{{.Names}} {{.Status}} {{.Image}} hub={{index .Labels "openseat.hub"}} role={{index .Labels "openseat.role"}}' 2>&1 | head -n 60)
  [ "$n" -gt 0 ] || res "$1" INFO "no container"
}

# The installation label of the Hub whose data directory is $1, or nothing.
installation_of() {
  local id
  # No Hub of the section got as far as the kind's establishment.
  [ -r "$1/podman-installation-id" ] || return 0
  id=$(tr -d '[:space:]' < "$1/podman-installation-id")
  [ -n "$id" ] && echo "hub-$id"
  return 0
}

# Removes the containers of the installation of the data directory $1, and
# says which, under the check $2.
remove_installation_containers() {
  local label names
  label=$(installation_of "$1")
  [ -n "$label" ] || return 0
  names=$(CALL_LIMIT=60 asrt podman ps -a -q --filter "label=openseat.hub=$label" 2>/dev/null | tr '\n' ' ')
  if [ -n "${names// /}" ]; then
    res "$2" INFO "containers of $label removed: $(CALL_LIMIT=60 asrt podman ps -a --filter "label=openseat.hub=$label" --format '{{.Names}} {{.Status}}' 2>&1 | tr '\n' ' ')"
    # shellcheck disable=SC2086
    CALL_LIMIT=120 asrt podman rm -f -t 5 $names > /dev/null 2>&1
  fi
}

# Podman's events of the runtime user since the time $2, one INFO line
# each under the check $1 (at most 40).
events_since() {
  local line
  CALL_LIMIT=60 asrt podman events --stream=false --since "$2" --until "$(date +%s)" \
    --format '{{.Time}} {{.Type}} {{.Status}} {{.Name}}' 2>&1 | tail -n 40 \
    | while IFS= read -r line; do res "$1" INFO "event: $line"; done
}

# What the Hub's tests of these sections need of the host, as MOVE needs
# it: uv, a Python 3 under /usr or /opt, pasta, the runtime's socket and
# the test image. Sets HOST_PYTHON, HOST_PYTHON_VERSION and HOST_UV;
# prints why not, or nothing.
host_for_tests() {
  local why=""
  HOST_PYTHON=$(command -v python3.13 || command -v python3.12 || command -v python3 || true)
  [ -n "$HOST_PYTHON" ] && HOST_PYTHON=$(readlink -f "$HOST_PYTHON")
  HOST_UV=$(command -v uv || true)
  [ -x /usr/bin/pasta ] || why="/usr/bin/pasta is missing (package passt)"
  [ -n "$HOST_UV" ] || why="${why:+$why; }uv is not on the PATH"
  case "$HOST_PYTHON" in /usr/* | /opt/*/*/*) ;; *) why="${why:+$why; }no Python 3 under /usr or /opt (found '$HOST_PYTHON')" ;; esac
  [ -S "$SOCKDIR/podman.sock" ] || why="${why:+$why; }the runtime user's socket $SOCKDIR/podman.sock is not there"
  pm image exists "$IMAGE" || why="${why:+$why; }the test image $IMAGE is not there (the section IMAGE builds it)"
  [ -n "$HOST_PYTHON" ] && [ -z "$why" ] \
    && HOST_PYTHON_VERSION=$("$HOST_PYTHON" -c 'import platform; print(platform.python_version())')
  echo "$why"
}

# The CLI and the Hub's test programs named, built once for NEUTRAL and
# CUJ. Each executable's path is in $WORK/tests/<name>; the CLI at
# $ROOT/target/debug/openseat. Returns 1 when something was not built.
HUB_TESTS_BUILT=""
build_hub_tests() {
  [ -n "$HUB_TESTS_BUILT" ] && return "$HUB_TESTS_BUILT"
  install -d -m 0755 "$WORK/tests"
  local args=() name bin
  for name in "${NEUTRAL_FILES[@]}" e2e_images; do args+=(--test "$name"); done
  HUB_TESTS_BUILT=1
  if as_builder timeout "$BUILD_LIMIT" cargo build -q --locked -p openseat-cli \
    --manifest-path "$ROOT/Cargo.toml" > "$WORK/hub-tests-build.log" 2>&1 \
    && as_builder timeout "$BUILD_LIMIT" cargo test -q --locked -p openseat-hub "${args[@]}" --no-run \
      --message-format=json --manifest-path "$ROOT/Cargo.toml" > "$WORK/hub-tests.json" 2>> "$WORK/hub-tests-build.log"; then
    HUB_TESTS_BUILT=0
    for name in "${NEUTRAL_FILES[@]}" e2e_images; do
      bin=$(grep -o "\"executable\":\"[^\"]*/$name-[^\"]*\"" "$WORK/hub-tests.json" | tail -n 1 | cut -d'"' -f4)
      if [ -n "$bin" ] && [ -x "$bin" ]; then
        echo "$bin" > "$WORK/tests/$name"
      else
        HUB_TESTS_BUILT=1
      fi
    done
  fi
  return "$HUB_TESTS_BUILT"
}

# A configuration for the Hub's tests on the `podman` backend `pod`: the
# data directory $1, the keys directory, uv and the host's Python (which
# `check` lists), the package index's hosts, and the images given as
# further arguments, each `name=reference`, and the namespace the tests
# require of the configuration they read. Written to $2, readable by the
# Hub's group only.
write_tests_config() {
  local data=$1 config=$2 image name ref
  shift 2
  install -d -m 0700 -o "$HUB" -g "$HUB" "$data" "$KEYS"
  # The mark of a data directory the tests may empty
  # (TEST_DATA_MARKER, tests/common/mod.rs): root's, so the Hub's user
  # cannot make it elsewhere.
  install -m 0644 -o root -g root /dev/null "$data/.openseat-test-data"
  install -d -m 0755 "$WORK/bin"
  install -m 0755 "$HOST_UV" "$WORK/bin/uv"
  cat > "$config" <<EOF
[server]
hub_host = "localhost"
listen = "127.0.0.1:18100"
data_dir = "$data"
keys_dir = "$KEYS"
allow_insecure_cookies = true

[content]
mode = "subdomain"
domain = "apps.test"

$(storage_table)

[isolation]
namespace = "$TEST_NS"

[repositories]
allowed_hosts = ["pypi.org", "files.pythonhosted.org"]

[tools]
uv = "$WORK/bin/uv"

[[interpreters.python]]
version = "$HOST_PYTHON_VERSION"
path = "$HOST_PYTHON"

[[backends]]
name = "pod"
kind = "podman"
default = true
$(podman_table)
EOF
  for image in "$@"; do
    name=${image%%=*}
    ref=${image#*=}
    cat >> "$config" <<EOF

[[images]]
name = "$name"
reference = "$ref"
python = [{ version = "3.13", path = "/usr/local/bin/python3.13" }]
tools = { uv = "/opt/uv" }
EOF
  done
  chown "root:$HUB" "$config"
  chmod 0640 "$config"
}

NEUTRAL_DATA=$WORK/neutral-data
NEUTRAL_CONFIG=$WORK/neutral.toml
NEUTRAL_IMAGE=localhost/openseat-neutral:1

# What the neutral suite leaves out on this kind, with the decision row
# of each (C145(3)): one line per line a test prints, as
#
#   <whole|part>|<file>::<test>|<row>|<what the test says>
#
# `whole`: the test returns at once and is counted as left out, not run;
# `part`: the test runs and leaves out what the line names. A test is
# left out whole only when all of it needs what the image lacks (R,
# Quarto, Pandoc: C108, C145(3)) or names another kind's mechanism (C46).
# The row `-` is a line that is the test's own subject.
neutral_left_out() {
  cat <<'LIST'
part|e2e_fastapi::a_fastapi_space_lives_through_deploys_failures_changes_and_a_hub_restart|C46|`admin status` names the testing backend
part|e2e_fastapi::a_fastapi_space_lives_through_deploys_failures_changes_and_a_hub_restart|C46|a deployment names the testing backend
part|e2e_fastapi::a_fastapi_space_lives_through_deploys_failures_changes_and_a_hub_restart|C46|check names the testing backend and what it lacks
part|e2e_fastapi::a_fastapi_space_lives_through_deploys_failures_changes_and_a_hub_restart|C46|the Hub's log names the testing backend
part|e2e_fastapi::a_fastapi_space_lives_through_deploys_failures_changes_and_a_hub_restart|C46|the instance is a process that names the test's directory
part|e2e_fastapi::a_fastapi_space_lives_through_deploys_failures_changes_and_a_hub_restart|C46|the testing backend lifts its refusal of a public space
whole|e2e_fastapi::on_process_the_client_is_refused_a_public_space|C46|the testing backend refuses a public space
part|e2e_sessions::shiny_and_streamlit_serve_sessions_and_a_session_survives_a_hub_restart|C89|the environments are read in the Hub's data directory
whole|e2e_jobs::the_r_fixture_is_detected_deployed_and_its_run_is_followed_to_exit_0|C108|the R script test: R environments are refused on this kind until an R image was tried
part|e2e_jobs::a_run_longer_than_its_time_limit_is_ended_also_when_the_hub_is_stopped_during_it|C46|the run is a process that names the test's directory
whole|e2e_jobs::skip_refuses_a_second_request_and_queue_runs_it_later_with_the_version_it_asked_for|C46|a run waits for a file of the test's directory
whole|e2e_jobs::with_one_run_at_a_time_two_spaces_with_waiting_runs_take_turns|C46|a run waits for and writes files of the test's directory
whole|e2e_jobs::a_quarto_document_is_rendered_by_its_deployment_and_served|C145(3)|the Quarto document test: all of it needs Quarto, which the test image does not hold
whole|e2e_jobs::a_late_run_of_an_old_version_does_not_replace_the_output_and_rollback_serves_kept_output|C46|a run waits for a file of the test's directory
whole|e2e_jobs::a_quarto_document_with_python_is_restored_rendered_and_served|C145(3)|the Quarto test with Python: all of it needs Quarto, which the test image does not hold
whole|e2e_jobs::a_quarto_document_with_r_is_restored_rendered_and_served|C145(3)|the Quarto test with R: all of it needs Quarto, which the test image does not hold
whole|e2e_jobs::an_r_markdown_document_is_restored_rendered_and_served|C145(3)|the R Markdown test: all of it needs Pandoc, which the test image does not hold
part|e2e_jobs::hostile_output_is_refused_and_nothing_outside_the_tree_changes|C46|a run plants `setuid` with what only the testing backend allows
part|e2e_jobs::hostile_output_is_refused_and_nothing_outside_the_tree_changes|C46|a run plants `hardlink` with what only the testing backend allows
part|e2e_jobs::without_the_variables_the_document_tests_say_that_they_were_skipped|-|this check did not run: OPENSEAT_TEST_NO_SUCH_TOOL is not set. Set it to the path of the `quarto` program.
part|e2e_hub_socket::g4_g5_a_viewers_token_and_when_it_stops|C46|the test speaks on a Hub socket as the space's user
part|e2e_hub_socket::g6_g7_service_and_owner_tokens_and_the_spaces_own_state|C46|the test speaks on a Hub socket as the space's user
part|e2e_hub_socket::a_run_of_an_unapproved_version_keeps_the_owners_token_from_every_run|C46|the test speaks on a Hub socket as the space's user
part|e2e_hub_socket::an_instance_started_for_a_user_presents_its_viewers_identity_token|C46|the test speaks on a Hub socket as the space's user
whole|e2e_rebuild::a_rebuild_skips_a_program_its_starter_may_not_deploy|RS-32|the uploaded program: this kind runs none until its own piece
LIST
}

# Whether the fixed list leaves the test `<file>::<test>` out whole.
left_out_whole() {
  neutral_left_out | grep -qF "whole|$1|"
}

s_NEUTRAL() {
  sec "NEUTRAL: the neutral suite on the podman backend (piece 4.3-L, C86)"
  containers_now NEUTRAL-BEFORE
  local why
  why=$(host_for_tests)
  if [ -n "$why" ]; then
    res NEUTRAL FAIL "cannot run: $why"
    return
  fi
  host_for_tests > /dev/null
  if ! build_hub_tests; then
    res NEUTRAL FAIL "the CLI or a test program was not built: $(tail -n 5 "$WORK/hub-tests-build.log" | tr '\n' ' ')"
    return
  fi
  # The neutral suite's own image: glibc, so that its fixtures' packages
  # come as wheels (tests/images/podman-neutral.Containerfile).
  install -d -m 0755 "$WORK/neutral-image"
  install -m 0644 "$ROOT/tests/images/podman-neutral.Containerfile" "$WORK/neutral-image/Containerfile"
  if ! CALL_LIMIT=1200 pm build -q -t "$NEUTRAL_IMAGE" -f "$WORK/neutral-image/Containerfile" \
    "$WORK/neutral-image" > "$WORK/neutral-image.log" 2>&1; then
    res NEUTRAL FAIL "the neutral suite's image was not built: $(tail -n 5 "$WORK/neutral-image.log" | tr '\n' ' ')"
    return
  fi
  res NEUTRAL-IMAGE INFO "$NEUTRAL_IMAGE is $(CALL_LIMIT=60 pm image inspect -f '{{.Id}}' "$NEUTRAL_IMAGE" | cut -c1-12)"
  write_tests_config "$NEUTRAL_DATA" "$NEUTRAL_CONFIG" "default=$NEUTRAL_IMAGE"
  install -d -m 0700 -o "$HUB" -g "$HUB" "$WORK/neutral-home"
  # Where the tests put a directory of content types the Hub accepts
  # (tests/common/types_dir.rs): a name of its own, not the one of
  # scripts/host-tests.sh, made only when absent and removed only when
  # this run made it.
  local types_made=0
  if [ ! -e "$NEUTRAL_TYPES" ]; then
    install -d -m 0755 -o "$HUB" -g "$HUB" "$NEUTRAL_TYPES"
    types_made=1
  fi
  local file bin test log rc since n=0 failed=0 left=0 line row what
  local seen=$WORK/neutral-left-seen.txt
  : > "$seen"
  for file in "${NEUTRAL_FILES[@]}"; do
    bin=$(cat "$WORK/tests/$file")
    # Each test alone: a failure, a hang or a crash stops only that one.
    local tests
    tests=$(CALL_LIMIT=60 ashub "$bin" --list --format=terse 2> "$WORK/neutral-list.err" | sed -n 's/: test$//p')
    if [ -z "$tests" ]; then
      res "NEUTRAL-$file" FAIL "the program lists no test, as the Hub's user ($bin): $(head -c 300 "$WORK/neutral-list.err" | tr '\n' ' ')"
      continue
    fi
    # The names on a descriptor of their own: nothing a test starts reads
    # them from its standard input.
    while IFS= read -r test <&3; do
      n=$((n + 1))
      log=$WORK/neutral-$file-$n.log
      since=$(date +%s)
      ashub env HOME="$WORK/neutral-home" OPENSEAT_TEST_BACKEND=podman \
        OPENSEAT_HOST_CONFIG="$NEUTRAL_CONFIG" OPENSEAT_CLI_BINARY="$ROOT/target/debug/openseat" \
        timeout -k 30 "$NEUTRAL_LIMIT" "$bin" --exact "$test" --test-threads=1 --nocapture \
        > "$log" 2>&1 < /dev/null
      rc=$?
      # What the test left out, with the decision that excludes it, as
      # the fixed list writes it.
      while IFS= read -r line; do
        case $line in
          *"LEFT OUT on podman ("*)
            row=${line#*LEFT OUT on podman (}
            what=${row#*): }
            row=${row%%): *} ;;
          *"SKIPPED (names a mechanism): "*)
            row=C46
            what=${line#*SKIPPED (names a mechanism): } ;;
          *"SKIPPED: "*)
            row=-
            what=${line#*SKIPPED: } ;;
          *)
            row='?'
            what=$line ;;
        esac
        res NEUTRAL-LEFT INFO "$file::$test ($row): $what"
        echo "$file::$test|$row|$what" >> "$seen"
      done < <(grep -E 'LEFT OUT on podman|SKIPPED' "$log" | sort -u)
      if [ "$rc" = 0 ] && grep -q '1 passed' "$log" && left_out_whole "$file::$test"; then
        # Not passed: its body did not run here (C145(3)).
        left=$((left + 1))
        res "NEUTRAL-$file::$test" LEFT-OUT "$(neutral_left_out | grep -F "whole|$file::$test|" | cut -d'|' -f3- | head -n 1)"
      elif [ "$rc" = 0 ] && grep -q '1 passed' "$log"; then
        res "NEUTRAL-$file::$test" PASS "$(grep 'test result' "$log" | tail -n 1)"
      else
        failed=$((failed + 1))
        if [ "$rc" = 124 ] || [ "$rc" = 137 ]; then
          res "NEUTRAL-$file::$test" FAIL "ended by its limit of $NEUTRAL_LIMIT s (status $rc)"
        else
          res "NEUTRAL-$file::$test" FAIL "status $rc: $(panics "$(basename "$log" .log)") $(grep 'test result' "$log" | tail -n 1)"
        fi
        panic_lines "NEUTRAL-$file::$test" "$(basename "$log" .log)"
        show "$(basename "$log" .log)" 120
        containers_now "NEUTRAL-$file::$test-CONTAINERS"
        events_since "NEUTRAL-$file::$test-EVENTS" "$since"
        # The next test does not meet what this one left.
        remove_installation_containers "$NEUTRAL_DATA" "NEUTRAL-$file::$test-CLEAN"
      fi
    done 3<<< "$tests"
  done
  # What was left out is what the list says, no more and no less.
  local expected=$WORK/neutral-left-expected.txt
  neutral_left_out | cut -d'|' -f2- | sort -u > "$expected"
  sort -u -o "$seen" "$seen"
  local differs=0
  while IFS= read -r line; do
    differs=1
    res NEUTRAL-LIST FAIL "left out, and not in the fixed list: $line"
  done < <(comm -13 "$expected" "$seen")
  while IFS= read -r line; do
    differs=1
    res NEUTRAL-LIST FAIL "in the fixed list, and not left out by this run: $line"
  done < <(comm -23 "$expected" "$seen")
  if [ "$differs" = 0 ]; then
    res NEUTRAL-LIST PASS "what was left out is the fixed list: $(wc -l < "$expected") lines"
  fi
  res NEUTRAL INFO "$((n - left)) tests run ($failed failed), $left left out whole"
  remove_installation_containers "$NEUTRAL_DATA" NEUTRAL-CLEAN
  if [ "$types_made" = 1 ]; then
    rm -rf "$NEUTRAL_TYPES"
  fi
}

# The images of CUJ: built here FROM the test image, never pulled.
CUJ_REF=localhost/openseat-cuj-43l:1
CUJ_NEXT_REF=localhost/openseat-cuj-43l:next
CUJ_DATA=$WORK/cuj-data
CUJ_CONFIG=$WORK/cuj.toml

# Whether a container of the runtime user is on the image id $1; their
# names and states, one line.
on_image() { CALL_LIMIT=60 asrt podman ps -a --filter "ancestor=$1" --format '{{.Names}} {{.Status}}' 2>&1 | tr '\n' ' '; }

s_CUJ() {
  sec "CUJ: CUJ-C3 through a running Hub (piece 4.3-L, C141(5))"
  containers_now CUJ-BEFORE
  local why
  why=$(host_for_tests)
  if [ -n "$why" ]; then
    res CUJ FAIL "cannot run: $why"
    return
  fi
  host_for_tests > /dev/null
  if ! build_hub_tests; then
    res CUJ FAIL "the CLI or the test was not built: $(tail -n 5 "$WORK/hub-tests-build.log" | tr '\n' ' ')"
    return
  fi
  # Two images with two ids: only a label differs.
  install -d -m 0755 "$WORK/cuj43l"
  local n
  for n in 1 2; do
    printf 'FROM %s\nLABEL cuj43l="%s"\n' "$IMAGE" "$n" > "$WORK/cuj43l/Containerfile.$n"
  done
  CALL_LIMIT=120 pm rmi -f "$CUJ_REF" "$CUJ_NEXT_REF" > /dev/null 2>&1
  if ! CALL_LIMIT=600 pm build -q --pull=never -t "$CUJ_REF" -f "$WORK/cuj43l/Containerfile.1" "$WORK/cuj43l" > "$WORK/cuj43l-build.log" 2>&1 \
    || ! CALL_LIMIT=600 pm build -q --pull=never -t "$CUJ_NEXT_REF" -f "$WORK/cuj43l/Containerfile.2" "$WORK/cuj43l" >> "$WORK/cuj43l-build.log" 2>&1; then
    res CUJ FAIL "the two images were not built: $(tail -n 3 "$WORK/cuj43l-build.log" | tr '\n' ' ')"
    return
  fi
  local old new control=""
  old=$(pm image inspect -f '{{.Id}}' "$CUJ_REF")
  new=$(pm image inspect -f '{{.Id}}' "$CUJ_NEXT_REF")
  if [ -z "$old" ] || [ "$old" = "$new" ]; then
    res CUJ FAIL "the two images do not have two ids: '$old' and '$new'"
    return
  fi
  res CUJ-IMAGES INFO "$CUJ_REF is $old; $CUJ_NEXT_REF is $new"
  write_tests_config "$CUJ_DATA" "$CUJ_CONFIG" "cuj=$CUJ_REF"
  install -d -m 0700 -o "$HUB" -g "$HUB" "$WORK/cuj-home"
  GATES=$WORK/cuj-gates
  rm -rf "$GATES"
  install -d -m 0700 -o "$HUB" -g "$HUB" "$GATES"
  local bin since
  bin=$(cat "$WORK/tests/e2e_images")
  since=$(date +%s)
  ashub env HOME="$WORK/cuj-home" OPENSEAT_HOST_CONFIG="$CUJ_CONFIG" OPENSEAT_CUJ_GATES="$GATES" \
    OPENSEAT_CUJ_OLD_ID="$old" OPENSEAT_CUJ_NEW_ID="$new" \
    OPENSEAT_CLI_BINARY="$ROOT/target/debug/openseat" \
    timeout -k 30 "$CUJ_LIMIT" "$bin" --exact the_operator_patches_an_image_through_a_running_hub \
    --test-threads=1 --nocapture > "$WORK/cuj.log" 2>&1 < /dev/null &
  local pid=$!
  # Steps 1 and 2: the keep tag since the image was chosen (C141(1)); the
  # reference moves to the new id.
  if ! gate_wait t-deployed "$pid"; then
    res CUJ-HUB-KEEP FAIL "the test did not open the gate t-deployed: $(panics cuj)"
  elif tags_of "$old" | grep -qE "$KEEP_OWN:$old"; then
    res CUJ-HUB-KEEP PASS "right after the deployments $old has the tags $(tags_of "$old")"
  else
    res CUJ-HUB-KEEP FAIL "$old has no keep tag after the deployments chose it: its tags are $(tags_of "$old")"
  fi
  CALL_LIMIT=60 pm tag "$new" "$CUJ_REF" > "$WORK/cuj43l-move.log" 2>&1
  CALL_LIMIT=60 pm untag "$new" "$CUJ_NEXT_REF" >> "$WORK/cuj43l-move.log" 2>&1
  if [ "$(pm image inspect -f '{{.Id}}' "$CUJ_REF" 2>&1)" = "$new" ]; then
    res CUJ-HUB-MOVE PASS "$CUJ_REF now resolves to $new"
  else
    res CUJ-HUB-MOVE FAIL "the reference did not move: $(tr '\n' ' ' < "$WORK/cuj43l-move.log")"
  fi
  gate_open s-moved moved
  # Step 5 at an earlier step: with no container on the old id, the prune
  # removes nothing a version needs.
  if ! gate_wait t-idle "$pid"; then
    res CUJ-HUB-PRUNE FAIL "the test did not open the gate t-idle: $(panics cuj)"
  elif [ "$(cat "$GATES/t-idle")" != idle ]; then
    res CUJ-HUB-PRUNE FAIL "the spaces' instances did not all stop, so a prune would prove nothing: containers on $old: $(on_image "$old")"
  elif [ -n "$(on_image "$old" | tr -d ' ')" ]; then
    res CUJ-HUB-PRUNE FAIL "containers still hold $old, so a prune would prove nothing: $(on_image "$old")"
  else
    # A dangling control image: the prune must remove it, or it proves
    # nothing (as LIVE's CUJ-PRUNE).
    printf 'FROM %s\nLABEL cuj43l="control"\n' "$IMAGE" > "$WORK/cuj43l/Containerfile.3"
    control=$(CALL_LIMIT=600 pm build -q --pull=never -f "$WORK/cuj43l/Containerfile.3" "$WORK/cuj43l" 2> "$WORK/cuj43l-control.log" | tail -n 1)
    CALL_LIMIT=300 pm image prune -f > "$WORK/cuj43l-prune.log" 2>&1
    if ! CALL_LIMIT=60 pm image exists "$old"; then
      res CUJ-HUB-PRUNE FAIL "the prune removed $old, which versions need; its output: $(tr '\n' ' ' < "$WORK/cuj43l-prune.log" | cut -c1-300)"
    elif [ -z "$control" ] || CALL_LIMIT=60 pm image exists "$control"; then
      res CUJ-HUB-PRUNE FAIL "the prune did not remove a dangling control image ('$control'), so it proves nothing: $(tr '\n' ' ' < "$WORK/cuj43l-prune.log" | cut -c1-200) $(tail -n 2 "$WORK/cuj43l-control.log" | tr '\n' ' ')"
    else
      res CUJ-HUB-PRUNE PASS "no container on $old; the prune left it (tags: $(tags_of "$old")) and removed the dangling control image; it removed: $(tr '\n' ' ' < "$WORK/cuj43l-prune.log" | cut -c1-200)"
    fi
  fi
  gate_open s-pruned pruned
  # A new instance of the old version runs on the old id, which keeps its
  # tag (added again at the start, C141(1)).
  if ! gate_wait t-restarted "$pid"; then
    res CUJ-HUB-OLD-CONTAINER FAIL "the test did not open the gate t-restarted: $(panics cuj)"
  elif [ -z "$(on_image "$old" | tr -d ' ')" ]; then
    res CUJ-HUB-OLD-CONTAINER FAIL "no container runs on $old after the test started an instance of the old version ($(cat "$GATES/t-restarted"))"
  elif ! tags_of "$old" | grep -qE "$KEEP_OWN:$old"; then
    res CUJ-HUB-OLD-CONTAINER FAIL "$old has lost its keep tag: $(tags_of "$old")"
  else
    res CUJ-HUB-OLD-CONTAINER PASS "on $old: $(on_image "$old"); its tags: $(tags_of "$old")"
  fi
  gate_open s-seen seen
  # Step 4 and 5: nothing needs the old id; its keep tag is gone, and the
  # operator's prune removes it.
  # The Hub's clean-up removes the keep tag on its own time once nothing
  # needs the id: up to five minutes.
  # The wait ends only on the answer "no keep tag"; a runtime that does
  # not answer is asked again.
  local waited=0
  if gate_wait t-unneeded "$pid"; then
    while [ "$waited" -lt 300 ]; do
      has_tag "$old" "$KEEP_ANY:"
      [ $? = 1 ] && break
      sleep 5
      waited=$((waited + 5))
    done
  fi
  if [ ! -e "$GATES/t-unneeded" ]; then
    res CUJ-HUB-UNKEPT FAIL "the test did not open the gate t-unneeded: $(panics cuj)"
  else
    judge_unkept CUJ-HUB-UNKEPT "$waited s after nothing needs it,"
  fi
  if [ -n "$(on_image "$old" | tr -d ' ')" ]; then
    res CUJ-HUB-GONE FAIL "containers still hold $old: $(on_image "$old")"
  else
    CALL_LIMIT=300 pm image prune -f > "$WORK/cuj43l-prune2.log" 2>&1
    if pm image exists "$old"; then
      res CUJ-HUB-GONE FAIL "the prune left $old (tags: $(tags_of "$old")); its output: $(tr '\n' ' ' < "$WORK/cuj43l-prune2.log" | cut -c1-300)"
    elif ! pm image exists "$new"; then
      res CUJ-HUB-GONE FAIL "the prune removed the new id $new too"
    else
      res CUJ-HUB-GONE PASS "the prune removed $old and left $new"
    fi
  fi
  gate_open s-done finished
  wait "$pid"
  local rc=$? check line failed
  for check in CUJ-HUB-START CUJ-HUB-DEPLOY CUJ-HUB-NEEDED-OLD CUJ-HUB-CONTINUE CUJ-HUB-LIST-MOVED \
    CUJ-HUB-IDLE CUJ-HUB-OLD-START CUJ-HUB-REBUILD CUJ-HUB-LIST-REBUILT CUJ-HUB-UNNEEDED CUJ-HUB-AFTER; do
    line=$(grep -m1 -o "F43-CHECK|$check|.*" "$WORK/cuj.log" | cut -d'|' -f3-)
    failed=$(grep -m1 -o "F43-FAILED|$check|.*" "$WORK/cuj.log" | cut -d'|' -f3-)
    if [ -n "$line" ]; then
      res "$check" PASS "$line"
    elif [ -n "$failed" ]; then
      res "$check" FAIL "$failed"
    elif grep -q '^SKIPPED' "$WORK/cuj.log"; then
      res "$check" FAIL "the test was skipped: $(grep -m1 '^SKIPPED' "$WORK/cuj.log")"
    elif [ "$rc" = 124 ] || [ "$rc" = 137 ]; then
      res "$check" FAIL "not reached: the test was ended by its limit of $CUJ_LIMIT s"
    else
      res "$check" FAIL "not reached: $(panics cuj)"
    fi
  done
  if [ "$rc" != 0 ]; then
    panic_lines CUJ cuj
    show cuj 160
    containers_now CUJ-CONTAINERS
    events_since CUJ-EVENTS "$since"
  fi
  remove_installation_containers "$CUJ_DATA" CUJ-CLEAN
  CALL_LIMIT=120 pm rmi -f "$CUJ_REF" "$CUJ_NEXT_REF" "$old" "$new" ${control:+"$control"} > /dev/null 2>&1
}

# The Hub's tests (NEUTRAL, CUJ, MOVE) run as the Hub's user and read the
# checkout at the paths compiled into them (the fixtures, the Hub's
# binary): that user must be able to pass through the checkout's parents
# and read it. This script changes no access of the machine it runs on
# (C145(4)): where that user cannot, it says which directory stops it and
# stops. The checkout belongs where that user reaches it: on a hosted
# runner, the job opens the runner's home, which is discarded with it; on
# another host, a directory root made outside any home, mode 0755.
tree_unreachable() {
  local dir=$ROOT
  local parents=()
  while [ "$dir" != / ]; do
    dir=$(dirname "$dir")
    parents=("$dir" "${parents[@]}")
  done
  for dir in "${parents[@]}" "$ROOT"; do
    if ! sudo -u "$HUB" test -x "$dir" 2> /dev/null; then
      echo "the Hub's user ($HUB) cannot pass $dir"
      return 0
    fi
  done
  if ! sudo -u "$HUB" test -r "$ROOT/Cargo.toml"; then
    echo "the Hub's user ($HUB) cannot read $ROOT/Cargo.toml"
    return 0
  fi
  return 1
}

sections=("$@")
if [ ${#sections[@]} = 0 ]; then
  sections=(IMAGE SUITE RECORD RESTART NET DELEGATE READ ENV RUNS VOLUMES LIVE NEUTRAL CUJ MOVE)
fi
if [ -n "$ACCEPT_VERSION" ]; then
  res ACCEPT-VERSION INFO "Podman $ACCEPT_VERSION is accepted by OPENSEAT_TEST_PODMAN_ACCEPT_VERSION (accept_version in every configuration written here); it is not a tested version (4.9.x), so what this run shows holds for $ACCEPT_VERSION only"
fi
# Beside an installation (C156): said once, at the start. Its units are
# left alone, and the Hub's tests use names of the namespace only; the
# runtime user and its Podman are the host's one, shared with it.
installed=""
for unit in openseat-hub.service openseat-helper.socket openseat-helper.service; do
  if systemctl is-active --quiet "$unit" 2> /dev/null; then installed="${installed:+$installed, }$unit"; fi
done
if [ -n "$installed" ]; then
  res INSTALLED INFO "an installed Hub runs here ($installed) and is left alone: the Hub's tests (NEUTRAL, CUJ, MOVE) use the namespace $TEST_NS (units $TEST_PREFIX-*, /run/$TEST_PREFIX, /run/$TEST_PREFIX-helper); every section shares the runtime user $RT and its Podman with it, so a time bound that fails here may be the load of both"
fi
s_BUILD
s_SETUP
case " ${sections[*]} " in
  *" NEUTRAL "* | *" CUJ "* | *" MOVE "*)
    if why=$(tree_unreachable); then
      res TREE FAIL "NEUTRAL, CUJ and MOVE run the Hub's tests as the Hub's user, who must reach the checkout $ROOT, and $why. This script changes no access of the machine: put the checkout where that user can reach it (every directory above it passable by others, as a directory root made outside any home with mode 0755), then run again"
      rm -rf "$WORK"
      exit 1
    fi
    ;;
esac
for s in "${sections[@]}"; do
  case $s in BUILD | SETUP) continue ;; esac
  "s_$s"
done
rm -rf "$WORK" "$VOLUMES"
exit "$FAILED"
