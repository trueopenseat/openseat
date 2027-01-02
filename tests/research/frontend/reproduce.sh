#!/usr/bin/env bash
# M11: whether machines build the same bytes.
#
#   reproduce.sh build <name of this machine> <dir>
#     builds into <dir>, prints and keeps in <dir>/sha.txt one line
#     `sha <name> <step> <sha256>` for each step
#   reproduce.sh compare <sha.txt>...
#     prints `equal`, or the first step at which two differ, and ends with 1
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
steps="1-rustc.wasm 2-bindgen.wasm 2-bindgen.js 3-opt.wasm"
case "${1:-}" in
  build)
    name="${2:?a name for this machine}" out="${3:?a directory}"
    "$here/build.sh" --out "$out" | sed -n "s|^sha steps/|sha $name |p" > "$out.sha"
    mv "$out.sha" "$out/sha.txt"
    cat "$out/sha.txt"
    ;;
  compare)
    shift
    for step in $steps; do
      sums="$(cat "$@" | awk -v step="$step" '$3 == step { print $4 }')"
      if [ "$(wc -l <<< "$sums")" -ne "$#" ]; then
        echo "compare: $step is missing from a file" >&2; exit 2
      fi
      if [ "$(sort -u <<< "$sums" | wc -l)" -ne 1 ]; then
        echo "differs first at $step"
        cat "$@" | awk -v step="$step" '$3 == step'
        exit 1
      fi
    done
    echo equal
    ;;
  *) echo "usage: reproduce.sh build <name> <dir> | compare <sha.txt>..." >&2; exit 2 ;;
esac
