#!/usr/bin/env bash
# Builds and checks the site of one version, as the workflow does.
#
#   SITE_TOOLS=<dir with zola and lychee> SITE_BASE_URL=<address> \
#     site/build.sh <version> <out>
#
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

cargo xtask site --version "$version" --site-root "$ROOT"

"$SITE_TOOLS/zola" --root site build --base-url "$BASE" --output-dir "$out/$version" --force

# The search index, for the pages of this version.
"$SITE_TOOLS/pagefind" --site "$out/$version"

# The root of the site, until the versions exist.
# TEMPORARY: S6 (the versions) replaces these two pages with the version
# list, the redirect to the newest release and the root 404 that names
# every version. Until then only `dev` exists, so the root sends there.
csp="default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'self'; form-action 'self'"
{
  cat <<HTML
<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="$csp">
<meta http-equiv="refresh" content="0; url=dev/">
<link rel="canonical" href="${ROOT}dev/">
<title>OpenSeat documentation</title>
</head>
<body>
<main>
<h1>OpenSeat documentation</h1>
<p>Go to the <a href="dev/">documentation of the development version</a>.</p>
</main>
</body>
</html>
HTML
} >"$out/index.html"
{
  cat <<HTML
<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="$csp">
<title>Page not found</title>
</head>
<body>
<main>
<h1>Page not found</h1>
<p>There is no such page. The documentation is at <a href="${ROOT}dev/">${ROOT}dev/</a>.</p>
</main>
</body>
</html>
HTML
} >"$out/404.html"

# Offline check of every link and fragment: an address of this version is
# read from the built files; an address of another version is skipped.
"$SITE_TOOLS/lychee" --offline --no-progress --include-fragments \
  --index-files index.html \
  --remap "$BASE_RE file://$out/$version/" \
  --exclude "$ROOT_RE" \
  "$out/$version/**/*.html" "$out/index.html" "$out/404.html"
