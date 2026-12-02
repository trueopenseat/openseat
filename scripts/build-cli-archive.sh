#!/usr/bin/env bash
# Builds the archive of the client alone, for the machine it runs on:
#
#     openseat-<version>-<target>.tar.gz        openseat (openseat.exe on
#                                               Windows), LICENSE, NOTICE,
#                                               README.md
#     openseat-<version>-<target>.tar.gz.sha256
#
# Usage: scripts/build-cli-archive.sh [--out DIR]     (default target/dist-cli)
#
# Runs on Linux, macOS and Windows (Git Bash). The client is built for the
# machine's own target and run once before it is packed.
# scripts/build-release.sh makes the same archive for x86_64 Linux together
# with the package; this script is for the other platforms.
set -euo pipefail

die() {
    echo "build-cli-archive: $*" >&2
    exit 1
}

out=target/dist-cli
while [ $# -gt 0 ]; do
    case "$1" in
    --out)
        [ $# -ge 2 ] || die "--out needs a directory"
        out=$2
        shift 2
        ;;
    *) die "unknown argument: $1" ;;
    esac
done

cd "$(dirname "$0")/.."
version="$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml)"
[ -n "$version" ] || die "no version in Cargo.toml"
target="$(rustc -vV | sed -n 's/^host: //p')"
[ -n "$target" ] || die "rustc does not name its host target"
case "$target" in
*windows*) program=openseat.exe ;;
*) program=openseat ;;
esac

cargo build --release --locked -p openseat-cli
built="target/release/$program"
[ -f "$built" ] || die "$built was not built"
said="$("$built" --version)"
case "$said" in
*"$version"*) ;;
*) die "the client says \"$said\", not version $version" ;;
esac

name="openseat-${version}-${target}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/$name" "$out"
cp "$built" "$work/$name/$program"
cp LICENSE NOTICE README.md "$work/$name/"
archive="$out/$name.tar.gz"
rm -f "$archive" "$archive.sha256"
tar -C "$work" -czf "$archive" "$name"

cd "$out"
if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$name.tar.gz" >"$name.tar.gz.sha256"
else
    shasum -a 256 "$name.tar.gz" >"$name.tar.gz.sha256"
fi
echo "build-cli-archive: $archive ($said)"
