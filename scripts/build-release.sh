#!/usr/bin/env bash
# Builds the release artefacts of stage 1:
#
#   openseat-hub_<version>_amd64.deb
#       The Debian package for Ubuntu 24.04, x86_64: the Hub, the helper,
#       the client, openseat-pam (host-account sign-in), the units, the
#       sysusers and tmpfiles entries, the PAM service file, the example
#       configurations, a pinned uv binary, openseat-mix (which fetches
#       the packages of Elixir builds), and the shim of the `podman`
#       kind (/usr/lib/openseat/shim, static, for musl) with its
#       system-call filter (/usr/lib/openseat/seccomp.json).
#   openseat-<version>-x86_64-unknown-linux-gnu.tar.gz
#       The client alone.
#
# Each gets a SHA-256 checksum file beside it, <file>.sha256, and both are
# listed in one file, SHA256SUMS. With --sign the two artefacts and
# SHA256SUMS each get a detached OpenPGP signature, <file>.asc.
# scripts/verify-release.sh checks a download against them.
#
# Usage: scripts/build-release.sh [--sign] [--skip-build] [--out <dir>]
#
#   --sign        Sign with the GnuPG secret key named by
#                 OPENSEAT_SIGNING_KEY (a fingerprint or key id), from the
#                 keyring of GNUPGHOME. Fails at once if it is unset or
#                 there is no such secret key.
#   --skip-build  Use the binaries already in target/release.
#   --out <dir>   Where the artefacts go. Default: target/dist.
#
# Environment:
#   OPENSEAT_RELEASE_VERSION  Build under this version instead of the one in
#                 Cargo.toml: the package's version, the file names, and
#                 what `openseat-hub --version`, `openseat --version` and
#                 the API report. For tests/e2e/upgrade.sh, which needs a
#                 second package to upgrade to. Not for a release: a
#                 release has the version of its tag.
#
# Run it on Ubuntu 24.04, x86_64: the binaries link the C library of the
# machine that builds them, but for the shim, which is static. Needs cargo,
# the Rust target x86_64-unknown-linux-musl (`rustup target add
# x86_64-unknown-linux-musl`), dpkg-deb, curl, sha256sum, tar, gzip, strip
# readelf and jq, and libpam's development files (`libpam0g-dev`), which
# openseat-pam links; with --sign also gpg and gpgv.
set -euo pipefail

# The uv the Hub was tested with. The checksum is the one published with
# the release, in uv-x86_64-unknown-linux-gnu.tar.gz.sha256. To move to
# another uv: change both, run the end-to-end tests, then release.
UV_VERSION="0.11.32"
UV_ARCHIVE="uv-x86_64-unknown-linux-gnu.tar.gz"
UV_SHA256="aab924fd522efd06f1c5f3b93a243864fc453132c94b2dc49f1371b528a4b967"
UV_URL="https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/${UV_ARCHIVE}"

TARGET="x86_64-unknown-linux-gnu"
DEB_ARCH="amd64"
# The shim (stage 4, C82) is the first process of every container of the
# `podman` kind, whatever C library the container's image has: it is built
# static, for musl, with the profile `shim` of Cargo.toml.
SHIM_TARGET="x86_64-unknown-linux-musl"

die() {
    echo "build-release: $*" >&2
    exit 1
}

sign=0
skip_build=0
out=""
while [ $# -gt 0 ]; do
    case "$1" in
    --sign) sign=1 ;;
    --skip-build) skip_build=1 ;;
    --out)
        [ $# -ge 2 ] || die "--out needs a directory"
        out="$2"
        shift
        ;;
    -h | --help)
        sed -n '2,36p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    *) die "unknown argument '$1'; see --help" ;;
    esac
    shift
done

# ---------------------------------------------------------------------------
# SIGNING. Asked for and impossible is an error before any work is done:
# a release must not come out unsigned because a variable was forgotten.
# tests/e2e/signing.sh runs this with a key made for the test. It has
# never been run with a release key of the project: none exists yet
# (docs/install.md, "Checking a download").
if [ "$sign" -eq 1 ]; then
    [ -n "${OPENSEAT_SIGNING_KEY:-}" ] ||
        die "--sign was given but OPENSEAT_SIGNING_KEY is not set. Set it to the fingerprint of the GnuPG key to sign with, or leave out --sign."
    command -v gpg >/dev/null || die "--sign needs gpg"
    command -v gpgv >/dev/null || die "--sign needs gpgv, to check the signatures as a user will"
    gpg --batch --list-secret-keys "$OPENSEAT_SIGNING_KEY" >/dev/null 2>&1 ||
        die "gpg has no secret key '$OPENSEAT_SIGNING_KEY'"
fi
# ---------------------------------------------------------------------------

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
for tool in cargo dpkg-deb curl sha256sum tar gzip strip readelf; do
    command -v "$tool" >/dev/null || die "'$tool' is needed and was not found"
done
[ "$(uname -m)" = "x86_64" ] || die "this script builds for x86_64 only; this machine is $(uname -m)"

# The one version of the workspace.
version="$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml)"
[ -n "$version" ] || die "no version found in [workspace.package] of Cargo.toml"
control_version="$(sed -n 's/^Version: *//p' packaging/deb/control)"
[ "$control_version" = "$version" ] ||
    die "packaging/deb/control says version $control_version, Cargo.toml says $version"
# Another version for this build only. The source keeps its own.
if [ -n "${OPENSEAT_RELEASE_VERSION:-}" ]; then
    [[ "$OPENSEAT_RELEASE_VERSION" =~ ^[0-9][A-Za-z0-9.+~]*$ ]] ||
        die "OPENSEAT_RELEASE_VERSION '$OPENSEAT_RELEASE_VERSION' is not a version a Debian package can have without an epoch or a revision"
    version="$OPENSEAT_RELEASE_VERSION"
    # The programs take it from this variable when they are compiled.
    export OPENSEAT_RELEASE_VERSION
else
    unset OPENSEAT_RELEASE_VERSION
fi

out="${out:-$root/target/dist}"
work="$root/target/release-work"
downloads="$root/target/release-downloads"
rm -rf "$work"
mkdir -p "$out" "$work" "$downloads"
out="$(cd "$out" && pwd)"

# Files in the archives carry one time, so that two builds of one commit
# differ only in what the compiler made different.
epoch="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || date +%s)}"

# --- 1. binaries -----------------------------------------------------------
if [ "$skip_build" -eq 0 ]; then
    cargo build --release --locked -p openseat-hub -p openseat-helper -p openseat-cli -p openseat-pam -p openseat-mix
    if command -v rustup >/dev/null; then
        rustup target list --installed | grep -qx "$SHIM_TARGET" ||
            die "the Rust target $SHIM_TARGET is not installed; run: rustup target add $SHIM_TARGET"
    fi
    # Static: musl's C library linked in, no program interpreter.
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C target-feature=+crt-static" \
        cargo build --locked --profile shim --target "$SHIM_TARGET" -p openseat-shim --bin shim
fi
shim="$root/target/$SHIM_TARGET/shim/shim"
[ -x "$shim" ] || die "$shim is missing; build without --skip-build"
# A program interpreter or a shared library would tie the shim to the C
# library of an image; it must have neither.
if readelf -lW "$shim" | grep -q 'program interpreter'; then
    die "$shim has a program interpreter: it is not static"
fi
if readelf -dW "$shim" | grep -q '(NEEDED)'; then
    die "$shim needs a shared library: it is not static"
fi
"$shim" selftest >/dev/null || die "$shim selftest does not run on this machine"
bin="$root/target/release"
for name in openseat-hub openseat-helper openseat openseat-pam openseat-mix; do
    [ -x "$bin/$name" ] || die "$bin/$name is missing; build without --skip-build"
done
reported="$("$bin/openseat" --version | awk '{print $NF}')"
[ "$reported" = "$version" ] ||
    die "target/release/openseat reports version $reported, not $version; it is stale or was built for another version. Build without --skip-build"
reported="$("$bin/openseat-hub" --version | awk '{print $NF}')"
[ "$reported" = "$version" ] ||
    die "target/release/openseat-hub reports version $reported, not $version; it is stale or was built for another version. Build without --skip-build"
# Test-only hooks (openseat-auth's `testing` feature, which fixes SAML
# request ids) compile in this marker. A release build refuses the feature;
# this is the check that it did.
for path in "$bin/openseat-hub" "$bin/openseat-helper" "$bin/openseat" "$bin/openseat-pam" "$bin/openseat-mix" "$shim"; do
    if grep -qa 'OPENSEAT-TESTING-HOOKS-PRESENT' "$path"; then
        die "$path contains test-only hooks (the marker OPENSEAT-TESTING-HOOKS-PRESENT)"
    fi
done

# No release is built with the feature `test-hooks` of openseat-hub
# (stage 5.2, piece 5.2e2): a Hub built with it reads the variables of the
# tests of several nodes. The feature compiles in this marker.
if grep -qa 'OPENSEAT-TEST-HOOKS-BUILD' "$bin/openseat-hub"; then
    die "$bin/openseat-hub was built with the feature test-hooks (the marker OPENSEAT-TEST-HOOKS-BUILD); build it without"
fi

# Nor with the feature `test-serial` (stage 5.2, piece 5.2e2): a Hub built
# with it takes the release serial it compares by from the environment.
if grep -qa 'OPENSEAT-TEST-SERIAL-BUILD' "$bin/openseat-hub"; then
    die "$bin/openseat-hub was built with the feature test-serial (the marker OPENSEAT-TEST-SERIAL-BUILD); build it without"
fi

# The `test` backend kind exists only in test builds (the feature
# `test-kind` of openseat-types). The released Hub refuses it as an unknown
# kind.
probe=$(mktemp)
printf '[server]\nhub_host = "hub.example.com"\n[content]\nmode = "same-origin"\n[[backends]]\nname = "t"\nkind = "test"\ndefault = true\n' >"$probe"
if answer=$("$bin/openseat-hub" check --config "$probe" 2>&1); then
    rm -f "$probe"
    die "$bin/openseat-hub accepts a backend of kind \"test\"; it was built with the feature test-kind"
fi
rm -f "$probe"
grep -q 'unknown variant `test`' <<<"$answer" ||
    die "$bin/openseat-hub check did not refuse kind \"test\" as an unknown kind: $answer"

# --- 2. the pinned uv ------------------------------------------------------
uv_archive="$downloads/uv-${UV_VERSION}-${UV_ARCHIVE}"
check_uv() {
    echo "${UV_SHA256}  ${uv_archive}" | sha256sum --check --status
}
if [ ! -f "$uv_archive" ] || ! check_uv; then
    rm -f "$uv_archive"
    curl --fail --location --silent --show-error --retry 3 -o "$uv_archive.part" "$UV_URL"
    mv "$uv_archive.part" "$uv_archive"
fi
check_uv || die "the downloaded $UV_ARCHIVE does not have the pinned SHA-256 $UV_SHA256; nothing was packaged"
mkdir -p "$work/uv"
tar -xzf "$uv_archive" -C "$work/uv" --strip-components=1 --no-same-owner
[ "$("$work/uv/uv" --version | awk '{print $2}')" = "$UV_VERSION" ] ||
    die "the unpacked uv does not report version $UV_VERSION"

# --- 3. the Debian package -------------------------------------------------
pkg="$work/deb"
put() { # put <mode> <source> <path in the package>
    install -D -m "$1" "$2" "$pkg/$3"
}
put 0755 "$bin/openseat-hub" usr/bin/openseat-hub
put 0755 "$bin/openseat" usr/bin/openseat
# The helper stays under /usr/lib/openseat: its unit and every instance
# unit name it there. Not readable by others: the kernel then lets no other
# process of a space's user into one that runs it, before it has installed
# its filter (GX-29).
put 0711 "$bin/openseat-helper" usr/lib/openseat/openseat-helper
put 0755 "$work/uv/uv" usr/lib/openseat/uv
# The program that checks host-account passwords; its unit names it here.
put 0755 "$bin/openseat-pam" usr/lib/openseat/openseat-pam
# The program of an Elixir build's fetch phase; it runs in build units only.
put 0755 "$bin/openseat-mix" usr/lib/openseat/openseat-mix
# The shim of the `podman` kind, mounted read-only into its containers.
put 0755 "$shim" usr/lib/openseat/shim
# The system-call filter of every container of the `podman` kind (C101),
# made by scripts/seccomp.sh; CI checks that it is what the script makes.
jq -e '.defaultAction and (.syscalls | length > 0)' packaging/seccomp.json >/dev/null ||
    die "packaging/seccomp.json is not a system-call filter; run scripts/seccomp.sh"
seccomp_pin=$(sed -n 's/^SECCOMP_SHA256="\([0-9a-f]*\)"$/\1/p' scripts/verify-release.sh)
[ "$(sha256sum packaging/seccomp.json | cut -d' ' -f1)" = "$seccomp_pin" ] ||
    die "packaging/seccomp.json does not have the SHA-256 that scripts/verify-release.sh pins ($seccomp_pin); run scripts/seccomp.sh"
put 0644 packaging/seccomp.json usr/lib/openseat/seccomp.json
strip --strip-unneeded "$pkg/usr/bin/openseat-hub" "$pkg/usr/bin/openseat" \
    "$pkg/usr/lib/openseat/openseat-helper" "$pkg/usr/lib/openseat/openseat-pam" \
    "$pkg/usr/lib/openseat/openseat-mix" \
    "$pkg/usr/lib/openseat/shim"
put 0644 packaging/openseat-hub.service usr/lib/systemd/system/openseat-hub.service
put 0644 packaging/openseat-helper.service usr/lib/systemd/system/openseat-helper.service
put 0644 packaging/openseat-helper.socket usr/lib/systemd/system/openseat-helper.socket
put 0644 packaging/openseat-helper-accounts.service usr/lib/systemd/system/openseat-helper-accounts.service
# Not enabled by postinst: host-account sign-in is optional.
put 0644 packaging/openseat-pam.socket usr/lib/systemd/system/openseat-pam.socket
put 0644 packaging/openseat-pam@.service usr/lib/systemd/system/openseat-pam@.service
# The PAM service file of openseat-pam; a configuration file (deb/conffiles).
put 0644 packaging/pam.d/openseat etc/pam.d/openseat
put 0644 packaging/openseat.sysusers usr/lib/sysusers.d/openseat.conf
put 0644 packaging/openseat.tmpfiles usr/lib/tmpfiles.d/openseat.conf
# pasta's AppArmor profile in the network units; a configuration file
# (deb/conffiles), loaded by the post-installation script.
put 0644 packaging/openseat-pasta.apparmor etc/apparmor.d/openseat-pasta
doc="usr/share/doc/openseat-hub"
# Not under /usr/share/doc: the post-installation script copies it, and
# an installation may be set to leave documentation out.
put 0644 packaging/hub.toml.example usr/share/openseat/hub.toml.example
put 0644 packaging/pam.toml.example usr/share/openseat/pam.toml.example
# A drop-in to copy, for hosts that use the include variant of the PAM
# service file (docs/install.md).
put 0644 packaging/openseat-pam-include.conf usr/share/openseat/openseat-pam-include.conf
put 0644 NOTICE "$doc/NOTICE"
gzip -9 -n -c CHANGELOG.md >"$work/changelog.gz"
put 0644 "$work/changelog.gz" "$doc/changelog.gz"
cat >"$work/copyright" <<COPYRIGHT
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: True Open Seat Hub
Source: https://github.com/trueopenseat/openseat

Files: *
Copyright: 2026 trueseat (https://github.com/trueseat) and contributors
License: Apache-2.0
 On Debian systems the full text of the Apache License, Version 2.0 is in
 /usr/share/common-licenses/Apache-2.0.
 .
 The binaries are linked with the Rust crates listed in Cargo.lock of the
 source, each under a permissive licence; see deny.toml there.

Files: usr/lib/openseat/uv
Copyright: 2026 Astral Software Inc.
License: Apache-2.0 or MIT
 uv ${UV_VERSION}, unchanged, from
 ${UV_URL}
 (SHA-256 of the archive: ${UV_SHA256}).
COPYRIGHT
put 0644 "$work/copyright" "$doc/copyright"

mkdir -p "$pkg/DEBIAN"
installed_kib="$(du -sk --exclude=DEBIAN "$pkg" | cut -f1)"
awk -v size="$installed_kib" -v version="$version" '
    /^Version:/ { print "Version: " version; next }
    { print }
    /^Architecture:/ { print "Installed-Size: " size }
' packaging/deb/control >"$pkg/DEBIAN/control"
install -m 0755 packaging/deb/postinst "$pkg/DEBIAN/postinst"
install -m 0755 packaging/deb/prerm "$pkg/DEBIAN/prerm"
install -m 0755 packaging/deb/postrm "$pkg/DEBIAN/postrm"
install -m 0644 packaging/deb/conffiles "$pkg/DEBIAN/conffiles"
find "$pkg" -exec touch -h -d "@$epoch" {} +

deb="$out/openseat-hub_${version}_${DEB_ARCH}.deb"
rm -f "$deb"
SOURCE_DATE_EPOCH="$epoch" dpkg-deb --root-owner-group -Zxz --build "$pkg" "$deb" >/dev/null

# --- 4. the client archive -------------------------------------------------
cli_name="openseat-${version}-${TARGET}"
cli_dir="$work/$cli_name"
install -D -m 0755 "$pkg/usr/bin/openseat" "$cli_dir/openseat"
install -m 0644 LICENSE NOTICE README.md "$cli_dir/"
cli="$out/$cli_name.tar.gz"
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$epoch" \
    -C "$work" -cf - "$cli_name" | gzip -9 -n >"$cli"

# --- 5. checksums, and signatures if asked ---------------------------------
artefacts=("$(basename "$deb")" "$(basename "$cli")")
cd "$out"
rm -f SHA256SUMS SHA256SUMS.asc
for file in "${artefacts[@]}"; do
    sha256sum "$file" >"$file.sha256"
    cat "$file.sha256" >>SHA256SUMS
    rm -f "$file.asc"
done
signed=("${artefacts[@]}" SHA256SUMS)
if [ "$sign" -eq 1 ]; then
    # SIGNING, second part. See the note at the top of this script.
    for file in "${signed[@]}"; do
        gpg --batch --yes --local-user "$OPENSEAT_SIGNING_KEY" --digest-algo SHA256 \
            --armor --detach-sign --output "$file.asc" "$file"
    done
    # Checked as a user checks them: with gpgv and the public key alone.
    gpg --batch --armor --export "$OPENSEAT_SIGNING_KEY" >"$work/signing-key.asc"
    "$root/scripts/verify-release.sh" --key "$work/signing-key.asc" "$out" >"$work/verify.log" 2>&1 || {
        cat "$work/verify.log" >&2
        die "the signatures just made do not verify"
    }
fi

echo "Release artefacts in $out:"
for file in "${artefacts[@]}"; do
    echo "  $file"
    echo "  $file.sha256"
    if [ "$sign" -eq 1 ]; then echo "  $file.asc"; fi
done
echo "  SHA256SUMS"
if [ "$sign" -eq 1 ]; then
    echo "  SHA256SUMS.asc"
    echo "Signed by: $(gpg --batch --with-colons --fingerprint "$OPENSEAT_SIGNING_KEY" | awk -F: '$1 == "fpr" { print $10; exit }')"
else
    echo "Not signed: run again with --sign and OPENSEAT_SIGNING_KEY for a release."
fi
