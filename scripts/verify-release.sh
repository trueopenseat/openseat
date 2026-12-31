#!/usr/bin/env bash
# Checks downloaded release files of True Open Seat Hub against the
# project's public release key.
#
#   scripts/verify-release.sh --key KEYFILE [DIR]
#
# KEYFILE is the public key, as `gpg --armor --export` writes it (or in
# binary form). Get it from a place you trust, apart from the download.
# DIR holds what was downloaded (default: the current directory):
#
#   SHA256SUMS and SHA256SUMS.asc      always
#   the package and/or the client archive, each with its .asc
#
# It checks, and stops at the first that fails:
#   1. SHA256SUMS.asc is a signature of SHA256SUMS by the key.
#   2. Each release file that is there has a signature by the key.
#   3. Each has the SHA-256 that SHA256SUMS lists, and a <file>.sha256
#      beside it says the same.
#   4. In the package, the shim (/usr/lib/openseat/shim) is static: an ELF
#      file with no program interpreter. On a machine of the package's
#      architecture, `shim selftest` runs. This needs dpkg-deb and od.
#   5. In the package, the system-call filter
#      (/usr/lib/openseat/seccomp.json) is root's, mode 0644, and has the
#      SHA-256 pinned below (SECCOMP_SHA256): the filter that
#      scripts/seccomp.sh makes from its pinned source. With jq, also
#      what it means (SECCOMP_MEANING): it refuses what it does not
#      allow, it names x86_64 and aarch64 alone, no rule is written with
#      the singular "name" (which the check would not see), and no rule
#      lets a user namespace be made. This needs dpkg-deb.
#   6. In the package, the program that fetches the packages of Elixir
#      builds (/usr/lib/openseat/openseat-mix) is root's, mode 0755. This
#      needs dpkg-deb.
#   Where dpkg-deb or jq is missing, the check that needs it is said and
#   skipped. The pin proves that the packaged filter is the file of the
#   tree this script comes from; that this file is what seccomp.sh makes
#   from the pinned source, CI shows (seccomp.sh --check), not this script.
# A file that SHA256SUMS lists and that is not there is named and skipped;
# at least one must be there. A file SHA256SUMS does not list is not
# checked and is not named.
#
# Exit status 0: everything that is there is what the key's holder signed.
# It prints the fingerprint of the key; compare it with the one the
# project publishes.
#
# Needs gpgv, sha256sum and base64. On Debian and Ubuntu all three are
# part of every installation: apt itself uses gpgv. It needs no GnuPG
# keyring of yours and changes none.
set -euo pipefail

die() {
    echo "verify-release: FAILED: $*" >&2
    exit 1
}

key=
dir=.
while [ $# -gt 0 ]; do
    case "$1" in
    --key)
        [ $# -ge 2 ] || die "--key needs a file"
        key=$2
        shift
        ;;
    -h | --help)
        sed -n '2,45p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    -*) die "unknown option '$1'; see --help" ;;
    *) dir=$1 ;;
    esac
    shift
done
[ -n "$key" ] || die "give the public key with --key KEYFILE"
[ -f "$key" ] || die "the key file $key does not exist"
[ -d "$dir" ] || die "$dir is not a directory"
for tool in gpgv sha256sum base64; do
    command -v "$tool" >/dev/null || die "'$tool' is needed and was not found"
done

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

# gpgv reads a binary keyring. An armored key is its base64 text between
# the first empty line and the checksum line that begins with `=`.
keyring=$scratch/key.gpg
if head -n 1 "$key" | grep -q '^-----BEGIN PGP PUBLIC KEY BLOCK-----'; then
    sed -e '1,/^[[:space:]]*$/d' -e '/^=/,$d' -e '/^-----END/,$d' "$key" |
        base64 --decode >"$keyring" 2>/dev/null || die "$key is not a readable armored public key"
else
    cp "$key" "$keyring"
fi
[ -s "$keyring" ] || die "$key holds no key"

# no_interpreter FILE: FILE is a 64-bit little-endian ELF file with no
# program header of type PT_INTERP (3), so the kernel loads it without a
# dynamic loader. Read with od alone.
no_interpreter() {
    local file=$1 magic phoff phentsize phnum i type
    magic=$(od -An -tx1 -N6 "$file" | tr -d ' \n')
    [ "$magic" = "7f454c460201" ] || return 1
    phoff=$(od -An -tu8 --endian=little -j32 -N8 "$file" | tr -d ' ')
    phentsize=$(od -An -tu2 --endian=little -j54 -N2 "$file" | tr -d ' ')
    phnum=$(od -An -tu2 --endian=little -j56 -N2 "$file" | tr -d ' ')
    [ -n "$phoff" ] && [ -n "$phentsize" ] && [ -n "$phnum" ] || return 1
    for ((i = 0; i < phnum; i++)); do
        type=$(od -An -tu4 --endian=little -j$((phoff + i * phentsize)) -N4 "$file" | tr -d ' ')
        [ "$type" != 3 ] || return 1
    done
}

# check_shim PACKAGE: the shim in the package is static and, on a machine
# of the package's architecture, `shim selftest` runs.
check_shim() {
    local package=$1 arch
    if ! command -v dpkg-deb >/dev/null; then
        echo "$package: the shim is not checked: dpkg-deb is not on this machine"
        return
    fi
    rm -rf "$scratch/deb"
    mkdir -p "$scratch/deb"
    dpkg-deb --fsys-tarfile "$package" </dev/null | tar -x -C "$scratch/deb" ./usr/lib/openseat/shim 2>/dev/null ||
        die "$package has no /usr/lib/openseat/shim"
    no_interpreter "$scratch/deb/usr/lib/openseat/shim" ||
        die "the shim in $package is not a static 64-bit program: it has a program interpreter, or is no ELF file"
    arch=$(dpkg-deb -f "$package" Architecture)
    case "$arch:$(uname -m)" in
    amd64:x86_64 | arm64:aarch64)
        "$scratch/deb/usr/lib/openseat/shim" selftest </dev/null >/dev/null ||
            die "the shim in $package does not run: \`shim selftest\` failed"
        echo "$package: the shim is static and runs"
        ;;
    *) echo "$package: the shim is static; it was not run (the package is for $arch)" ;;
    esac
}

# The SHA-256 of packaging/seccomp.json, written by scripts/seccomp.sh and
# checked by its --check in CI.
SECCOMP_SHA256="41219dc03a6451c2cfc1d2820e574bd57f00f9151495ae694bc6cdc81f9b7df9"
# What the filter must mean, for jq -e (C101). scripts/seccomp.sh --check
# reads it from here. Anything not allowed fails; the architectures are
# x86_64 and aarch64 alone; unshare fails with EPERM and clone3 with
# ENOSYS, and no rule allows either; the one rule that names clone allows
# it only with CLONE_NEWUSER (0x10000000) clear in its flags.
SECCOMP_MEANING='
.defaultAction == "SCMP_ACT_ERRNO"
and all(.syscalls[]; has("name") | not)
and ([.archMap[].architecture] | sort) == ["SCMP_ARCH_AARCH64", "SCMP_ARCH_X86_64"]
and ([.syscalls[] | select((.names // []) | index("unshare"))]
  == [{"names": ["unshare"], "action": "SCMP_ACT_ERRNO", "errnoRet": 1}])
and ([.syscalls[] | select((.names // []) | index("clone3"))]
  == [{"names": ["clone3"], "action": "SCMP_ACT_ERRNO", "errnoRet": 38}])
and ([.syscalls[] | select((.names // []) | index("clone"))]
  == [{"names": ["clone"], "action": "SCMP_ACT_ALLOW",
       "args": [{"index": 0, "value": 268435456, "valueTwo": 0, "op": "SCMP_CMP_MASKED_EQ"}]}])
'

# check_seccomp PACKAGE: the filter of the `podman` kind is in the package,
# root's, mode 0644, the pinned file, and means what it must.
check_seccomp() {
    local package=$1 line
    if ! command -v dpkg-deb >/dev/null; then
        echo "$package: the system-call filter is not checked: dpkg-deb is not on this machine"
        return
    fi
    mkdir -p "$scratch/deb"
    line=$(dpkg-deb -c "$package" </dev/null | awk '$NF == "./usr/lib/openseat/seccomp.json" { print $1, $2 }')
    [ -n "$line" ] || die "$package has no /usr/lib/openseat/seccomp.json"
    [ "$line" = "-rw-r--r-- root/root" ] ||
        die "/usr/lib/openseat/seccomp.json in $package is $line, not root's with mode 0644"
    dpkg-deb --fsys-tarfile "$package" </dev/null | tar -x -C "$scratch/deb" ./usr/lib/openseat/seccomp.json ||
        die "cannot read /usr/lib/openseat/seccomp.json in $package"
    local sha
    sha=$(sha256sum "$scratch/deb/usr/lib/openseat/seccomp.json" | cut -d' ' -f1)
    [ "$sha" = "$SECCOMP_SHA256" ] ||
        die "/usr/lib/openseat/seccomp.json in $package has the SHA-256 $sha, not $SECCOMP_SHA256: it is not the filter scripts/seccomp.sh makes"
    if command -v jq >/dev/null; then
        jq -e "$SECCOMP_MEANING" "$scratch/deb/usr/lib/openseat/seccomp.json" >/dev/null ||
            die "/usr/lib/openseat/seccomp.json in $package does not refuse user namespaces as it must (SECCOMP_MEANING)"
        echo "$package: the system-call filter is root's, mode 0644, the one scripts/seccomp.sh makes, and refuses user namespaces"
    else
        echo "$package: the system-call filter is root's, mode 0644, and the one scripts/seccomp.sh makes; what it means is not checked: jq is not on this machine"
    fi
}

# check_mix PACKAGE: openseat-mix is in the package, root's, mode 0755.
check_mix() {
    local package=$1 line
    if ! command -v dpkg-deb >/dev/null; then
        echo "$package: openseat-mix is not checked: dpkg-deb is not on this machine"
        return
    fi
    line=$(dpkg-deb -c "$package" </dev/null | awk '$NF == "./usr/lib/openseat/openseat-mix" { print $1, $2 }')
    [ -n "$line" ] || die "$package has no /usr/lib/openseat/openseat-mix"
    [ "$line" = "-rwxr-xr-x root/root" ] ||
        die "/usr/lib/openseat/openseat-mix in $package is $line, not root's with mode 0755"
    echo "$package: openseat-mix is root's, mode 0755"
}

fingerprint=
# signed_by_key FILE: FILE.asc is a good signature of FILE by the key.
signed_by_key() {
    local file=$1 status
    [ -f "$file.asc" ] || die "$(basename "$file") has no signature: $(basename "$file").asc is missing"
    status=$(gpgv --homedir "$scratch" --keyring "$keyring" --status-fd 1 "$file.asc" "$file" 2>"$scratch/gpgv.err") || {
        sed 's/^/    /' "$scratch/gpgv.err" >&2
        die "$(basename "$file") is NOT signed by the key in $key: it was changed, or signed by another key"
    }
    fingerprint=$(awk '$2 == "VALIDSIG" { print $NF; exit }' <<<"$status")
    [ -n "$fingerprint" ] || die "gpgv reported no valid signature for $(basename "$file")"
}

cd "$dir"
[ -f SHA256SUMS ] || die "SHA256SUMS is not in $dir"
signed_by_key SHA256SUMS
echo "SHA256SUMS: signed by the key"

checked=0
while read -r sum name; do
    # sha256sum marks a file read in binary mode with `*`.
    name=${name#\*}
    [[ "$sum" =~ ^[0-9a-f]{64}$ ]] || die "SHA256SUMS has a line that is not a checksum"
    case "$name" in */* | "" | .*) die "SHA256SUMS names '$name', which is not a plain file name" ;; esac
    if [ ! -f "$name" ]; then
        echo "$name: not here, not checked"
        continue
    fi
    signed_by_key "$name"
    actual=$(sha256sum "$name" | cut -d' ' -f1)
    [ "$actual" = "$sum" ] || die "$name has SHA-256 $actual; SHA256SUMS lists $sum"
    if [ -f "$name.sha256" ]; then
        beside=$(cut -d' ' -f1 "$name.sha256")
        [ "$beside" = "$sum" ] || die "$name.sha256 does not say what the signed SHA256SUMS says; it was changed"
    fi
    echo "$name: signed by the key, checksum as listed"
    case "$name" in *.deb) check_shim "$name"; check_seccomp "$name"; check_mix "$name" ;; esac
    checked=$((checked + 1))
done <SHA256SUMS
[ "$checked" -gt 0 ] || die "none of the files SHA256SUMS lists is in $dir"

echo "Key fingerprint: $fingerprint"
echo "verify-release: OK ($checked file(s)). Compare the fingerprint with the one the project publishes."
