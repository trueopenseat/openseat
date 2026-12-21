#!/usr/bin/env bash
# Builds and checks the site of one version, as the workflow does.
#
#   SITE_TOOLS=<dir with zola and lychee> SITE_BASE_URL=<address> \
#     site/build.sh <version> <out>
#
# `SITE_RUSTDOC_DIR` (the built rustdoc) and `SITE_API_IN` (set for a version
# that publishes no API documentation: the version that does) are optional.
# The pages of the version are written to <out>/<version>. `SITE_BASE_URL`
# is the site's address, with or without a final slash.
set -euo pipefail

version="${1:?usage: site/build.sh <version> <out>}"
out="${2:?usage: site/build.sh <version> <out>}"
: "${SITE_TOOLS:?SITE_TOOLS must name the directory that holds zola, pagefind and lychee}"

mkdir -p "$out"
out="$(cd "$out" && pwd)"
SITE_TOOLS="$(cd "$SITE_TOOLS" && pwd)"
cd "$(dirname "$0")/.."

if [ ! -e site/themes/site-theme/theme.toml ]; then
  echo "site/themes/site-theme is empty. Run: git submodule update --init site/themes/site-theme" >&2
  exit 1
fi

# The address first, so that a bad one stops the build before any work.
urls="$(cargo xtask site-urls "$version")"
eval "$urls"

# The rustdoc of this version, if there is one (see site/rustdoc.sh). Its
# absence is not a failure: the Rust API page says so. Only `dev` and the
# newest release publish it: for another version the workflow sets
# `SITE_API_IN` to the version that does, and the page says so and links
# there; no rustdoc is used.
rust_args=()
rustdoc=""
if [ -n "${SITE_API_IN:-}" ]; then
  rust_args=(--api-in "$SITE_API_IN")
elif [ -n "${SITE_RUSTDOC_DIR:-}" ] && [ -f "$SITE_RUSTDOC_DIR/COMMIT" ]; then
  rustdoc="$(cd "$SITE_RUSTDOC_DIR" && pwd)"
  rust_args=(--rust-dir "$rustdoc")
fi

cargo xtask site --version "$version" --site-root "$ROOT" "${rust_args[@]}"

"$SITE_TOOLS/zola" --root site build --base-url "$BASE" --output-dir "$out/$version" --force

# The search index, for the pages of this version.
"$SITE_TOOLS/pagefind" --site "$out/$version"

# The rustdoc goes in after the search index: it is not part of the search.
if [ -n "$rustdoc" ]; then
  mkdir -p "$out/$version/api"
  cp -r "$rustdoc/." "$out/$version/api/"
  rm -f "$out/$version/api/COMMIT"
fi

# Offline check of every link and fragment: an address of this version is
# read from the built files; an address of another version is skipped.
"$SITE_TOOLS/lychee" --offline --no-progress --include-fragments \
  --index-files index.html \
  --remap "$BASE_RE file://$out/$version/" \
  --exclude "$ROOT_RE" \
  --exclude-path "$out/$version/api" \
  "$out/$version/**/*.html"
