#!/usr/bin/env bash
# Builds the probe, as §2.1 of the frontend design builds the dashboard.
#
#   build.sh [--package app|reflect] [--features <list>] [--leptos <version>]
#            [--no-remap] [--cfg <name>] --out <dir>
#
# The features of `app` are `list` unless the option says others; an empty list
# is the shell without a screen. The output of each step stays in <dir>/steps,
# and the files that the page loads in <dir>/site. `--leptos` builds a copy of
# the workspace with that version and a lock of its own. `--no-remap` leaves the
# paths of the builder in, to see the check for them fail. `--cfg` sets one more
# flag of the compiler, to compare with.
#
# The target directory is CARGO_TARGET_DIR, or `target` here.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
package=app features=list leptos="" remap=1 cfg="" out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --package) package="$2"; shift 2 ;;
    --features) features="$2"; shift 2 ;;
    --leptos) leptos="$2"; shift 2 ;;
    --no-remap) remap=""; shift ;;
    --cfg) cfg="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    *) echo "build.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done
: "${out:?usage: build.sh [--package p] [--features list] [--leptos version] --out dir}"
target="${CARGO_TARGET_DIR:-$here/target}"
mkdir -p "$target" "$out"
target="$(cd "$target" && pwd)"
out="$(cd "$out" && pwd)"
export CARGO_TARGET_DIR="$target"

sha() { if command -v sha256sum > /dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) platform=x86_64-linux ;;
  Linux-aarch64) platform=aarch64-linux ;;
  Darwin-arm64) platform=aarch64-macos ;;
  *) echo "build.sh: no tools are pinned for this machine" >&2; exit 1 ;;
esac

# A value of tools.toml: value <tool>.<platform> <key>
value() {
  awk -v table="[$1]" -v key="$2" '
    /^\[/ { inside = ($0 == table); next }
    inside && $1 == key { sub(/^[^=]*= */, ""); gsub(/"/, ""); print; exit }' "$here/tools.toml"
}

# Fetches a tool once, checks the archive, and prints the tool's path.
tool() {
  local table="$1.$platform" url want member dir archive
  url="$(value "$table" url)" want="$(value "$table" sha256)" member="$(value "$table" member)"
  dir="$target/tools/$want"
  if [ ! -x "$dir/$member" ]; then
    rm -rf "$dir"; mkdir -p "$dir"
    archive="$dir/archive.tar.gz"
    curl --fail --silent --show-error --location --retry 3 --output "$archive" "$url"
    if [ "$(sha "$archive")" != "$want" ]; then
      echo "build.sh: $url does not have the SHA-256 of tools.toml" >&2
      rm -rf "$dir"; exit 1
    fi
    # On macOS `wasm-opt` loads the library beside it.
    case "$platform-$1" in
      aarch64-macos-binaryen) tar -xzf "$archive" -C "$dir" "$member" "${member%%/*}/lib/libbinaryen.dylib" ;;
      *) tar -xzf "$archive" -C "$dir" "$member" ;;
    esac
    rm "$archive"
  fi
  echo "$dir/$member"
}
bindgen="$(tool wasm-bindgen)"
opt="$(tool binaryen)"

workspace="$here"
locked=--locked
if [ -n "$leptos" ]; then
  workspace="$target/leptos-$leptos"
  rm -rf "$workspace"; mkdir -p "$workspace"
  cp -r "$here/app" "$here/reflect" "$here/Cargo.toml" "$here/Cargo.lock" "$here/rust-toolchain.toml" "$workspace/"
  sed -i.bak -E "s|^(leptos = \{ version = \")=[^\"]+|\1=$leptos|; s|\.\./\.\./\.\./\.\./crates|$root/crates|" "$workspace/app/Cargo.toml"
  # What this version needs changed in our sources, if anything.
  if [ -f "$here/leptos-$leptos.patch" ]; then
    patch -d "$workspace" -p1 < "$here/leptos-$leptos.patch" >&2
  fi
  locked=""
fi
cd "$workspace"

crate="$(sed -n '/^name = "wasm-bindgen"$/{n;s/version = "\(.*\)"/\1/p;}' Cargo.lock)"
if [ "$crate" != "$(value wasm-bindgen version)" ]; then
  echo "build.sh: the lock has wasm-bindgen $crate, tools.toml another" >&2; exit 1
fi

# FE-9: no path of the builder in the output. The last that fits a path counts.
flags=""
if [ -n "$remap" ]; then
  flags="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo"
  flags="$flags --remap-path-prefix=$(rustc --print sysroot)=rustc"
  flags="$flags --remap-path-prefix=$root=src"
  flags="$flags --remap-path-prefix=$target=target"
fi
if [ -n "$cfg" ]; then flags="$flags --cfg=$cfg"; fi
RUSTFLAGS="$flags" cargo build --release $locked --target wasm32-unknown-unknown \
  -p "$package" --features "$([ "$package" = app ] && echo "$features")" >&2

steps="$out/steps" site="$out/site"
rm -rf "$steps" "$site"; mkdir -p "$steps/bindgen" "$site"
cp "$target/wasm32-unknown-unknown/release/$package.wasm" "$steps/1-rustc.wasm"
"$bindgen" --target web --no-typescript --out-name app --out-dir "$steps/bindgen" "$steps/1-rustc.wasm"
mv "$steps/bindgen/app_bg.wasm" "$steps/2-bindgen.wasm"
mv "$steps/bindgen/app.js" "$steps/2-bindgen.js"
rmdir "$steps/bindgen"
"$opt" -Oz --strip-debug --strip-producers "$steps/2-bindgen.wasm" -o "$steps/3-opt.wasm"

cp "$steps/3-opt.wasm" "$site/app.wasm"
# The glue exports its own loader, and three classes of `wasm-streams`, which
# Leptos links and nothing here uses. start.js is in the same file and needs no
# export of them, so the file that is served has one export, the start.
sed -E 's/^export class /class /; /^export \{ initSync, __wbg_init as default \};$/d' "$steps/2-bindgen.js" \
  | cat - "$here/app/start.js" > "$site/app.js"
cp "$here/static/index.html" "$here/static/theme-init.js" "$site/"
cp "$root/dashboard/static/app.css" "$root/dashboard/static/tokens.css" "$site/"

for file in "$steps"/* "$site"/*; do
  echo "size ${file#"$out"/} $(wc -c < "$file" | tr -d ' ') $(gzip -9 -n -c "$file" | wc -c | tr -d ' ')"
  echo "sha ${file#"$out"/} $(sha "$file")"
done
