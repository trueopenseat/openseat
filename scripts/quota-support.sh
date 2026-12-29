#!/usr/bin/env bash
# Installs what the host tests of a hard quota need, and proves that the
# running kernel has it: for the CI machines that run
# `a_hard_quota_stops_the_writer_on_ext4` and `..._on_xfs`.
#
#   scripts/quota-support.sh            installs, then checks
#   scripts/quota-support.sh --check    checks only
#
# Some of Ubuntu's kernels have the format of ext4's quotas (`quota_v2`) in
# a package of its own, linux-modules-extra-<release>; others have it in
# the kernel's main package, and no package of that name exists. So the
# package is installed where there is one, and what counts is the check: a
# file system of each kind, with project quotas, is made in a file and
# mounted, and a writer must be stopped at its limit. It exits 1 where that
# does not hold; the tests are never skipped for it.
#
# Needs root for the check (it uses sudo when it is not root), and changes
# only a directory of its own under $TMPDIR.
set -euo pipefail

say() { echo "quota-support: $*"; }
die() {
    echo "quota-support: $*" >&2
    exit 1
}
as_root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }

case "${1:-}" in
"")
    packages=(quota e2fsprogs xfsprogs)
    extra="linux-modules-extra-$(uname -r)"
    if apt-cache show "$extra" >/dev/null 2>&1; then
        packages+=("$extra")
    else
        say "there is no package $extra: the kernel's own packages must have the modules"
    fi
    as_root apt-get install -y --no-install-recommends "${packages[@]}"
    ;;
--check) ;;
*) die "usage: $0 [--check]" ;;
esac

# Nothing is concluded from an answer of modprobe: the kernel may have the
# format built in. The check below decides.
for module in quota_v2 xfs; do
    as_root modprobe "$module" || say "modprobe $module failed; the check says whether that matters"
done

work=$(mktemp -d)
at="$work/at"
mkdir "$at"
# The writer below is another user.
chmod 711 "$work"
clean_up() {
    as_root umount "$at" 2>/dev/null || true
    rm -rf "$work"
}
trap clean_up EXIT

# try KIND MKFS...: a project with a limit of 1 MiB gets no 2 MiB.
try() {
    local kind=$1 image="$work/$1.img" used
    shift
    truncate --size=400M "$image"
    "$@" "$image" || die "$kind: \`$1\` failed"
    as_root mount -o loop,prjquota "$image" "$at" ||
        die "$kind: the kernel $(uname -r) does not mount it with project quotas (it needs CONFIG_QFMT_V2 for ext4, CONFIG_XFS_QUOTA for XFS)"
    as_root mkdir "$at/limited"
    as_root chattr -p 4242 +P "$at/limited"
    as_root setquota -P 4242 0 1024 0 0 "$at"
    # As another user: root is not held by a limit on ext4.
    as_root chown 65534:65534 "$at/limited"
    if as_root setpriv --reuid=65534 --regid=65534 --clear-groups \
        dd if=/dev/zero of="$at/limited/file" bs=64k count=32 conv=fsync status=none 2>"$work/said"; then
        die "$kind: 2 MiB were written under a limit of 1 MiB: the quota is not enforced"
    fi
    used=$(as_root stat --format=%s "$at/limited/file")
    # Stopped by the limit, not by another refusal: something was written.
    if [ "$used" -eq 0 ] || [ "$used" -gt $((1024 * 1024)) ]; then
        die "$kind: the writer stopped at $used bytes, not at the limit: $(cat "$work/said")"
    fi
    as_root umount "$at"
    rm "$image"
    say "$kind: a writer is stopped at its project's limit ($used bytes of 1048576)"
}
PATH=$PATH:/usr/sbin:/sbin
try ext4 mkfs.ext4 -q -O project,quota -E quotatype=prjquota
try xfs mkfs.xfs -q
