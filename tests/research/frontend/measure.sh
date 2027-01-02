#!/usr/bin/env bash
# Sizes of the probe's variants and the projection for the whole dashboard (M6
# to M8). `total` is what the first screen loads, each file gzipped: the page,
# the theme's script, app.js, the two style sheets and the module.
#
#   measure.sh [--leptos <version>] <dir>
#
# The builds stay in <dir>, one directory for each variant.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
source="$here/../../../dashboard/src"
leptos=()
if [ "${1:-}" = --leptos ]; then
  leptos=(--leptos "$2"); shift 2
fi
out="${1:?usage: measure.sh [--leptos <version>] <dir>}"
mkdir -p "$out"

# The lines of a file from the one that begins with $2 up to the one before $3.
lines() {
  awk -v from="$2" -v to="$3" 'index($0, from) == 1 { on = 1 } index($0, to) == 1 { on = 0 } on { n++ } END { print n + 0 }' "$1"
}
list_lines="$(lines "$source/screens.ts" "// ---- the list" "// ---- a space")"
log_lines="$(lines "$source/screens.ts" "// A log as the page draws it" "// ---- the route")"
form_lines="$(wc -l < "$source/settings.ts" | tr -d ' ')"
screens_lines=0
for file in "$source"/*.ts; do
  case "${file##*/}" in
    api.ts | dom.ts | main.ts | session.ts | text.ts) ;;
    *) screens_lines=$((screens_lines + $(wc -l < "$file"))) ;;
  esac
done
ported_lines=$((list_lines + log_lines + form_lines))
rest_lines=$((screens_lines - ported_lines))

declare -A total module
printf '%-10s %12s %12s %12s\n' variant module "gzip -9" total
measure() { # <name> <features>
  "$here/build.sh" "${leptos[@]}" --features "$2" --out "$out/$1" > "$out/$1.log" 2> "$out/$1.err" \
    || { tail -30 "$out/$1.err" >&2; exit 1; }
  local raw
  raw="$(awk '$1 == "size" && $2 == "site/app.wasm" { print $3 }' "$out/$1.log")"
  module[$1]="$(awk '$1 == "size" && $2 == "site/app.wasm" { print $4 }' "$out/$1.log")"
  total[$1]="$(awk '$1 == "size" && $2 ~ /^site\// { n += $4 } END { print n }' "$out/$1.log")"
  printf '%-10s %12d %12d %12d\n' "$1" "$raw" "${module[$1]}" "${total[$1]}"
}
measure plain ""
measure types types
measure zone-only types,zone-only
measure cron cron
measure zone zone
measure list list
measure log sample-log
measure form sample-form
measure all list,sample-log,sample-form

grow() { echo $((total[$1] - total[$2])); }
echo
echo "openseat-types adds $(grow types plain) bytes"
echo "the zone data and its look-up add $(grow zone-only types) bytes, the five fields of a schedule with it $(grow cron types)"

# Per line of the TypeScript, in thousandths of a byte. The base has the types
# in it, because every screen uses them.
base=${total[types]}
list_k=$(($(grow list types) * 1000 / list_lines))
log_k=$(($(grow log types) * 1000 / log_lines))
form_k=$(($(grow form types) * 1000 / form_lines))
all_k=$(($(grow all types) * 1000 / ported_lines))
echo "the list adds $(grow list types) bytes for $list_lines lines, the log $(grow log types) for $log_lines, the form $(grow form types) for $form_lines"
echo "the three together add $(grow all types) bytes for $ported_lines lines; $rest_lines lines of screens are not ported"
project() { # <what> <k>
  echo "projection with $1 ($(($2 / 1000)) bytes a line): $(((total[all] * 1000 + $2 * rest_lines) / 1000)) bytes"
}
sorted="$(printf '%s\n' "$list_k" "$log_k" "$form_k" | sort -n)"
echo "base $base bytes, with the three screens ${total[all]}"
project "the smallest growth" "$(sed -n 1p <<< "$sorted")"
project "the median growth" "$(sed -n 2p <<< "$sorted")"
project "the largest growth, which decides" "$(sed -n 3p <<< "$sorted")"
project "the growth of the three together" "$all_k"
classic="$here/../../../crates/openseat-hub/dashboard"
echo "for comparison, the classic dashboard, whole: $(for f in "$classic"/*.*; do gzip -9 -n -c "$f" | wc -c; done | awk '{ n += $1 } END { print n }') bytes"
