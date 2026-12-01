#!/usr/bin/env bash
# The signing of release artefacts, end to end, with a key made for this
# test and thrown away with it. The project's own release key does not
# exist yet; this shows that the mechanism works for whoever holds one.
#
#   tests/e2e/signing.sh [--build]
#
# It makes an OpenPGP key in a temporary GnuPG directory, runs
# `scripts/build-release.sh --sign` with it, and then requires of
# `scripts/verify-release.sh`, given the public key alone, that it
#
#   accepts the artefacts as built;
#   accepts the package alone, as a user who downloaded only it has it;
#   refuses the package with one byte changed;
#   refuses a changed SHA256SUMS, and a changed <file>.sha256;
#   refuses an artefact whose signature is missing;
#   refuses everything when given another key.
#
# By default it packages the binaries already in target/release
# (--skip-build). With --build it compiles them first. It changes nothing
# in target/dist and nothing in your own GnuPG keyring. Needs gpg, gpgv
# and what scripts/build-release.sh needs.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
build=(--skip-build)
if [ "${1:-}" = --build ]; then build=(); fi

fail() {
    echo "signing-e2e: FAILED: $*" >&2
    exit 1
}
say() { echo "signing-e2e: $*"; }

for tool in gpg gpgv; do
    command -v "$tool" >/dev/null || fail "\`$tool\` is needed and was not found"
done

work=$(mktemp -d)
finish() {
    # The agent gpg started for the temporary directory.
    GNUPGHOME=$work/gnupg gpgconf --kill all 2>/dev/null || true
    rm -rf "$work"
}
trap finish EXIT

# new_key DIRECTORY NAME: a signing key without a passphrase, valid one
# day. Prints its fingerprint.
new_key() {
    install -d -m 0700 "$1"
    GNUPGHOME=$1 gpg --batch --quiet --passphrase '' --quick-generate-key "$2" ed25519 sign 1d
    GNUPGHOME=$1 gpg --batch --with-colons --list-secret-keys | awk -F: '$1 == "fpr" { print $10; exit }'
}

say "a throwaway key"
fingerprint=$(new_key "$work/gnupg" "Open Seat signing test (not a release key)")
[ -n "$fingerprint" ] || fail "gpg made no key"
GNUPGHOME=$work/gnupg gpg --batch --armor --export "$fingerprint" >"$work/public.asc"
other=$(new_key "$work/gnupg-other" "Open Seat signing test, another key")
GNUPGHOME=$work/gnupg-other gpg --batch --armor --export "$other" >"$work/other.asc"
GNUPGHOME=$work/gnupg-other gpgconf --kill all 2>/dev/null || true

say "--sign without a key is refused before anything is built"
if (unset OPENSEAT_SIGNING_KEY && "$repo/scripts/build-release.sh" --sign "${build[@]}" --out "$work/unsigned") >"$work/refused.log" 2>&1; then
    fail "build-release.sh --sign ran without OPENSEAT_SIGNING_KEY"
fi
grep -q 'OPENSEAT_SIGNING_KEY is not set' "$work/refused.log" || fail "the refusal does not name OPENSEAT_SIGNING_KEY: $(cat "$work/refused.log")"
[ ! -e "$work/unsigned" ] || fail "the refused run wrote artefacts"

say "build-release.sh --sign"
GNUPGHOME=$work/gnupg OPENSEAT_SIGNING_KEY=$fingerprint \
    "$repo/scripts/build-release.sh" --sign "${build[@]}" --out "$work/dist"
dist=$work/dist
mapfile -t packages < <(find "$dist" -maxdepth 1 -name 'openseat-hub_*.deb' -printf '%f\n')
mapfile -t archives < <(find "$dist" -maxdepth 1 -name 'openseat-*.tar.gz' -printf '%f\n')
if [ "${#packages[@]}" != 1 ] || [ "${#archives[@]}" != 1 ]; then
    fail "expected one package and one client archive in $dist"
fi
package=${packages[0]}
archive=${archives[0]}
for file in "$package" "$archive" SHA256SUMS; do
    [ -s "$dist/$file.asc" ] || fail "$file.asc was not written"
done

# The verifier, as a user runs it: no GnuPG directory of the signer.
verify() { # verify KEY DIR
    env -u GNUPGHOME "$repo/scripts/verify-release.sh" --key "$1" "$2"
}
# must_refuse WHAT DIR [KEY]
must_refuse() {
    if verify "${3:-$work/public.asc}" "$2" >"$work/out.log" 2>&1; then
        cat "$work/out.log"
        fail "the verifier accepted $1"
    fi
    grep -q 'verify-release: FAILED' "$work/out.log" || fail "the verifier ended without saying FAILED for $1: $(cat "$work/out.log")"
    say "refused, as it must be: $1 ($(grep 'verify-release: FAILED' "$work/out.log" | head -n 1))"
}
# copy NAME: a fresh copy of the artefacts to spoil.
copy() {
    rm -rf "${work:?}/$1"
    cp -r "$dist" "$work/$1"
}
# flip FILE OFFSET: changes one byte.
flip() {
    local byte
    byte=$(od -An -tu1 -j "$2" -N 1 "$1" | tr -d ' ')
    printf '%b' "\\0$(printf '%03o' $(((byte + 1) % 256)))" | dd of="$1" bs=1 seek="$2" conv=notrunc status=none
}

say "the artefacts as built"
verify "$work/public.asc" "$dist" | tee "$work/out.log"
grep -q "Key fingerprint: $fingerprint" "$work/out.log" || fail "the verifier does not print the fingerprint of the signing key"
grep -q 'verify-release: OK (2 file(s))' "$work/out.log" || fail "the verifier did not check both artefacts"

say "the key in binary form"
GNUPGHOME=$work/gnupg gpg --batch --export "$fingerprint" >"$work/public.gpg"
verify "$work/public.gpg" "$dist" >/dev/null || fail "the verifier refuses the key in binary form"

say "the package alone"
mkdir "$work/only-package"
cp "$dist/$package" "$dist/$package.asc" "$dist/SHA256SUMS" "$dist/SHA256SUMS.asc" "$work/only-package/"
verify "$work/public.asc" "$work/only-package" >"$work/out.log" || fail "the verifier refuses the package alone: $(cat "$work/out.log")"
grep -q 'verify-release: OK (1 file(s))' "$work/out.log" || fail "the verifier did not check exactly the package"

size=$(stat -c %s "$dist/$package")
for offset in 0 $((size / 2)) $((size - 1)); do
    copy spoiled
    flip "$work/spoiled/$package" "$offset"
    must_refuse "the package with byte $offset of $size changed" "$work/spoiled"
done

copy spoiled
flip "$work/spoiled/$archive" 100
must_refuse "the client archive with one byte changed" "$work/spoiled"

# The attack a checksum alone does not stop: the file changed and the
# checksum files written anew to match.
copy spoiled
flip "$work/spoiled/$package" 4000
(cd "$work/spoiled" && sha256sum "$package" >"$package.sha256" && sha256sum "$package" "$archive" >SHA256SUMS)
must_refuse "a changed package with SHA256SUMS written anew" "$work/spoiled"

copy spoiled
flip "$work/spoiled/SHA256SUMS" 10
must_refuse "SHA256SUMS with one byte changed" "$work/spoiled"

copy spoiled
flip "$work/spoiled/$package.sha256" 10
must_refuse "$package.sha256 with one byte changed" "$work/spoiled"

copy spoiled
rm "$work/spoiled/$package.asc"
must_refuse "a package without its signature" "$work/spoiled"

copy spoiled
rm "$work/spoiled/SHA256SUMS.asc"
must_refuse "SHA256SUMS without its signature" "$work/spoiled"

# Everything re-signed by somebody else.
copy spoiled
for file in "$package" "$archive" SHA256SUMS; do
    GNUPGHOME=$work/gnupg-other gpg --batch --yes --local-user "$other" --armor --detach-sign \
        --output "$work/spoiled/$file.asc" "$work/spoiled/$file"
done
GNUPGHOME=$work/gnupg-other gpgconf --kill all 2>/dev/null || true
must_refuse "artefacts signed by another key" "$work/spoiled"
must_refuse "the right artefacts checked against another key" "$dist" "$work/other.asc"

echo "signing-e2e: PASSED"
