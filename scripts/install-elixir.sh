#!/usr/bin/env bash
# Installs the Elixir that the tests of Elixir builds use, for CI:
#
#   sudo scripts/install-elixir.sh /opt/openseat-elixir
#
# Erlang, Elixir, Hex, Rebar, esbuild and tailwind, each at a fixed version
# with its SHA-256, into `erlang`, `elixir`, `mix` and `tools` of the directory,
# which must not exist. It prints the variables of the tests, one on each line:
#
#   sudo scripts/install-elixir.sh /opt/openseat-elixir >> "$GITHUB_ENV"
#
# Erlang is the build of the Hex project for Ubuntu 24.04 on x86_64, which
# is also what the action erlef/setup-beam installs; Hex and Rebar come from
# there too, and Elixir is the release of its own project. esbuild and tailwind
# are the programs that the packages of those names would download; the versions
# are those that `config/config.exs` of tests/fixtures/elixir-phoenix asks for.
set -euo pipefail

ERLANG_VERSION=27.3.4.21
ERLANG_SHA256=da3b1eb484a6479744893d38409616831f6e99f6755aee392c15c7481d53085a
ELIXIR_VERSION=1.18.4
ELIXIR_SHA256=5be18f35e329f7c5914a80dd9f323d7bbb144616df1ed16f6f0862a1900b4bb5
HEX_VERSION=2.8.0
HEX_SHA256=cd545ce7080629cebe6c8a55876d3a47589339b714dc065a291ab195f182940d
REBAR_VERSION=3.28.0
REBAR_SHA256=459a08cdac70b1ada8de5a6ba2023a70df3e7abcfde5a7c315120bae773fc3fe
ESBUILD_VERSION=0.25.4
ESBUILD_SHA256=387f77dd2ed4f66ab2b02150943554c6131431a7df36a62191112ec21453f009
TAILWIND_VERSION=4.3.3
TAILWIND_SHA256=dc61b3ac6b8c9ca874c0cc4c57b2409791a64c5540404ca5f5367360babc313a

die() { echo "install-elixir: $*" >&2; exit 1; }

[ "$#" = 1 ] || die "name one directory"
case "$1" in /*) dir=$1 ;; *) die "$1 is not an absolute path" ;; esac
[ ! -e "$dir" ] || die "$dir exists: name another directory, or remove this one first if an earlier run made it"
[ "$(uname -m)" = x86_64 ] || die "only x86_64 is pinned here"
umask 022

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

get() { # file, SHA-256, address
  curl -LsSf --retry 5 -o "$work/$1" "$3"
  echo "$2  $work/$1" | sha256sum --check --quiet >&2 || die "$3 is not what was pinned"
}
get erlang.tar.gz "$ERLANG_SHA256" \
  "https://builds.hex.pm/builds/otp/amd64/ubuntu-24.04/OTP-$ERLANG_VERSION.tar.gz"
get elixir.zip "$ELIXIR_SHA256" \
  "https://github.com/elixir-lang/elixir/releases/download/v$ELIXIR_VERSION/elixir-otp-27.zip"
# The directories of these two are the oldest Elixir a file is for.
get "hex-$HEX_VERSION.ez" "$HEX_SHA256" \
  "https://builds.hex.pm/installs/1.18.0/hex-$HEX_VERSION-otp-27.ez"
get rebar3 "$REBAR_SHA256" \
  "https://builds.hex.pm/installs/1.18.3/rebar3-$REBAR_VERSION-otp-27"
get esbuild.tgz "$ESBUILD_SHA256" \
  "https://registry.npmjs.org/@esbuild/linux-x64/-/linux-x64-$ESBUILD_VERSION.tgz"
get tailwindcss "$TAILWIND_SHA256" \
  "https://github.com/tailwindlabs/tailwindcss/releases/download/v$TAILWIND_VERSION/tailwindcss-linux-x64"

mkdir -p "$dir/erlang" "$dir/mix" "$dir/tools"
tar -xzf "$work/esbuild.tgz" -C "$work" package/bin/esbuild
install -m 0755 "$work/package/bin/esbuild" "$dir/tools/esbuild-$ESBUILD_VERSION"
# Not run here: `tailwindcss --version` is a build that does not end.
install -m 0755 "$work/tailwindcss" "$dir/tools/tailwindcss-$TAILWIND_VERSION"
tar -xzf "$work/erlang.tar.gz" -C "$dir/erlang" --strip-components=1 --no-same-owner
(cd "$dir/erlang" && ./Install -minimal "$dir/erlang") >&2
unzip -q "$work/elixir.zip" -d "$dir/elixir"

# Mix puts each where it looks for it (EL-29), and asks no server for a file
# that is given.
mix() {
  env -i "HOME=$work" "PATH=$dir/elixir/bin:$dir/erlang/bin:/usr/bin:/bin" \
    LANG=C.UTF-8 HEX_OFFLINE=1 "MIX_HOME=$dir/mix" "$dir/elixir/bin/elixir" -S mix "$@" >&2
}
mix archive.install "$work/hex-$HEX_VERSION.ez" --force
mix local.rebar rebar3 "$work/rebar3" --force
mix hex.info
chmod -R go+rX "$dir"

echo "OPENSEAT_TEST_ELIXIR=$dir/elixir/bin/elixir"
echo "OPENSEAT_TEST_ERLANG=$dir/erlang"
echo "OPENSEAT_TEST_MIX_HOME=$dir/mix"
echo "OPENSEAT_TEST_ESBUILD=$dir/tools/esbuild-$ESBUILD_VERSION"
echo "OPENSEAT_TEST_TAILWIND=$dir/tools/tailwindcss-$TAILWIND_VERSION"
