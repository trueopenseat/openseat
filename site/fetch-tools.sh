#!/usr/bin/env bash
# Downloads the tools of site/tools.toml into <dir>: each archive into a new
# empty directory, its SHA-256 checked, its binary taken out, and its
# `--version` required to print the pinned version.
#
#   site/fetch-tools.sh <dir>
set -euo pipefail

dir="${1:?usage: site/fetch-tools.sh <dir>}"
cd "$(dirname "$0")/.."
mkdir -p "$dir"
dir="$(cd "$dir" && pwd)"

tools="$(cargo xtask site-tools)"
while IFS=$'\t' read -r name version url sha member; do
  [ -n "$name" ] || continue
  work="$(mktemp -d "$dir/dl.XXXXXX")"
  curl --silent --show-error --fail --location --retry 3 -o "$work/archive.tar.gz" "$url"
  echo "$sha  $work/archive.tar.gz" | sha256sum --check --status \
    || { echo "fetch-tools: the SHA-256 of $name does not match site/tools.toml" >&2; exit 1; }
  # Take out the one member, without its directories.
  depth="$(awk -F/ '{print NF-1}' <<<"$member")"
  tar -xzf "$work/archive.tar.gz" -C "$work" --strip-components="$depth" "$member"
  install -m 0755 "$work/$(basename "$member")" "$dir/$name"
  rm -rf "$work"
  "$dir/$name" --version | grep -qF "$version" \
    || { echo "fetch-tools: $name --version does not print $version" >&2; exit 1; }
  echo "$name $version"
done <<<"$tools"
