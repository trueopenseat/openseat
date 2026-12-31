#!/usr/bin/env bash
# Builds the image to try the Hub: TESTING ONLY, content is not isolated.
#
#   openseat-hub-testing_<version>_amd64.image.tar.gz
#       The image, as `docker save` writes it and gzip compresses it, with
#       its checksum beside it in <file>.sha256. `docker load` reads it.
#
# The image is packaging/container/Containerfile: Ubuntu 24.04 pinned by
# digest, tini, Python 3.12, the pinned uv of the package, the Hub, the
# client and openseat-mix from the release build, and
# packaging/container/hub.toml. Its tag is
# openseat-hub-testing:<version>. Nothing is pushed to a registry.
#
# Usage: scripts/build-image.sh [--bin <dir>] [--out <dir>]
#
#   --bin <dir>   Where the release binaries openseat-hub, openseat and
#                 openseat-mix are.
#                 Default: target/release, or $CARGO_TARGET_DIR/release.
#                 Build them first, with scripts/build-release.sh or with
#                 `cargo build --release --locked -p openseat-hub
#                 -p openseat-cli -p openseat-mix`.
#   --out <dir>   Where the archive goes. Default: target/dist.
#
# Environment:
#   OPENSEAT_RELEASE_VERSION  As for scripts/build-release.sh: the version
#                 the binaries were built under, if not Cargo.toml's.
#
# Run it on x86_64 with docker and its BuildKit builder. Needs curl,
# sha256sum, tar, gzip and strip. scripts/test-image.sh tests the image.
set -euo pipefail

die() {
    echo "build-image: $*" >&2
    exit 1
}

root="$(cd "$(dirname "$0")/.." && pwd)"
bin=""
out=""
while [ $# -gt 0 ]; do
    case "$1" in
    --bin)
        [ $# -ge 2 ] || die "--bin needs a directory"
        bin="$2"
        shift
        ;;
    --out)
        [ $# -ge 2 ] || die "--out needs a directory"
        out="$2"
        shift
        ;;
    -h | --help)
        sed -n '2,29p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    *) die "unknown argument '$1'; see --help" ;;
    esac
    shift
done

cd "$root"
for tool in docker curl sha256sum tar gzip strip; do
    command -v "$tool" >/dev/null || die "'$tool' is needed and was not found"
done
[ "$(uname -m)" = "x86_64" ] || die "this script builds for x86_64 only; this machine is $(uname -m)"

# The uv of the package: its version, archive, checksum and address are
# read from scripts/build-release.sh, so that the two never differ.
eval "$(grep -E '^UV_(VERSION|ARCHIVE|SHA256|URL)=' scripts/build-release.sh)"
if [ -z "${UV_VERSION:-}" ] || [ -z "${UV_SHA256:-}" ] || [ -z "${UV_URL:-}" ]; then
    die "the pinned uv was not found in scripts/build-release.sh"
fi

version="$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml)"
[ -n "$version" ] || die "no version found in [workspace.package] of Cargo.toml"
if [ -n "${OPENSEAT_RELEASE_VERSION:-}" ]; then
    version="$OPENSEAT_RELEASE_VERSION"
fi

bin="${bin:-${CARGO_TARGET_DIR:-$root/target}/release}"
out="${out:-$root/target/dist}"
for name in openseat-hub openseat; do
    [ -x "$bin/$name" ] || die "$bin/$name is missing; build the release binaries first"
    reported="$("$bin/$name" --version | awk '{print $NF}')"
    [ "$reported" = "$version" ] ||
        die "$bin/$name reports version $reported, not $version; it is stale or was built for another version"
    # As in scripts/build-release.sh: no test-only hooks in what is shipped.
    if grep -qa 'OPENSEAT-TESTING-HOOKS-PRESENT' "$bin/$name"; then
        die "$bin/$name contains test-only hooks (the marker OPENSEAT-TESTING-HOOKS-PRESENT)"
    fi
done

# It reports no version: it is run by the Hub of its own release alone.
[ -x "$bin/openseat-mix" ] || die "$bin/openseat-mix is missing; build the release binaries first"

work="$(mktemp -d "${TMPDIR:-/tmp}/openseat-image.XXXXXX")"
trap 'rm -rf "$work"' EXIT
context="$work/context"
mkdir -p "$context" "$out"
out="$(cd "$out" && pwd)"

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

# --- 1. the build context: binaries, uv, configuration ---------------------
install -m 0755 "$bin/openseat-hub" "$context/openseat-hub"
install -m 0755 "$bin/openseat" "$context/openseat"
install -m 0755 "$bin/openseat-mix" "$context/openseat-mix"
strip --strip-unneeded "$context/openseat-hub" "$context/openseat" "$context/openseat-mix"
curl --fail --location --silent --show-error --retry 3 -o "$work/$UV_ARCHIVE" "$UV_URL"
echo "${UV_SHA256}  $work/$UV_ARCHIVE" | sha256sum --check --status ||
    die "the downloaded $UV_ARCHIVE does not have the pinned SHA-256 $UV_SHA256"
mkdir -p "$work/uv"
tar -xzf "$work/$UV_ARCHIVE" -C "$work/uv" --strip-components=1 --no-same-owner
install -m 0755 "$work/uv/uv" "$context/uv"
[ "$("$context/uv" --version | awk '{print $2}')" = "$UV_VERSION" ] ||
    die "the unpacked uv does not report version $UV_VERSION"
install -m 0644 packaging/container/hub.toml "$context/hub.toml"

# --- 2. the image -----------------------------------------------------------
tag="openseat-hub-testing:$version"
DOCKER_BUILDKIT=1 docker build --pull --platform linux/amd64 \
    --build-arg "VERSION=$version" \
    --file packaging/container/Containerfile --tag "$tag" "$context"

# --- 3. the archive and its checksum ----------------------------------------
archive="openseat-hub-testing_${version}_amd64.image.tar.gz"
docker save "$tag" | gzip -9 -n >"$out/$archive"
(cd "$out" && sha256sum "$archive" >"$archive.sha256")

echo "Image $tag."
echo "Archive in $out:"
echo "  $archive ($(($(stat -c %s "$out/$archive") / 1024 / 1024)) MiB)"
echo "  $archive.sha256"
echo "TESTING ONLY: content is not isolated. Test it with scripts/test-image.sh $tag"
