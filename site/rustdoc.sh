#!/usr/bin/env bash
# Builds the rustdoc of the workspace for one version of the site, with a
# bar at the top of every page that leads back to that version's documents.
#
#   SITE_BASE_URL=<address> site/rustdoc.sh <version> <commit> <out>
#
# <out> gets the contents of `target/doc` and a file `COMMIT`. This is the
# only place where the site compiles Rust: the workflow runs it in the job
# `rustdoc` and for a release whose cached rustdoc is gone, and never lets
# its failure stop the documents from being published.
#
# `RUSTDOC_ARGS` (default `--workspace`) says which crates, for a trial on a
# small part. `RUSTDOC_TARGET` is the build directory (default: a new one).
set -euo pipefail

version="${1:?usage: site/rustdoc.sh <version> <commit> <out>}"
commit="${2:?usage: site/rustdoc.sh <version> <commit> <out>}"
out="${3:?usage: site/rustdoc.sh <version> <commit> <out>}"

cd "$(dirname "$0")/.."
case "$commit" in
  *[!0-9a-f]* | "") echo "rustdoc.sh: the commit must be hexadecimal" >&2; exit 1 ;;
esac

eval "$(cargo xtask site-urls "$version")"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
sed -e "s|@BASE@|$BASE|g" -e "s|@VERSION@|$version|g" -e "s|@COMMIT@|${commit:0:12}|g" \
  site/rustdoc-bar.html.in >"$work/bar.html"

target="${RUSTDOC_TARGET:-$work/target}"
# shellcheck disable=SC2086
CARGO_TARGET_DIR="$target" RUSTDOCFLAGS="--html-before-content $work/bar.html" \
  cargo doc ${RUSTDOC_ARGS:---workspace} --no-deps --locked

rm -rf "$out"
mkdir -p "$out"
cp -r "$target/doc/." "$out/"
echo "$commit" >"$out/COMMIT"
