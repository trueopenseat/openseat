#!/bin/bash
# Runs the host tests: the tests that need a real systemd and the real
# openseat-helper. They are the only evidence that the sandbox holds, so
# they fail on a machine that cannot run them; nothing here skips silently.
#
#   scripts/host-tests.sh              in a systemd booted in private PID and
#                                      mount namespaces (containers, sandboxes)
#   scripts/host-tests.sh --on-host    on this machine's own systemd: a normally
#                                      booted TEST host (see below)
#   scripts/host-tests.sh ... NAME     only the test programs whose name
#                                      contains NAME (host_systemd, conformance, g3,
#                                      e2e, host_pam, e2e_pam), or with NAME
#                                      `neutral` the neutral suite
#   scripts/host-tests.sh ... NAME TEST  and of those only the tests whose
#                                      name contains TEST
#
# Needs root, cargo, uv, a Python 3 under /usr or /opt, and `pasta` (package
# `passt`): every instance with network access gets a network namespace
# of its own through it. The tests reach pypi.org. The Streamlit fixture
# needs Python 3.13 or newer and its test FAILS with an older one; the
# script takes `python3.13` from the PATH, or the interpreter that
# OPENSEAT_TEST_PYTHON names.
#
# The tests of a hard quota (host_systemd) also need a kernel with project
# quotas on ext4 and XFS, loop devices, and `setquota`, `mkfs.ext4` and
# `mkfs.xfs` (packages `quota`, `e2fsprogs`, `xfsprogs`). Without them those
# tests FAIL; they do not skip. A machine that can never have them leaves
# them out by name with OPENSEAT_LEAVE_OUT_TESTS.
#
# The R tests (Shiny for R and Plumber in the sandbox) also need R with
# `Rscript` beside it, the compilers R packages are built with (on Ubuntu:
# `apt-get install r-base-core r-base-dev`), and an R package repository
# that holds the versions in the fixtures' renv.lock files. When the script
# finds `R` on the PATH it lists it in the test configuration. Without R
# those tests FAIL, unless OPENSEAT_SKIP_R_TESTS=1 skips them by name.
#
# What it does:
#   1. builds the helper, the Hub, the CLI and the test programs;
#   2. (without --on-host) boots systemd in namespaces with
#      scripts/boot-systemd-ns.sh, unless one is already running;
#   3. inside: creates the system user `openseat` if the machine has none
#      (useradd --system) and the test user `ostest-hub`, writes two test
#      configurations into a new state directory, and starts two helpers,
#      a copy of the built program, as transient units: the ordinary one, and
#      one whose `tools.uv` is the hostile build step of acceptance test
#      G-3. The configurations name the namespaces `t` and `hostile`
#      (`isolation.namespace`, C156): every unit, user, directory and
#      socket of the tests is the prefix `openseat-ns-t`'s or
#      `openseat-ns-hostile`'s, and none is the installation's. The
#      helpers serve the user `ostest-hub`, which runs the tests' Hubs;
#   4. sets up openseat-pam: the test accounts (tests/e2e/host/pam-accounts.sh),
#      the PAM services openseat-test (a copy of packaging/pam.d/openseat)
#      and openseat-test-hang, a configuration in /etc/openseat-test-pam,
#      the program in /usr/local/lib/openseat-test-pam, and the packaged
#      units as openseat-test-pam.socket and openseat-test-pam@.service,
#      listening on /run/openseat-pam/test.sock;
#   5. runs the host tests of the helper and of openseat-pam as root and the
#      others as `ostest-hub`; then the neutral suite as `ostest-hub`. No Hub
#      here runs on the testing backend (`process`): with the helper's
#      socket present it refuses to start, so e2e_pam and the neutral suite
#      run on the systemd backend with the helper's configuration;
#   6. stops the helpers and the units they started, and removes what step 4
#      made;
#   7. applies packaging/openseat.tmpfiles as postinst does and checks that
#      every path of the package and of the helper has the owner and mode
#      it had before the `podman` kind (C88): the run fails, naming the path,
#      when one differs.
#
# On a normally booted host (--on-host): the script runs beside an
# installed Hub (C156). Everything of the systemd kind that it makes is of
# the namespaces `t` and `hostile`: units `openseat-ns-t-*`, the runtime
# directories /run/openseat-ns-t and /run/openseat-ns-t-netns, the helper's
# socket /run/openseat-ns-t-helper/helper.sock, the accounts
# openseat-ns-t-u<id>. It stops, resets and empties only those. The
# installed units, /run/openseat and the packaged sockets are not touched;
# before the run it records the units `openseat-*` of the default prefix
# with their InvocationID and the entries of /run/openseat, and the run
# fails if any changed. The shared names are /run/userdb (the helper's
# records are named by the prefix) and /run/openseat-pam, whose test
# socket is /run/openseat-test-pam/test.sock. The test uid ranges are
# taken outside the `isolation.uid_range` of an installed
# /etc/openseat/hub.toml. The helper runs from a copy of the built program, with the package's mode. For openseat-pam it adds host accounts named ostest-*, the
# group ostest-analysts and two files under /etc/pam.d, and removes them at
# the end; the run fails if an ostest- account remains. The accounts'
# password is made at random for each run and given to the tests in
# OPENSEAT_PAM_TEST_PASSWORD; it is never printed or written to a file.
# Each account expires by itself after tomorrow.
#
# The neutral suite (C46) is the end-to-end tests of the Hub that name no
# mechanism (e2e_fastapi, e2e_sessions, e2e_per_user, e2e_jobs,
# e2e_hub_socket, e2e_unstable_parts, e2e_variants, e2e_scheduler,
# e2e_rebuild, e2e_volumes). Here
# they run with OPENSEAT_TEST_BACKEND=systemd, one test at a time, on the
# helper's data directory: each test empties it first and deletes its
# spaces at its end. A part of a test that names a mechanism of the
# `process` backend prints `SKIPPED (names a mechanism)`.
#
# Environment:
#   OPENSEAT_HOST_WORK   where state is kept (default: target/host-tests).
#                        Each run gets a new directory below it; old ones
#                        are left for inspection and can be removed by hand.
#   OPENSEAT_NS_DIR      where the namespace's systemd.pid is kept (default:
#                        OPENSEAT_HOST_WORK). Point it at an existing
#                        namespace to reuse it.
#   OPENSEAT_TEST_PYTHON the Python interpreter the units run, where it is
#                        not the `python3.13` (or 3.12, or 3) of the PATH.
#   OPENSEAT_TEST_R_REPOSITORY   the https URL of the R package repository
#                        (default: Posit Public Package Manager). Its host is
#                        put on the test configuration's
#                        `repositories.allowed_hosts`; builds reach it through
#                        the Hub's build proxy and in no other way.
#   OPENSEAT_TEST_RENV_VERSION   the renv version that repository holds, where
#                        it is not the Hub's default.
#   OPENSEAT_SKIP_R_TESTS=1      skip the R tests, and say so.
#   OPENSEAT_TEST_CARGO  the `cargo` of a Rust toolchain a unit can see (under
#                        /usr, or in a directory of its own under /opt), listed
#                        as `interpreters.rust` of the test configuration.
#                        The tests build with it as well.
#   OPENSEAT_SKIP_RUST_TESTS=1   skip the tests of Rust builds, and say so.
#                        With OPENSEAT_TEST_CARGO, OPENSEAT_HOST_WORK must be
#                        outside the checkout (its `.cargo/config.toml` would
#                        be read by the build), and mode 0755; the script
#                        refuses a directory below any `.cargo` configuration.
#   OPENSEAT_TEST_ELIXIR, OPENSEAT_TEST_ERLANG, OPENSEAT_TEST_MIX_HOME
#                        the program `elixir`, the directory with `bin/erl`,
#                        and the `MIX_HOME` with Hex and Rebar, as
#                        scripts/install-elixir.sh prints them; each where a
#                        unit can see it, as for Rust. Listed as
#                        `interpreters.elixir` of both test configurations.
#                        The tests of a Phoenix project (e2e_systemd_elixir)
#                        reach repo.hex.pm and github.com, which are then put
#                        on `repositories.allowed_hosts`. They need a C
#                        compiler, and Node with Playwright and its Chromium
#                        (NODE_PATH, PLAYWRIGHT_BROWSERS_PATH) where the user
#                        ostest-hub can read them; OPENSEAT_SKIP_BROWSER_TESTS=1
#                        skips those in a browser. Their Hub runs
#                        /usr/lib/openseat/openseat-mix: an installed one is
#                        used, and the tests fail if it is another one than
#                        the built; else the script puts the built one there and
#                        removes it at the end.
#   OPENSEAT_TEST_ESBUILD, OPENSEAT_TEST_TAILWIND   the programs that build the
#                        assets of that project, as scripts/install-elixir.sh
#                        prints them. Listed as `elixir.tools`.
#   OPENSEAT_SKIP_ELIXIR_TESTS=1 skip the tests of Elixir builds, and say so.
#   OPENSEAT_SKIP_PHOENIX_TESTS=1 skip those of the Phoenix project alone, which
#                        need the internet, and say so.
#   OPENSEAT_LEAVE_OUT_TESTS     the whole names of tests to leave out, with
#                        spaces between them. Each is printed as LEFT OUT.
#   OPENSEAT_TEST_QUARTO         the path of the `quarto` program (1.11.9).
#   OPENSEAT_TEST_PANDOC         the path of the `pandoc` program (3.9).
#                        Each is listed as a tool of the test configuration.
#                        Without one, the tests that need it are skipped and
#                        say so.
#   SSL_CERT_FILE, UV_NATIVE_TLS, UV_SYSTEM_CERTS   given to the helper, and by
#                        it to builds, as at a site whose network inspects TLS.
#   OPENSEAT_TEST_SHADOW_MODE=1  one test of openseat-pam makes /etc/shadow mode
#                        0000 for one attempt, as on Rocky. The script puts the
#                        mode back on any exit. Set in CI only.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
# Where cargo builds: the helper and the CLI are run from there.
target=${CARGO_TARGET_DIR:-$repo/target}
work=${OPENSEAT_HOST_WORK:-$repo/target/host-tests}
ns_dir=${OPENSEAT_NS_DIR:-$work}
mode=namespace
filter=
test_filter=
inner=

while [ $# -gt 0 ]; do
  case "$1" in
    --on-host) mode=host ;;
    --inner) inner=$2; shift ;;
    -h|--help) sed -n '2,157p' "$0"; exit 0 ;;
    *) if [ -z "$filter" ]; then filter=$1; else test_filter=$1; fi ;;
  esac
  shift
done

say() { echo "host-tests: $*"; }
die() { echo "host-tests: $*" >&2; exit 1; }
# A Rust build refuses to start when a `.cargo/config.toml` or `.cargo/config`
# lies in a directory above its scratch directory, as Cargo would read it. The
# checkout has one, so with a toolchain the work directory must be outside it
# (and, as a unit's user walks to it, readable: mode 0755).
if [ -n "${OPENSEAT_TEST_CARGO:-}" ]; then
  mkdir -p "$work"
  above=$(cd "$work" && pwd -P)
  while :; do
    for name in config.toml config; do
      if [ -e "$above/.cargo/$name" ] || [ -L "$above/.cargo/$name" ]; then
        die "OPENSEAT_HOST_WORK ($work) is below $above/.cargo/$name, which Cargo would read in a Rust build and the build refuses (restore.cargo_config_above). Set OPENSEAT_HOST_WORK to a directory outside the checkout, such as /var/tmp/openseat-host-tests, mode 0755"
      fi
    done
    [ "$above" = / ] && break
    above=$(dirname "$above")
  done
fi

[ "$(id -u)" = 0 ] || die "this script needs root: it starts the root helper and switches to the user openseat"

# The package's paths and the helper's, with the owner, group and mode
# each had before the `podman` kind (stage 4, piece 4.3-E). That kind's
# set-up is a separate script and must change none of them (C88, Z1): an
# installation without a `podman` backend sees no change. If a later piece
# changes one of these paths on purpose, it changes this table and says why.
# Added since: `volumes`, for the volumes of galaxies (GX-25).
PACKAGE_PATHS='/etc/openseat root:root 755
/etc/openseat/keys openseat:openseat 700
/etc/openseat/content-types root:root 755
/var/lib/openseat openseat:openseat 700
/var/lib/openseat/bundles openseat:openseat 700
/var/lib/openseat/envs openseat:openseat 700
/var/lib/openseat/builds openseat:openseat 700
/var/lib/openseat/spaces openseat:openseat 700
/var/lib/openseat/moving openseat:openseat 700
/var/lib/openseat/logs openseat:openseat 700
/var/lib/openseat/logs/instances openseat:openseat 700
/var/lib/openseat/logs/builds openseat:openseat 700
/var/lib/openseat/logs/deployments openseat:openseat 700
/var/lib/openseat/logs/runs openseat:openseat 700
/var/lib/openseat/runs openseat:openseat 700
/var/lib/openseat/outputs openseat:openseat 700
/var/lib/openseat/volumes openseat:openseat 700
/run/openseat-helper root:openseat 750
/run/openseat-pam root:openseat 750
/run/openseat-pam/u root:root 700
/run/openseat openseat:openseat 711
/run/openseat/i openseat:openseat 711
/run/openseat/b openseat:openseat 711
/run/openseat/r openseat:openseat 711
/run/openseat-netns root:root 755
/run/userdb root:root 755'
# Made at run time on the systemd kind: the helper's probe directory, the
# Hub socket's directories. Compared when a test made them.
RUNTIME_PATHS='/run/openseat-ns-t/p root:root 711
/run/openseat-ns-t/h ostest-hub:ostest-hub 700'

# Applies the package's tmpfiles.d file as its postinst does, then compares
# every path above. Fails naming each path that differs, and on a line of
# the file that the table does not hold.
check_package_paths() {
  local bad=0 path owner mode got line
  say "the package's paths: applying packaging/openseat.tmpfiles as postinst does"
  systemd-tmpfiles --create "$repo/packaging/openseat.tmpfiles" || { say "FAILED: systemd-tmpfiles --create of the package's file"; return 1; }
  while read -r path owner mode; do
    got=$(stat -c '%U:%G %a' -- "$path" 2>/dev/null) || got=absent
    if [ "$got" != "$owner $mode" ]; then
      say "FAILED: $path is $got; before the podman kind it was $owner $mode (C88)"
      bad=1
    fi
  done <<<"$PACKAGE_PATHS"
  # Every path of the file is in the table, with the owner and mode it has there.
  while read -r line; do
    set -- $line
    case "$1" in d | D) ;; *) continue ;; esac
    if ! grep -qx -- "$2 $4:$5 ${3#0}" <<<"$PACKAGE_PATHS"; then
      say "FAILED: packaging/openseat.tmpfiles has \`$line\`, which is not in host-tests.sh's PACKAGE_PATHS: a path of the package was added or changed"
      bad=1
    fi
  done < <(grep -v '^[[:space:]]*#' "$repo/packaging/openseat.tmpfiles" | grep -v '^[[:space:]]*$')
  # The package makes nothing of the podman kind (C88).
  if grep -nE 'openseat-runtime|openseat-podman|openseat-ctr' "$repo/packaging/openseat.tmpfiles" "$repo/packaging/openseat.sysusers"; then
    say "FAILED: the package's tmpfiles.d or sysusers.d file names a path, user or group of the podman kind (C88)"
    bad=1
  fi
  [ "$bad" = 0 ] && say "the package's paths are as they were before the podman kind"
  return "$bad"
}

# The paths the helper and the Hub made at run time, in the namespace of the
# tests, compared while the test user still exists.
check_runtime_paths() {
  local bad=0 path owner mode got
  while read -r path owner mode; do
    if [ -e "$path" ]; then
      got=$(stat -c '%U:%G %a' -- "$path")
      if [ "$got" != "$owner $mode" ]; then
        say "FAILED: $path is $got; the helper and the Hub make it $owner $mode (C88)"
        bad=1
      fi
    else
      say "NOTE: $path was not made by this run; not compared"
    fi
  done <<<"$RUNTIME_PATHS"
  return "$bad"
}

# What the default prefix holds, as the installed Hub sees it (C156): its
# units with their InvocationID and the entries of /run/openseat. The run
# fails if this differs at its end. A unit that was not there is not in the
# record, and one that appears would be a difference.
default_prefix_record() {
  local units
  units=$(systemctl list-units --all --plain --no-legend --full 'openseat-[irbpn]-*' 2>/dev/null | awk '{print $1}' | sort || true)
  # shellcheck disable=SC2086
  systemctl list-timers --all --plain --no-legend 'dl-openseat-[irbpn]-*' 2>/dev/null | awk '{print $NF}' | sort || true
  systemctl show -p Id -p ActiveState -p InvocationID $units openseat-hub.service openseat-helper.socket \
    openseat-helper.service openseat-pam.socket 2>/dev/null || true
  if [ -d /run/openseat ]; then
    find /run/openseat -mindepth 1 -printf '%P %y %U:%G %m\n' 2>/dev/null | sort
  else
    echo "/run/openseat absent"
  fi
}

# ---------------------------------------------------------------------------
# Inside: systemd is the service manager here.
if [ -n "$inner" ]; then
  list=$inner
  state=$(dirname "$list")
  [ -d /run/systemd/system ] || die "systemd is not the service manager here"

  if ! id openseat >/dev/null 2>&1; then
    say "creating the system user openseat (useradd --system)"
    useradd --system --home-dir /var/lib/openseat --shell /usr/sbin/nologin openseat
  fi
  [ -x /usr/bin/pasta ] || die "/usr/bin/pasta is missing: install the package passt (apt install passt)"
  if ! grep -Eq '^passwd:.*systemd' /etc/nsswitch.conf; then
    say "WARNING: /etc/nsswitch.conf does not list systemd for passwd; units will fail with"
    say "         status 217 until libnss-systemd is installed (apt install libnss-systemd)"
  fi

  # The tests run beside an installation (C156): its units are not stopped
  # and are said so.
  for unit in openseat-helper.socket openseat-helper.service openseat-hub.service openseat-pam.socket; do
    if systemctl is-active --quiet "$unit"; then
      say "NOTE: $unit is running; it is left alone, the tests use the namespaces t and hostile"
    fi
  done
  hubuser=ostest-hub
  # The uid ranges of the tests: the default one, or the first window of the
  # same size above it that the installed configuration's `isolation.uid_range`
  # does not touch. The two tests' helpers must never give one id to two units.
  installed_range() { # key: the first and the last id of the installed setting
    sed -n 's/^[[:space:]]*'"$1"'[[:space:]]*=[[:space:]]*\[[[:space:]]*\([0-9]*\)[[:space:]]*,[[:space:]]*\([0-9]*\).*/\1 \2/p' /etc/openseat/hub.toml | head -1
  }
  inst_first=; inst_last=; volumes_first=; volumes_last=
  if [ -r /etc/openseat/hub.toml ]; then
    range=$(installed_range volume_gids)
    if [ -n "$range" ]; then read -r volumes_first volumes_last <<<"$range"; fi
    range=$(installed_range uid_range)
    if [ -n "$range" ]; then read -r inst_first inst_last <<<"$range"; else inst_first=61184; inst_last=65519; fi
  fi
  # Both ranges, 4336 ids in all, are the default ones (61184-65519) unless
  # the installed range touches them; then the first window above that is
  # free of it, from 100000 on.
  base=61184
  while [ -n "$inst_first" ] && [ "$base" -le "$inst_last" ] && [ $((base + 4335)) -ge "$inst_first" ]; do
    if [ "$base" = 61184 ]; then base=100000; else base=$((base + 10000)); fi
  done
  t_first=$base; t_last=$((base + 2815)); h_first=$((base + 2816)); h_last=$((base + 4335))
  # The groups of volumes, a hundred for each of the two: between the two
  # places above, so never one of the tests' users.
  t_volumes="99000, 99099"; h_volumes="99100, 99199"
  if [ -n "$inst_first" ] && [ "$inst_first" -le 99199 ] && [ "$inst_last" -ge 99000 ]; then
    die "the installed isolation.uid_range contains some of the ids 99000 to 99199, which the tests give to volumes; run them on a host with another range"
  fi
  if [ -n "$volumes_first" ] && [ "$volumes_first" -le 99199 ] && [ "$volumes_last" -ge 99000 ]; then
    die "the installed isolation.volume_gids contains some of the ids 99000 to 99199, which the tests give to volumes; run them on a host with another range"
  fi
  record_before=$(default_prefix_record)
  say "test user id ranges $t_first-$t_last and $h_first-$h_last${inst_first:+ (outside the installed $inst_first-$inst_last)}"

  python=${OPENSEAT_TEST_PYTHON:-$(command -v python3.13 || command -v python3.12 || command -v python3)}
  [ -x "$python" ] || die "the Python interpreter $python (OPENSEAT_TEST_PYTHON) cannot be run"
  python=$(readlink -f "$python")
  # A unit sees /usr, and the installation directory of an interpreter
  # elsewhere (for /opt/python/3.13/bin/python3, /opt/python/3.13), but
  # nothing below /home or /root.
  case "$python" in /usr/*|/opt/*/*/*) ;; *) die "the Python interpreter $python is not under /usr or in a directory of its own under /opt, where a unit can see it; name one with OPENSEAT_TEST_PYTHON";; esac
  version=$("$python" -c 'import platform; print(platform.python_version())')
  uv=$(command -v uv) || die "uv is not on the PATH"

  # R, when the machine has one. The tests decide what its absence means.
  r_config=
  r_hosts=
  # A Rust toolchain was named for the tests: its builds fetch from crates.io.
  if [ -n "${OPENSEAT_TEST_CARGO:-}" ]; then
    r_hosts=", \"index.crates.io\", \"static.crates.io\""
  fi
  renv_line=
  if r=$(command -v R); then
    case "$r" in /usr/*|/opt/*) ;; *) die "R is at $r, which is not under /usr or /opt, where a unit can see it";; esac
    [ -x "$(dirname "$r")/Rscript" ] || die "there is no Rscript beside $r"
    r_version=$("$r" --version | sed -n '1s/^R version \([0-9][0-9.]*\).*/\1/p')
    [ -n "$r_version" ] || die "cannot read the version of $r"
    r_repository=${OPENSEAT_TEST_R_REPOSITORY:-https://packagemanager.posit.co/cran/latest}
    case "$r_repository" in https://*) ;; *) die "OPENSEAT_TEST_R_REPOSITORY must be an https URL: $r_repository";; esac
    r_host=${r_repository#https://}; r_host=${r_host%%/*}
    r_hosts="$r_hosts, \"$r_host\""
    # Posit Package Manager answers some downloads with a redirect to this
    # second host; a build may reach only hosts that are listed.
    if [ "$r_host" = packagemanager.posit.co ]; then r_hosts="$r_hosts, \"rspm-sync.rstudio.com\""; fi
    codename=$(. /etc/os-release 2>/dev/null && echo "${VERSION_CODENAME:-}")
    r_config=$(printf '[[interpreters.r]]\nversion = "%s"\npath = "%s"\n' "$r_version" "$r")
    r_repository_line="r = \"$r_repository\""
    r_platform_line="r_platform = \"${codename:-noble}\""
    if [ -n "${OPENSEAT_TEST_RENV_VERSION:-}" ]; then renv_line="renv_version = \"$OPENSEAT_TEST_RENV_VERSION\""; fi
    say "R $r_version at $r; packages from $r_repository"
  else
    r_repository_line=
    r_platform_line=
    say "NOTE: there is no R on the PATH: the R tests fail, or are skipped with OPENSEAT_SKIP_R_TESTS=1"
  fi

  # A Rust toolchain, when OPENSEAT_TEST_CARGO names its `cargo`. The tests
  # of Rust builds fail, or are skipped with OPENSEAT_SKIP_RUST_TESTS=1,
  # without one.
  rust_config=
  if [ -n "${OPENSEAT_TEST_CARGO:-}" ]; then
    cargo_path=$(readlink -f "$OPENSEAT_TEST_CARGO")
    [ -x "$cargo_path" ] || die "OPENSEAT_TEST_CARGO names $cargo_path, which cannot be run"
    case "$cargo_path" in /usr/*|/opt/*/*/*) ;; *) die "the cargo at $cargo_path is not under /usr or in a directory of its own under /opt, where a unit can see it";; esac
    rust_version=$("$cargo_path" --version | awk '{ print $2 }')
    [ -n "$rust_version" ] || die "cannot read the version of $cargo_path"
    rust_config=$(printf '[[interpreters.rust]]\nversion = "%s"\npath = "%s"\n' "$rust_version" "$cargo_path")
    say "Rust $rust_version at $cargo_path"
  else
    say "NOTE: OPENSEAT_TEST_CARGO is not set: the tests of Rust builds fail, or are skipped with OPENSEAT_SKIP_RUST_TESTS=1"
  fi

  # An Elixir, when OPENSEAT_TEST_ELIXIR names one: as Rust's.
  elixir_config=
  if [ -n "${OPENSEAT_TEST_ELIXIR:-}" ]; then
    [ -n "${OPENSEAT_TEST_ERLANG:-}" ] && [ -n "${OPENSEAT_TEST_MIX_HOME:-}" ] \
      || die "OPENSEAT_TEST_ELIXIR is set; set OPENSEAT_TEST_ERLANG and OPENSEAT_TEST_MIX_HOME too"
    elixir_path=$(readlink -f "$OPENSEAT_TEST_ELIXIR")
    erlang_path=$(readlink -f "$OPENSEAT_TEST_ERLANG")
    mix_home=$(readlink -f "$OPENSEAT_TEST_MIX_HOME")
    [ -x "$elixir_path" ] || die "OPENSEAT_TEST_ELIXIR names $OPENSEAT_TEST_ELIXIR, which cannot be run"
    [ -x "$erlang_path/bin/erl" ] || die "OPENSEAT_TEST_ERLANG names $OPENSEAT_TEST_ERLANG, which has no bin/erl"
    [ -d "$mix_home/archives" ] || die "OPENSEAT_TEST_MIX_HOME names $OPENSEAT_TEST_MIX_HOME, which has no archives"
    for place in "$elixir_path" "$erlang_path" "$mix_home"; do
      case "$place" in /usr/*|/opt/*/*) ;; *) die "$place is not under /usr or in a directory of its own under /opt, where a unit can see it";; esac
    done
    elixir_version=$(env -i PATH="$erlang_path/bin:/usr/bin:/bin" LANG=C.UTF-8 "$elixir_path" --short-version)
    [ -n "$elixir_version" ] || die "cannot read the version of $elixir_path"
    elixir_config=$(printf '[[interpreters.elixir]]\nversion = "%s"\npath = "%s"\nerlang = "%s"\nmix_home = "%s"\n' \
      "$elixir_version" "$elixir_path" "$erlang_path" "$mix_home")
    say "Elixir $elixir_version at $elixir_path"
    r_hosts="$r_hosts, \"repo.hex.pm\", \"github.com\""
    # Each is named `tool-1.2.3`. It is not asked: `tailwindcss --version` is a
    # build that does not end.
    for tool in esbuild tailwind; do
      variable=OPENSEAT_TEST_${tool^^}
      program=${!variable:-}
      if [ -z "$program" ]; then
        say "NOTE: $variable is not set: the tests of a Phoenix project fail, or are skipped with OPENSEAT_SKIP_PHOENIX_TESTS=1"
        continue
      fi
      program=$(readlink -f "$program")
      [ -x "$program" ] || die "$variable names $program, which cannot be run"
      case "$program" in /usr/*|/opt/*/*) ;; *) die "$program is not under /usr or in a directory of its own under /opt, where a unit can see it";; esac
      [[ "$program" =~ -([0-9]+\.[0-9]+\.[0-9]+)$ ]] || die "the name of $program does not end with its version"
      elixir_config+=$(printf '\n\n[[elixir.tools]]\nname = "%s"\nversion = "%s"\npath = "%s"' "$tool" "${BASH_REMATCH[1]}" "$program")
      say "$tool ${BASH_REMATCH[1]} at $program"
    done
  else
    say "NOTE: OPENSEAT_TEST_ELIXIR is not set: the tests of Elixir builds fail, or are skipped with OPENSEAT_SKIP_ELIXIR_TESTS=1"
  fi

  # Quarto and pandoc, when the variables name them. The tests that
  # render documents are skipped, and say so, without them.
  tools_config=
  tool() { # name, variable
    local program=${!2:-}
    [ -n "$program" ] || { say "NOTE: $2 is not set: the tests that need $1 are skipped"; return 0; }
    [ -x "$program" ] || die "$2 names $program, which cannot be run"
    program=$(readlink -f "$program")
    local tool_version
    tool_version=$("$program" --version | awk 'NR == 1 { print $NF }')
    [ -n "$tool_version" ] || die "cannot read the version of $program"
    tools_config+=$(printf '\n[[tools.installed]]\nname = "%s"\nversion = "%s"\npath = "%s"\n' "$1" "$tool_version" "$(dirname "$program")")
    say "$1 $tool_version at $program"
  }
  tool quarto OPENSEAT_TEST_QUARTO
  tool pandoc OPENSEAT_TEST_PANDOC

  # openseat-pam: the test units, the program, its configuration, the PAM
  # services and the accounts.
  pam_conf=/etc/openseat-test-pam
  pam_bin=/usr/local/lib/openseat-test-pam
  stop_pam() {
    systemctl stop openseat-test-pam.socket 2>/dev/null || true
    systemctl stop 'openseat-test-pam@*.service' 2>/dev/null || true
    rm -f /run/systemd/system/openseat-test-pam.socket /run/systemd/system/openseat-test-pam@.service
    systemctl daemon-reload 2>/dev/null || true
    rm -rf "$pam_conf" "$pam_bin"
    rm -f /etc/pam.d/openseat-test /etc/pam.d/openseat-test-hang
    if ! "$repo/tests/e2e/host/pam-accounts.sh" remove; then
      say "ERROR: test accounts ostest-* remain on this machine"
      pam_left=1
    fi
  }
  pam_left=0
  # pam-accounts.sh adds and deletes host accounts only when asked so.
  export OPENSEAT_PAM_TEST_ACCOUNTS=create-and-remove
  # The test accounts' password, new for each run. Never printed.
  OPENSEAT_PAM_TEST_PASSWORD="Os-$(head -c 24 /dev/urandom | base64 | tr -d '/+=\n')-1"
  export OPENSEAT_PAM_TEST_PASSWORD
  # The mode of /etc/shadow, which one test changes for one attempt.
  shadow_mode=$(stat -c %a /etc/shadow)
  # Both are put back on any exit, also when a step below fails.
  # The directory of the member's lock is removed with them.
  # So are `openseat-mix` and the shim in the package's place, when the script
  # put them there, and the token of the test registry.
  placed_mix=
  placed_shim=
  remove_placed() {
    rm -rf /run/openseat-test-token
    for program in "$placed_mix" "$placed_shim"; do
      [ -n "$program" ] || continue
      rm -f "$program"
      rmdir "$(dirname "$program")" 2>/dev/null || true
    done
  }
  trap 'chmod "$shadow_mode" /etc/shadow; stop_all; rm -rf /run/openseat-test-lock /run/openseat-test-pam; remove_placed' EXIT

  # Stops and resets only the units of the namespaces `t` and `hostile`
  # (`openseat-ns-*`), never the default prefix's. The helpers stop before
  # the test user is removed.
  stop_all() {
    systemctl stop openseat-test-helper.service openseat-test-hostile-helper.service 2>/dev/null || true
    for ns in t hostile; do
      systemctl stop "openseat-ns-$ns-i-*.service" "openseat-ns-$ns-b-*.service" "openseat-ns-$ns-p-*.service" \
        "openseat-ns-$ns-r-*.service" 2>/dev/null || true
      # The network units of instances; each removes its namespace as it stops.
      systemctl stop "openseat-ns-$ns-n-*.service" 2>/dev/null || true
      systemctl stop "dl-openseat-ns-$ns-*.timer" 2>/dev/null || true
      systemctl reset-failed "openseat-ns-$ns-*" "dl-openseat-ns-$ns-*" 2>/dev/null || true
    done
    # The accounts the helpers of the two namespaces left in /run/userdb,
    # records and links by id that point at them; no other.
    local l
    for l in /run/userdb/*; do
      if [ -L "$l" ]; then
        case "$(readlink "$l")" in openseat-ns-t-[uv]*|openseat-ns-hostile-[uv]*) rm -f "$l" ;; esac
      fi
    done
    rm -f /run/userdb/openseat-ns-t-[uv]* /run/userdb/openseat-ns-hostile-[uv]*
    stop_pam
  }
  stop_all
  # The accounts of the PAM tests first: `create` removes every `ostest-`
  # account that an earlier run left, so the test user is made after it.
  "$repo/tests/e2e/host/pam-accounts.sh" create
  say "creating the test user $hubuser, who runs the tests' Hubs"
  useradd --system --no-create-home --shell /usr/sbin/nologin "$hubuser"
  install -d -m 0755 "$state" "$state/bin"
  install -m 0755 "$uv" "$state/bin/uv"
  install -m 0755 "$repo/tests/fixtures/hostile/build/build-step.py" "$state/bin/hostile-build-step"
  for data in data hostile-data; do
    install -d -o $hubuser -g $hubuser -m 0700 "$state/$data"
    for d in bundles envs builds spaces moving runs logs logs/instances logs/builds logs/deployments logs/runs; do
      install -d -o $hubuser -g $hubuser -m 0700 "$state/$data/$d"
    done
  done
  install -d -o $hubuser -g $hubuser -m 0700 "$state/keys" "$state/home"

  config() { # file data-dir uv first-id last-id namespace volume-gids
    cat > "$1" <<TOML
# Written by scripts/host-tests.sh for one test run. Not for an installation.
[server]
hub_host = "localhost"
listen = "127.0.0.1:18080"
data_dir = "$2"
keys_dir = "$state/keys"
allow_insecure_cookies = true

[content]
mode = "subdomain"
domain = "apps.test"

[isolation]
uid_range = [$4, $5]
volume_gids = [$7]
namespace = "$6"

[limits]
cpu = 4
memory = "4GiB"
pids = 512
# The helper checks every run's output against these, whatever the Hub
# of a test says. The test of output limits in e2e_jobs reads them and
# plants an output beyond them; every other output fits well within.
output_size = "16MiB"
output_files = 500

# The R fixtures' packages are compiled where the repository has no
# pre-built ones, which takes minutes.
[builds]
cpu = 2
memory = "4GiB"
timeout = "30m"

# A test writes more than this, and is stopped by the helper's watch.
[builds.elixir]
disk = "1GiB"

[[interpreters.python]]
version = "$version"
path = "$python"

$r_config

$rust_config

$elixir_config

[repositories]
allowed_hosts = ["pypi.org", "files.pythonhosted.org"$r_hosts]
$r_repository_line
$r_platform_line

[tools]
uv = "$3"
$renv_line
$tools_config

[[backends]]
name = "systemd"
kind = "systemd"
default = true
TOML
    chown root:$hubuser "$1"; chmod 0640 "$1"
  }
  # Two helpers must never give the same user id to two units.
  config "$state/hub.toml" "$state/data" "$state/bin/uv" "$t_first" "$t_last" t "$t_volumes"
  config "$state/hostile-build.toml" "$state/hostile-data" "$state/bin/hostile-build-step" "$h_first" "$h_last" hostile "$h_volumes"
  # A private registry of crates, for a test of Rust builds on the second
  # helper, which reads the token. The test gives the builds the address, and
  # serves it. The token is new for each run, and never printed.
  rm -rf /run/openseat-test-token
  install -d -o root -g root -m 0700 /run/openseat-test-token
  OPENSEAT_HOST_REGISTRY_TOKEN="tk-$(head -c 24 /dev/urandom | base64 | tr -d '/+=\n')"
  export OPENSEAT_HOST_REGISTRY_TOKEN
  (umask 077; printf '%s\n' "$OPENSEAT_HOST_REGISTRY_TOKEN" > /run/openseat-test-token/corp)
  cat >> "$state/hostile-build.toml" <<TOML

[[repositories.cargo_registries]]
name = "corp"
index = "sparse+https://localhost/corp/"
token_file = "/run/openseat-test-token/corp"
TOML

  # What an earlier run left in the runtime directories.
  for dir in /run/openseat-ns-t /run/openseat-ns-hostile /run/openseat-ns-t-helper /run/openseat-ns-hostile-helper \
      /run/openseat-ns-t-netns /run/openseat-ns-hostile-netns /run/openseat-test-pam; do
    if [ -d "$dir" ]; then find "$dir" -mindepth 1 -delete 2>/dev/null || true; fi
  done
  install -d -o $hubuser -g $hubuser -m 0711 /run/openseat-ns-t /run/openseat-ns-t/i /run/openseat-ns-hostile /run/openseat-ns-hostile/i
  install -d -o root -g $hubuser -m 0750 /run/openseat-ns-t-helper /run/openseat-ns-hostile-helper
  install -d -o root -g $hubuser -m 0750 /run/openseat-test-pam
  # A directory of operator content types for the test that installs one.
  # The Hub refuses such a directory below one that other users may write,
  # so it cannot be under /tmp or in the checkout of another user.
  rm -rf /run/openseat-test-types
  install -d -o $hubuser -g $hubuser -m 0755 /run/openseat-test-types
  # The directory of the member's lock of the tests' Hubs (C93): in memory,
  # as `openseat-hub check` requires of a runtime directory, and not
  # /run/openseat-ns-t itself, where the tests make and lock nothing. The tests
  # name it with `node.runtime_dir`.
  rm -rf /run/openseat-test-lock
  install -d -o $hubuser -g $hubuser -m 0700 /run/openseat-test-lock

  # As the package installs it: root's, and readable by root alone. The
  # helper starts no unit with a volume of a hard quota from a program that
  # others may read.
  helper=$state/bin/openseat-helper
  install -o root -g root -m 0711 "$target/debug/openseat-helper" "$helper"
  # The program of the fetch of an Elixir build: a unit runs the one beside
  # the helper.
  install -o root -g root -m 0755 "$target/debug/openseat-mix" "$state/bin/openseat-mix"
  # The Hub of e2e_systemd_elixir is the program itself, which looks for it
  # where the package installs it. An installation's own is not touched.
  installed_mix=/usr/lib/openseat/openseat-mix
  if [ -e "$installed_mix" ]; then
    if cmp -s "$target/debug/openseat-mix" "$installed_mix"; then
      say "NOTE: $installed_mix is there already, the same as the built one"
    else
      say "WARNING: $installed_mix is NOT the openseat-mix that was built from this checkout."
      say "WARNING: it is an installation's and is left as it is. The tests of a Phoenix project"
      say "WARNING: (e2e_systemd_elixir) FAIL with it: run them on a host without that package."
    fi
  elif [ -n "$elixir_config" ]; then
    placed_mix=$installed_mix
    install -D -o root -g root -m 0755 "$target/debug/openseat-mix" "$installed_mix"
  fi
  # Cargo runs the shim from the package's place to read the token of a
  # registry. An installation's own is used, and not touched.
  installed_shim=/usr/lib/openseat/shim
  if [ -e "$installed_shim" ]; then
    say "NOTE: $installed_shim is there already, and the builds of the tests run it"
  elif [ -n "$rust_config" ]; then
    placed_shim=$installed_shim
    install -D -o root -g root -m 0755 "$target/debug/shim" "$installed_shim"
  fi
  # What an operator behind a TLS-inspecting network sets on the helper's unit.
  pass=()
  for name in SSL_CERT_FILE UV_NATIVE_TLS UV_SYSTEM_CERTS; do
    if [ -n "${!name:-}" ]; then pass+=("--setenv=$name=${!name}"); fi
  done
  # OPENSEAT_TEST_HELPER_MARKER: a variable of the second helper's own, which
  # no build may see.
  # The certificates that the builds of the second helper trust. The tests of
  # Elixir builds add the authority of their package repository to the file.
  ca_file=$state/ca.pem
  ca_from=
  for file in "${SSL_CERT_FILE:-}" /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt; do
    if [ -n "$file" ] && [ -r "$file" ]; then ca_from=$file; break; fi
  done
  ca_env=()
  if [ -n "$ca_from" ]; then
    install -o $hubuser -g $hubuser -m 0644 "$ca_from" "$ca_file"
    ca_env=("--setenv=SSL_CERT_FILE=$ca_file")
  elif [ -n "${OPENSEAT_TEST_ELIXIR:-}" ]; then
    die "there is no file of trusted certificates; name one with SSL_CERT_FILE"
  fi
  systemd-run --quiet --unit=openseat-test-helper --collect "${pass[@]}" \
    -p StandardOutput="append:$state/helper.log" -p StandardError="append:$state/helper.log" \
    "$helper" --config "$state/hub.toml" --hub-user "$hubuser" --socket /run/openseat-ns-t-helper/helper.sock
  systemd-run --quiet --unit=openseat-test-hostile-helper --collect "${pass[@]}" \
    "${ca_env[@]}" --setenv=OPENSEAT_TEST_HELPER_MARKER=set \
    -p StandardOutput="append:$state/hostile-helper.log" -p StandardError="append:$state/hostile-helper.log" \
    "$helper" --config "$state/hostile-build.toml" --hub-user "$hubuser" --socket /run/openseat-ns-hostile-helper/helper.sock
  for socket in /run/openseat-ns-t-helper/helper.sock /run/openseat-ns-hostile-helper/helper.sock; do
    for _ in $(seq 50); do [ -S "$socket" ] && break; sleep 0.1; done
    [ -S "$socket" ] || { tail -n 5 "$state"/*helper.log; stop_all; die "the helper did not start"; }
  done

  say "setting up openseat-pam: PAM services, units"
  install -m 0644 "$repo/packaging/pam.d/openseat" /etc/pam.d/openseat-test
  install -m 0644 "$repo/tests/e2e/host/pam.d/openseat-test-hang" /etc/pam.d/openseat-test-hang
  # Not under the checkout: the unit has ProtectHome=yes, and the checkout
  # may be under /home. Root's, as the program requires.
  install -d -o root -g root -m 0755 "$pam_conf" "$pam_bin"
  install -o root -g root -m 0755 "$target/debug/openseat-pam" "$pam_bin/openseat-pam"
  printf '# Written by scripts/host-tests.sh for one test run.\nservice = "openseat-test"\nhub_user = "%s"\nallowed_groups = ["ostest-analysts"]\n' "$hubuser" \
    > "$pam_conf/pam.toml"
  chown root:root "$pam_conf/pam.toml"; chmod 0644 "$pam_conf/pam.toml"
  install -d -o root -g openseat -m 0750 /run/openseat-pam
  install -d -o root -g root -m 0700 /run/openseat-pam/u
  sed -e 's|^ListenStream=/run/openseat-pam/pam.sock$|ListenStream=/run/openseat-test-pam/test.sock|' \
    -e "s|^SocketUser=openseat\$|SocketUser=$hubuser|" -e "s|^SocketGroup=openseat\$|SocketGroup=$hubuser|" \
    "$repo/packaging/openseat-pam.socket" > /run/systemd/system/openseat-test-pam.socket
  sed -e "s|^ExecStart=/usr/lib/openseat/openseat-pam --config /etc/openseat/pam.toml\$|ExecStart=$pam_bin/openseat-pam --config $pam_conf/pam.toml|" \
    "$repo/packaging/openseat-pam@.service" > /run/systemd/system/openseat-test-pam@.service
  grep -q '^ListenStream=/run/openseat-test-pam/test.sock$' /run/systemd/system/openseat-test-pam.socket \
    || die "the socket path of openseat-pam.socket was not rewritten"
  grep -q "^ExecStart=$pam_bin/openseat-pam " /run/systemd/system/openseat-test-pam@.service \
    || die "the program's path in openseat-pam@.service was not rewritten"
  systemctl daemon-reload
  systemctl start openseat-test-pam.socket
  export OPENSEAT_PAM_HOST_SOCKET=/run/openseat-test-pam/test.sock
  export OPENSEAT_PAM_HOST_HUB_USER=$hubuser
  export OPENSEAT_PAM_HOST_CONFIG="$pam_conf/pam.toml"
  export OPENSEAT_PAM_HOST_UNIT=openseat-test-pam

  # Those at the top of systemd's tree. The list of system.slice lacks `cpu`
  # until a unit there has a limit for it.
  controllers=$(cat /sys/fs/cgroup/cgroup.controllers)
  say "systemd $(systemctl --version | head -1 | cut -d' ' -f2), control-group controllers for units: ${controllers:-none}"
  for needed in memory pids cpu; do
    case " $controllers " in *" $needed "*) ;; *)
      say "NOTE: no \`$needed\` controller here: resource limits CANNOT be verified on this machine."
      say "      The tests that need it print that they did not verify it; they do not pass it." ;;
    esac
  done

  export OPENSEAT_HOST_CONFIG="$state/hub.toml"
  export OPENSEAT_HOST_HOSTILE_CONFIG="$state/hostile-build.toml"
  export OPENSEAT_HOST_CA_FILE="$ca_file"
  export OPENSEAT_CLI_BINARY="$target/debug/openseat"
  unset OPENSEAT_SKIP_HOST_TESTS
  # The tests that this machine can never run, each by its whole name.
  leave_out=()
  for name in ${OPENSEAT_LEAVE_OUT_TESTS:-}; do
    [[ "$name" =~ ^[a-z0-9_]{20,}$ ]] || die "OPENSEAT_LEAVE_OUT_TESTS holds $name; give the whole names of tests"
    say "LEFT OUT by name: $name"
    leave_out+=(--skip "$name")
  done

  failed=0; ran=0
  while read -r who suite binary; do
    name=$(basename "$binary")
    if [ -n "$filter" ] && [[ "$name" != *"$filter"* ]] && [ "$filter" != "$suite" ]; then continue; fi
    ran=$((ran + 1))
    # The neutral suite runs on the systemd backend, and so do e2e_pam and
    # e2e_systemd_elixir: with the helper's socket present a Hub on the
    # testing backend refuses to start. The other host tests name theirs.
    backend=
    if [ "$suite" = neutral ]; then backend=systemd; fi
    case "$name" in e2e_pam-*|e2e_systemd_elixir-*) backend=systemd ;; esac
    say "running $name as $who${backend:+ on the backend $backend}"
    since=$(date '+%Y-%m-%d %H:%M:%S')
    if [ "$who" = root ]; then
      if ! "$binary" --test-threads=1 --nocapture "${leave_out[@]}" ${test_filter:+"$test_filter"}; then
        failed=$((failed + 1))
        # What openseat-pam and PAM's modules said: the program's reasons
        # and PAM's result codes, never a password.
        case "$name" in host_pam-*)
          say "the journal of openseat-test-pam@*.service, the last 200 lines:"
          journalctl --no-pager -o cat -n 200 -u 'openseat-test-pam@*' || true
          # Where pam_unix cannot check the password under the unit: its
          # helper inside and outside the unit's sandbox, directive by
          # directive. Prints no password.
          say "pam_unix and its helper under the unit's sandbox:"
          "$repo/tests/e2e/host/pam-sandbox-probe.sh" /run/systemd/system/openseat-test-pam@.service \
            ostest-member "$since" || true ;;
        esac
      fi
    else
      # /tmp of the tests is the namespace's; HOME is in the state directory.
      # setpriv keeps the environment: the tests of e2e_pam read the
      # accounts' password from OPENSEAT_PAM_TEST_PASSWORD, and fail if it
      # is missing.
      setpriv --reuid=$hubuser --regid=$hubuser --init-groups \
        env HOME="$state/home" ${backend:+OPENSEAT_TEST_BACKEND=$backend} \
        "$binary" --test-threads=1 --nocapture "${leave_out[@]}" ${test_filter:+"$test_filter"} || failed=$((failed + 1))
    fi
  done < "$list"
  check_runtime_paths || failed=$((failed + 1))
  stop_all
  # The installation's names must be as they were before the run (C156).
  record_after=$(default_prefix_record)
  if [ "$record_before" = "$record_after" ]; then
    say "the default prefix's units and /run/openseat are as they were before the run"
  else
    say "FAILED: the default prefix's units or /run/openseat changed during the run:"
    diff <(echo "$record_before") <(echo "$record_after") || true
    say "NOTE: a live installation's own activity (an instance started or stopped meanwhile) can cause a difference too"
    failed=$((failed + 1))
  fi
  check_package_paths || failed=$((failed + 1))
  say "$ran test programs run, $failed failed; state and logs are in $state"
  [ "$pam_left" = 0 ] || die "the test accounts ostest-* could not all be removed; remove them by hand"
  [ "$failed" = 0 ] && [ "$ran" -gt 0 ]
  exit
fi

# ---------------------------------------------------------------------------
# Outside: build, find or boot a systemd, go inside.
cd "$repo"
say "building"
cargo build -q -p openseat-helper -p openseat-hub -p openseat-cli -p openseat-pam -p openseat-mix \
  -p openseat-shim
state=$work/run-$(date +%Y%m%d-%H%M%S)-$$
mkdir -p "$state"
chmod 0755 "$work" "$state"
list=$state/tests.list
: > "$list"
programs() { # user, suite (host or neutral), then cargo test arguments
  local who=$1 suite=$2; shift 2
  cargo test -q --no-run --message-format=json "$@" 2>"$state/build.err" \
    | python3 -c '
import json, sys
for line in sys.stdin:
    try: m = json.loads(line)
    except ValueError: continue
    if m.get("reason") == "compiler-artifact" and m.get("profile", {}).get("test") and m.get("executable"):
        print(sys.argv[1], sys.argv[2], m["executable"])' "$who" "$suite" >> "$list"
}
# The neutral suite last: its tests empty the helper's data directory.
programs root host -p openseat-helper --test host_systemd \
  && programs root host -p openseat-pam --test host_pam \
  && programs openseat host -p openseat-exec --test systemd_conformance --test g3_isolation --test host_rust --test host_elixir \
  && programs openseat host -p openseat-hub --test e2e_systemd --test e2e_systemd_rust --test e2e_systemd_elixir \
  && programs openseat host -p openseat-hub --test e2e_pam \
  && programs openseat neutral -p openseat-hub --test e2e_fastapi --test e2e_sessions \
       --test e2e_per_user --test e2e_jobs --test e2e_hub_socket --test e2e_unstable_parts \
       --test e2e_variants --test e2e_scheduler --test e2e_rebuild \
       --test e2e_volumes \
  || { cat "$state/build.err" >&2; die "a test program did not build"; }
[ "$(wc -l < "$list")" = 20 ] || die "expected twenty test programs, built: $(cat "$list")"

if [ "$mode" = host ]; then
  [ -d /run/systemd/system ] || die "--on-host needs systemd as this machine's service manager"
  exec "$repo/scripts/host-tests.sh" --inner "$list" ${filter:+"$filter"} ${test_filter:+"$test_filter"}
fi

pid=
if [ -s "$ns_dir/systemd.pid" ]; then
  pid=$(cat "$ns_dir/systemd.pid")
  # Any answer will do: a systemd with a failed unit says "degraded".
  if ! nsenter -t "$pid" -m -p systemctl show --property=Version >/dev/null 2>&1; then pid=; fi
fi
if [ -z "$pid" ]; then
  say "booting systemd in private PID and mount namespaces"
  OPENSEAT_NS_DIR="$ns_dir" "$repo/scripts/boot-systemd-ns.sh" start
  pid=$(cat "$ns_dir/systemd.pid")
else
  say "using the systemd already running in namespaces (PID $pid)"
fi
exec nsenter -t "$pid" -m -p "$repo/scripts/host-tests.sh" --inner "$list" ${filter:+"$filter"} ${test_filter:+"$test_filter"}
