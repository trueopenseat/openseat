#!/bin/sh
# The host accounts of the host tests of openseat-pam (tests/host_pam.rs
# of crates/openseat-pam). scripts/host-tests.sh runs it, as root, on a
# TEST host only:
#
#   tests/e2e/host/pam-accounts.sh create
#   tests/e2e/host/pam-accounts.sh remove
#
# Every account has the password Ostest-Pass-1, except ostest-empty, which
# has none. Every account but ostest-outsider is in the group
# ostest-analysts, so that each is refused for its own reason only:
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
# made.
set -eu

PASSWORD=Ostest-Pass-1
GROUP=ostest-analysts
USERS="ostest-member ostest-outsider ostest-locked ostest-usermod-locked ostest-expired
ostest-must-change ostest-empty ostest-nologin ostest-system ostest-high ostest-directory"

die() {
    echo "pam-accounts: $*" >&2
    exit 1
}
[ "$(id -u)" = 0 ] || die "this script needs root"

remove() {
    for user in $USERS; do
        if id "$user" >/dev/null 2>&1; then userdel "$user" >/dev/null 2>&1 || true; fi
        if getent group "$user" >/dev/null 2>&1; then groupdel "$user" >/dev/null 2>&1 || true; fi
    done
    if getent group "$GROUP" >/dev/null 2>&1; then groupdel "$GROUP"; fi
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
    echo "$name:$PASSWORD" | chpasswd
    if [ "$name" != ostest-outsider ]; then usermod -a -G "$GROUP" "$name"; fi
}

case "${1:-}" in
create)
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
