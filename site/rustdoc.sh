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
# Source pages (`src/`) stay: the stable rustdoc has no flag to drop them
# (`--html-no-source` needs nightly; `#![doc(html_no_source)]` would be an
# edit of every crate).
#
# `RUSTDOC_ARGS` (default `--workspace`) says which crates, for a trial on a
# small part. `RUSTDOC_TARGET` is the build directory (default: a new one).
set -euo pipefail

version="${1:?usage: site/rustdoc.sh <version> <commit> <out>}"
commit="${2:?usage: site/rustdoc.sh <version> <commit> <out>}"
out="${3:?usage: site/rustdoc.sh <version> <commit> <out>}"

# <out> may be relative to where the script was started.
mkdir -p "$(dirname "$out")"
out="$(cd "$(dirname "$out")" && pwd)/$(basename "$out")"

cd "$(dirname "$0")/.."
case "$commit" in
  *[!0-9a-f]* | "") echo "rustdoc.sh: the commit must be hexadecimal" >&2; exit 1 ;;
esac

eval "$(cargo xtask site-urls "$version")"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
# A value put into a sed replacement must not act as one: escape \, & and |.
esc() { printf '%s' "$1" | sed -e 's/[\\&|]/\\&/g'; }
sed -e "s|@BASE@|$(esc "$BASE")|g" -e "s|@VERSION@|$(esc "$version")|g" -e "s|@COMMIT@|$(esc "${commit:0:12}")|g" \
  site/rustdoc-bar.html.in >"$work/bar.html"
cp site/rustdoc-bar.css "$work/bar.css"

target="${RUSTDOC_TARGET:-$work/target}"
# shellcheck disable=SC2086
CARGO_TARGET_DIR="$target" RUSTDOCFLAGS="--html-before-content $work/bar.html --extend-css $work/bar.css" \
  cargo doc ${RUSTDOC_ARGS:---workspace} --no-deps --locked

rm -rf "$out"
mkdir -p "$out"
cp -r "$target/doc/." "$out/"
echo "$commit" >"$out/COMMIT"
