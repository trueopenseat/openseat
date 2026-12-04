#!/bin/bash
# Why pam_unix cannot check a password under the unit of openseat-pam on
# this host. scripts/host-tests.sh runs it, as root, after the host tests
# of openseat-pam failed:
#
#   OPENSEAT_PAM_TEST_PASSWORD=... tests/e2e/host/pam-sandbox-probe.sh UNIT-FILE USER [SINCE]
#
# UNIT-FILE is the service file of the program (packaging/openseat-pam@.service
# or the test copy of it); USER a test account whose password is
# OPENSEAT_PAM_TEST_PASSWORD; SINCE a time journalctl understands, from
# which the journal is searched.
#
# pam_unix of Linux-PAM 1.6 and later, and of Rocky and RHEL 9 since
# pam-1.5.1-22 (CVE-2024-10041), never reads /etc/shadow itself: it runs
# its helper unix_chkpwd for every account with a shadow entry, as a
# child of the program, inside the unit. What the helper says goes to
# syslog under its own name, and often not under the unit: it has ended
# before the journal looks up its unit. So this script shows:
#
#   1. the PAM package, the helper and /etc/shadow;
#   2. the journal's lines of the helper, of any unit;
#   3. the helper and getent run as root outside any sandbox, the control;
#   4. the same in transient units with the [Service] directives of
#      UNIT-FILE: all of them, then all but one, for each one in turn.
#
# A check in a unit with all directives that fails while the control
# passes, and passes once one directive is left out, names that directive.
#
# The password goes to the helper's standard input only (printf is the
# shell's own): it is on no command line, in no file and in no output.
# The helper's exit status is a PAM result: 0 success, 7 authentication
# error (a wrong password, or an entry it could read but not match),
# 9 authentication information unavailable (no passwd or shadow entry it
# could read), 4 a system error, other values otherwise.
set -uo pipefail

unit_file=${1:?usage: pam-sandbox-probe.sh UNIT-FILE USER [SINCE]}
user=${2:?usage: pam-sandbox-probe.sh UNIT-FILE USER [SINCE]}
since=${3:-}
password=${OPENSEAT_PAM_TEST_PASSWORD:-}

say() { echo "pam-probe: $*"; }
[ "$(id -u)" = 0 ] || { say "needs root"; exit 1; }
[ -n "$password" ] || { say "OPENSEAT_PAM_TEST_PASSWORD is not set"; exit 1; }
[ -r "$unit_file" ] || { say "cannot read $unit_file"; exit 1; }

say "--- 1. PAM, its helper and /etc/shadow"
if command -v rpm >/dev/null; then
    say "packages: $(rpm -q pam glibc systemd 2>&1 | tr '\n' ' ')"
elif command -v dpkg-query >/dev/null; then
    say "packages: $(dpkg-query -W -f='${Package} ${Version}  ' libpam-modules libpam-modules-bin libc6 systemd 2>&1)"
fi
helper=
for path in /usr/sbin/unix_chkpwd /sbin/unix_chkpwd /usr/bin/unix_chkpwd; do
    if [ -x "$path" ]; then helper=$path; break; fi
done
if [ -n "$helper" ]; then
    say "helper: $(stat -c '%n %A %U:%G' "$helper")"
    if command -v getcap >/dev/null; then say "its file capabilities: $(getcap "$helper" 2>&1)"; fi
else
    say "helper: no unix_chkpwd found"
fi
say "/etc/shadow: $(stat -c '%A %U:%G' /etc/shadow)"
say "nsswitch: $(grep -E '^(passwd|shadow):' /etc/nsswitch.conf | tr -s ' \t' ' ' | tr '\n' ';')"
say "kernel: $(uname -r); SELinux: $(cat /sys/fs/selinux/enforce 2>/dev/null || echo none)"

say "--- 2. the journal's lines of the helper and of pam_unix, of any unit${since:+, since $since}"
{
    journalctl --no-pager -o short-monotonic ${since:+--since "$since"} SYSLOG_IDENTIFIER=unix_chkpwd 2>&1
    journalctl --no-pager -o short-monotonic ${since:+--since "$since"} 2>&1 |
        grep -E 'unix_chkpwd|helper binary|pam_unix|audit|SECCOMP|seccomp|apparmor' || true
} | tail -n 60

# The [Service] directives of the unit, but how it is started and where its
# input and output go: a transient unit gets those from systemd-run.
mapfile -t directives < <(awk '
    /^\[/ { section = $0; next }
    section == "[Service]" && /^[A-Za-z]+=/ && !/^(ExecStart|StandardInput|StandardOutput|StandardError)=/ { print }
' "$unit_file")
[ "${#directives[@]}" -gt 0 ] || { say "no [Service] directives in $unit_file"; exit 1; }

# Those this systemd cannot set on a transient unit are left out, and said.
usable=()
for directive in "${directives[@]}"; do
    if systemd-run --quiet --wait --collect -p "$directive" /bin/true >/dev/null 2>&1; then
        usable+=("$directive")
    else
        say "NOTE: not settable on a transient unit here, left out: $directive"
    fi
done

# check KIND DIRECTIVE...: runs one check in a transient unit with the
# directives (none: outside any unit) and prints its exit status.
check() {
    local kind=$1
    shift
    local command
    case "$kind" in
    passwd) command=(getent passwd "$user") ;;
    shadow) command=(getent shadow "$user") ;;
    helper)
        [ -n "$helper" ] || { echo "-"; return; }
        command=("$helper" "$user" nonull)
        ;;
    esac
    local args=()
    local directive
    for directive in "$@"; do args+=(-p "$directive"); done
    if [ "${outside:-0}" = 1 ]; then
        printf '%s\0' "$password" | "${command[@]}" >/dev/null 2>&1
    else
        printf '%s\0' "$password" |
            systemd-run --quiet --wait --collect --pipe "${args[@]}" -- "${command[@]}" >/dev/null 2>&1
    fi
    echo $?
}

row() { # row LABEL DIRECTIVE...
    local label=$1
    shift
    printf 'pam-probe: %-34s passwd %-3s shadow %-3s helper %s\n' "$label" \
        "$(check passwd "$@")" "$(check shadow "$@")" "$(check helper "$@")"
}

say "--- 3. outside any unit, as root (the control)"
outside=1 row "outside"
say "--- 4. in transient units (exit statuses; the helper's is a PAM result)"
outside=0 row "no directive"
all=$(outside=0 check helper "${usable[@]}")
outside=0 row "all directives" "${usable[@]}"
helped=()
for i in "${!usable[@]}"; do
    rest=("${usable[@]:0:i}" "${usable[@]:i+1}")
    key=${usable[i]%%=*}
    result=$(outside=0 check helper "${rest[@]}")
    printf 'pam-probe: %-34s helper %s\n' "all but $key" "$result"
    if [ "$all" != 0 ] && [ "$result" = 0 ]; then helped+=("${usable[i]}"); fi
done
if [ "$all" = 0 ]; then
    say "VERDICT: the helper accepts the password with all directives of the unit"
elif [ "${#helped[@]}" -gt 0 ]; then
    say "VERDICT: with all directives the helper answers $all; leaving out one of these makes it accept:"
    for directive in "${helped[@]}"; do say "  $directive"; done
else
    say "VERDICT: with all directives the helper answers $all, and leaving out no single directive makes it accept"
fi
