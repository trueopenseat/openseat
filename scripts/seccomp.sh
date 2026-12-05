#!/usr/bin/env bash
# Makes packaging/seccomp.json, the system-call filter of every container
# of the `podman` kind (stage 4, C101), from Podman 4.9's own filter.
#
#   scripts/seccomp.sh                     write packaging/seccomp.json, and
#                                          its SHA-256 into
#                                          scripts/verify-release.sh
#   scripts/seccomp.sh --check             fail if packaging/seccomp.json
#                                          is not what this script makes,
#                                          names an architecture but x86_64
#                                          and aarch64, does not mean what
#                                          verify-release.sh says it must
#                                          (SECCOMP_MEANING), or has
#                                          another SHA-256 than
#                                          verify-release.sh pins
#   scripts/seccomp.sh --source FILE --out FILE
#                                          make the filter from another copy
#                                          of Podman's filter (the research
#                                          script gives a host's own)
#   scripts/seccomp.sh --print-source      print the pinned source's SHA-256
#
# The source is /usr/share/containers/seccomp.json of the Ubuntu 24.04
# package that Podman 4.9.3 takes it from, golang-github-containers-common,
# pinned below by version and SHA-256 (the SHA-256 the archive's index
# publishes). Nothing else is downloaded.
#
# The change is the one the research of Step 0b made and tried (UNS, UNS3):
# `unshare` answers EPERM; `clone` is allowed only without CLONE_NEWUSER
# (0x10000000), so no user namespace can be made; `clone3` answers ENOSYS,
# so that the C library falls back to `clone`. Everything else is Podman's.
#
# Only x86_64 and aarch64 (with their 32-bit forms) are kept in the
# file's architectures (C68). On those, the flags are clone's first
# argument; on s390x they are its second, and the rule above would test
# the wrong one. A host of another architecture is not supported.
#
# The chain to a release: the source is pinned below by SHA-256; this
# script's output is packaging/seccomp.json; its SHA-256 is pinned in
# scripts/verify-release.sh (SECCOMP_SHA256), which build-release.sh and
# verify-release.sh compare the packaged file with. CI runs --check.
#
# Needs curl, sha256sum, dpkg-deb (or ar and tar), and jq 1.7 (Ubuntu
# 24.04's): another jq may lay the file out differently.
set -euo pipefail

PACKAGE_VERSION="0.57.4+ds1-2ubuntu0.2"
PACKAGE="golang-github-containers-common_${PACKAGE_VERSION}_all.deb"
PACKAGE_SHA256="dae82b120f8a1b429c0a63a2ccd2ff3c91563f97e2188b1fbaf78ba76f7fb89c"
PACKAGE_URL="http://archive.ubuntu.com/ubuntu/pool/universe/g/golang-github-containers-common/${PACKAGE}"
# The file in the package.
PROFILE=./usr/share/containers/seccomp.json

root=$(cd "$(dirname "$0")/.." && pwd)
target="$root/packaging/seccomp.json"
verify="$root/scripts/verify-release.sh"
# The architectures the filter keeps (C68).
ARCHES='["SCMP_ARCH_X86_64","SCMP_ARCH_AARCH64"]'

# The SHA-256 that verify-release.sh pins.
pinned_sha() {
    sed -n 's/^SECCOMP_SHA256="\([0-9a-f]*\)"$/\1/p' "$verify"
}

# What the filter must mean, as verify-release.sh says it (one text, so
# that the two checks cannot differ).
meaning() {
    sed -n "/^SECCOMP_MEANING='\$/,/^'\$/p" "$verify" | sed '1d;$d'
}

die() {
    echo "seccomp: $*" >&2
    exit 1
}

# make SOURCE: the Hub's filter on standard output.
make_filter() {
    jq --argjson arches "$ARCHES" '.archMap |= map(select(.architecture as $a | $arches | index($a)))
      | .syscalls |= map(.names |= map(select(. != "unshare" and . != "clone" and . != "clone3")))
      | .syscalls |= map(select((.names | length) > 0))
      | .syscalls += [
          {"names": ["unshare"], "action": "SCMP_ACT_ERRNO", "errnoRet": 1},
          {"names": ["clone3"], "action": "SCMP_ACT_ERRNO", "errnoRet": 38},
          {"names": ["clone"], "action": "SCMP_ACT_ALLOW", "args": [{"index": 0, "value": 268435456, "valueTwo": 0, "op": "SCMP_CMP_MASKED_EQ"}]}
        ]' "$1"
}

# The pinned source, unpacked into the directory given; prints its path.
fetch_source() {
    local work=$1 deb="$1/$PACKAGE"
    curl --fail --location --silent --show-error --retry 3 -o "$deb" "$PACKAGE_URL" ||
        die "could not download $PACKAGE_URL"
    echo "${PACKAGE_SHA256}  ${deb}" | sha256sum --check --status ||
        die "the downloaded $PACKAGE does not have the pinned SHA-256 $PACKAGE_SHA256"
    mkdir "$work/x"
    if command -v dpkg-deb >/dev/null; then
        dpkg-deb --fsys-tarfile "$deb" | tar -x -C "$work/x" "$PROFILE"
    else
        (cd "$work" && ar x "$deb" data.tar.zst data.tar.xz 2>/dev/null || true)
        local data
        data=$(ls "$work"/data.tar.* 2>/dev/null | head -n 1)
        [ -n "$data" ] || die "cannot unpack $PACKAGE: install dpkg-deb"
        tar -xf "$data" -C "$work/x" "$PROFILE"
    fi
    [ -f "$work/x/$PROFILE" ] || die "$PACKAGE holds no $PROFILE"
    echo "$work/x/$PROFILE"
}

command -v jq >/dev/null || die "jq is missing (apt install jq)"
mode="write"
source=
out=
while [ $# -gt 0 ]; do
    case "$1" in
    --check) mode=check ;;
    --print-source) mode=print-source ;;
    --source) source=$2; shift ;;
    --out) out=$2; shift ;;
    -h | --help) sed -n '2,43p' "$0"; exit 0 ;;
    *) die "unknown argument $1" ;;
    esac
    shift
done

if [ -n "$source" ]; then
    [ -n "$out" ] || die "--source needs --out"
    make_filter "$source" >"$out.new"
    mv "$out.new" "$out"
    exit 0
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
profile=$(fetch_source "$work")
case $mode in
print-source)
    sha256sum "$profile" | cut -d' ' -f1
    ;;
write)
    make_filter "$profile" >"$work/seccomp.json"
    install -m 0644 "$work/seccomp.json" "$target"
    sha=$(sha256sum "$target" | cut -d' ' -f1)
    sed -i "s/^SECCOMP_SHA256=\"[0-9a-f]*\"$/SECCOMP_SHA256=\"$sha\"/" "$verify"
    [ "$(pinned_sha)" = "$sha" ] || die "could not pin $sha in $verify"
    echo "wrote $target from $PACKAGE, and pinned its SHA-256 $sha in $verify"
    ;;
check)
    make_filter "$profile" >"$work/seccomp.json"
    if ! cmp -s "$work/seccomp.json" "$target"; then
        diff -u "$target" "$work/seccomp.json" | head -n 40 >&2 || true
        die "packaging/seccomp.json is not what scripts/seccomp.sh makes; run scripts/seccomp.sh and commit the result"
    fi
    others=$(jq -c --argjson arches "$ARCHES" '[.archMap[].architecture | select(. as $a | $arches | index($a) | not)]' "$target")
    [ "$others" = "[]" ] ||
        die "packaging/seccomp.json names architectures the filter does not support: $others"
    [ -n "$(meaning)" ] || die "cannot read SECCOMP_MEANING in $verify"
    jq -e "$(meaning)" "$target" >/dev/null ||
        die "packaging/seccomp.json does not mean what $verify says it must (SECCOMP_MEANING)"
    # The check itself (F3): each of these filters, made from the right
    # one, must fail it.
    while IFS= read -r bad; do
        jq "$bad" "$target" >"$work/bad.json" || die "cannot make the bad filter: $bad"
        if jq -e "$(meaning)" "$work/bad.json" >/dev/null 2>&1; then
            die "SECCOMP_MEANING takes a filter it must refuse: $bad"
        fi
    done <<'BAD'
.syscalls += [{"name": "unshare", "action": "SCMP_ACT_ALLOW"}]
.syscalls += [{"name": "clone", "action": "SCMP_ACT_ALLOW"}]
.syscalls += [{"names": ["unshare"], "action": "SCMP_ACT_ALLOW"}]
.syscalls += [{"names": ["getpid", "clone"], "action": "SCMP_ACT_ALLOW"}]
.syscalls |= map(select(.names != ["clone3"]))
.defaultAction = "SCMP_ACT_ALLOW"
.archMap += [{"architecture": "SCMP_ARCH_S390X", "subArchitectures": []}]
BAD
    sha=$(sha256sum "$target" | cut -d' ' -f1)
    [ "$(pinned_sha)" = "$sha" ] ||
        die "scripts/verify-release.sh pins SECCOMP_SHA256=$(pinned_sha), and packaging/seccomp.json has $sha; run scripts/seccomp.sh and commit the result"
    echo "packaging/seccomp.json is what scripts/seccomp.sh makes from $PACKAGE"
    ;;
esac
