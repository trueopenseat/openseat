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
        sed -n '2,29p' "$0" | sed 's/^# \{0,1\}//'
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
    checked=$((checked + 1))
done <SHA256SUMS
[ "$checked" -gt 0 ] || die "none of the files SHA256SUMS lists is in $dir"

echo "Key fingerprint: $fingerprint"
echo "verify-release: OK ($checked file(s)). Compare the fingerprint with the one the project publishes."
