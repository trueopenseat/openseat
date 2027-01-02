#!/usr/bin/env bash
# Whether a folder holds the built files of the dashboard and nothing else, each a
# plain file, so that an upload of it takes nothing from elsewhere along.
#
#   scripts/dashboard-files.sh DIR
set -euo pipefail

dir="$1"
fail() {
  echo "dashboard-files: $*" >&2
  exit 1
}

[ -d "$dir" ] || fail "$dir is not there"
[ "$(realpath "$dir")" = "$dir" ] || fail "there is a link in $dir"
for name in app.js app.wasm index.html manifest.toml theme-init.js; do
  [ -f "$dir/$name" ] || fail "$name is not there"
done
other="$(find "$dir" -mindepth 1 ! \( -type f -links 1 \( \
  -path "$dir/app.js" -o -path "$dir/app.wasm" -o -path "$dir/index.html" \
  -o -path "$dir/manifest.toml" -o -path "$dir/theme-init.js" \) \) -print)"
[ -z "$other" ] || fail "not a plain file of ours: $other"
