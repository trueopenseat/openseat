#!/bin/sh
# The host accounts of the host tests of openseat-pam (tests/host_pam.rs
# of crates/openseat-pam). scripts/host-tests.sh runs it, as root, on a
# TEST host only:
#
#   OPENSEAT_PAM_TEST_ACCOUNTS=create-and-remove \
#   OPENSEAT_PAM_TEST_PASSWORD=... tests/e2e/host/pam-accounts.sh create
#   OPENSEAT_PAM_TEST_ACCOUNTS=create-and-remove tests/e2e/host/pam-accounts.sh remove
#
# It refuses to run without OPENSEAT_PAM_TEST_ACCOUNTS=create-and-remove:
# it adds and deletes host accounts.
#
# Every account has the password in OPENSEAT_PAM_TEST_PASSWORD, which
# scripts/host-tests.sh makes at random for each run; it is never printed
# or written to a file. ostest-empty has none. Every account but
# ostest-expired expires by itself after tomorrow (chage -E), so that one
# an interrupted run leaves cannot be used for long. Every account but
# ostest-outsider is in the group ostest-analysts, so that each is refused
# for its own reason only:
#
#   ostest-member          admitted
#   ostest-outsider        not in ostest-analysts
#   ostest-locked          passwd -l
#   ostest-usermod-locked  usermod -L
#   ostest-expired         chage -E 0 (the account expired)
#   ostest-must-change     chage -d 0 (the password must be changed)
#   ostest-empty           no password
#   ostest-nologin         shell nologin
#   ostest-system          an id below 1000 (990, or the next free one below)
#   ostest-high            id 60001 (or the next free one), systemd-homed's range
#   ostest-directory       id 200000 (or the next free one), above the default max_uid
#
# `create` removes what an earlier run left first. No home directory is
# made. `remove` deletes every account and group whose name begins
# `ostest-`, and fails if one remains.
set -eu

GROUP=ostest-analysts
USERS="ostest-member ostest-outsider ostest-locked ostest-usermod-locked ostest-expired
ostest-must-change ostest-empty ostest-nologin ostest-system ostest-high ostest-directory"

die() {
    echo "pam-accounts: $*" >&2
    exit 1
}
[ "${OPENSEAT_PAM_TEST_ACCOUNTS:-}" = create-and-remove ] ||
    die "this script adds and deletes host accounts; set OPENSEAT_PAM_TEST_ACCOUNTS=create-and-remove on a TEST host to run it"
[ "$(id -u)" = 0 ] || die "this script needs root"

# The names of the accounts, or groups, whose names begin ostest-.
leftover() {
    getent "$1" | cut -d: -f1 | grep '^ostest-' || true
}

remove() {
    for user in $USERS $(leftover passwd); do
        if id "$user" >/dev/null 2>&1; then userdel "$user" >/dev/null 2>&1 || true; fi
    done
    for group in $USERS $GROUP $(leftover group); do
        if getent group "$group" >/dev/null 2>&1; then groupdel "$group" >/dev/null 2>&1 || true; fi
    done
    users=$(leftover passwd)
    groups=$(leftover group)
    if [ -n "$users$groups" ]; then
        die "FAILED to remove test accounts or groups; remove them by hand:" $users $groups
    fi
}

# free_id FROM [up]: the first id from FROM downwards (or upwards) that
# neither an account nor a group has.
free_id() {
    id=$1
    while getent passwd "$id" >/dev/null 2>&1 || getent group "$id" >/dev/null 2>&1; do
        if [ "${2:-down}" = up ]; then id=$((id + 1)); else id=$((id - 1)); fi
    done
    echo "$id"
}

# make NAME [ID] [SHELL]
make() {
    name=$1
    uid=${2:-}
    shell=${3:-/bin/bash}
    if [ -n "$uid" ]; then
        # An id outside login.defs' range, given explicitly; its own group
        # gets the same id, which free_id checked.
        groupadd -g "$uid" "$name"
        useradd -M -d /nonexistent -s "$shell" -u "$uid" -g "$uid" "$name"
    else
        useradd -M -d /nonexistent -s "$shell" -U "$name"
    fi
    # printf is the shell's own: the password is on no command line.
    printf '%s:%s\n' "$name" "$OPENSEAT_PAM_TEST_PASSWORD" | chpasswd
    # chpasswd goes through PAM on some systems (Rocky): the account must
    # now have a hash, not the "!!" of useradd. Only its scheme is said.
    hash=$(getent shadow "$name" | cut -d: -f2)
    case "$hash" in
    '$'*) ;;
    *) die "chpasswd did not set the password of $name: its shadow entry begins '$(printf '%.2s' "$hash")'" ;;
    esac
    # Expires after tomorrow: chage -E takes the first day, counted from
    # 1970-01-01 (UTC), on which the account is expired. A run that
    # crosses midnight still has a day.
    chage -E "$(($(date +%s) / 86400 + 2))" "$name"
    if [ "$name" != ostest-outsider ]; then usermod -a -G "$GROUP" "$name"; fi
}

case "${1:-}" in
create)
    password=${OPENSEAT_PAM_TEST_PASSWORD:-}
    [ "${#password}" -ge 16 ] || die "OPENSEAT_PAM_TEST_PASSWORD must hold the run's password, 16 characters or more"
    remove
    groupadd "$GROUP"
    nologin=$(command -v nologin || echo /usr/sbin/nologin)
    make ostest-member
    make ostest-outsider
    make ostest-locked
    passwd -l ostest-locked >/dev/null
    make ostest-usermod-locked
    usermod -L ostest-usermod-locked
    make ostest-expired
    chage -E 0 ostest-expired
    make ostest-must-change
    chage -d 0 ostest-must-change
    make ostest-empty
    passwd -d ostest-empty >/dev/null
    make ostest-nologin "" "$nologin"
    make ostest-system "$(free_id 990)"
    make ostest-high "$(free_id 60001 up)"
    make ostest-directory "$(free_id 200000 up)"
    ;;
remove) remove ;;
*) die "usage: pam-accounts.sh create | remove" ;;
esac
