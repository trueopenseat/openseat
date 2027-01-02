#!/usr/bin/env bash
# M12: whether an output holds a path of the machine that built it, or the year.
#
#   checks/traces.sh <an output of build.sh>
#
# It prints a line for each thing it finds, and then ends with 1.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
out="${1:?usage: checks/traces.sh <an output of build.sh>}"
found=0
look() { # <what it is> <text>
  for file in steps/3-opt.wasm site/app.js; do
    local hits
    hits="$({ grep -aoF -- "$2" "$out/$file" || true; } | wc -l | tr -d ' ')"
    if [ "$hits" != 0 ]; then
      echo "trace $file holds $1 $hits times"
      found=1
    fi
  done
}
look "the home directory" "$HOME/"
look "the Cargo home" "${CARGO_HOME:-$HOME/.cargo}/"
look "the toolchain" "$(cd "$here" && rustc --print sysroot)/"
look "the checkout" "$(cd "$here/../../.." && pwd)/"
look "the target directory" "$(cd "${CARGO_TARGET_DIR:-$here/target}" && pwd)/"
look "the year" "$(date +%Y)"
[ "$found" = 0 ] && echo "no trace of the builder"
exit "$found"
