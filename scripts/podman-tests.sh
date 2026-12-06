#!/bin/sh
# The tests of the `podman` kind that need a real Podman (piece 4.3-F):
# the Hub, the test and the static shim built with the cargo of the user
# that ran sudo, the host set-up as the Hub prints it, the test image, the
# conformance suite on the kind, and the checks of
# tests/research/podman-43f.sh. Run as root on a disposable host (the CI
# job `podman` does):
#
#   sudo scripts/podman-tests.sh [SECTION...]
#
# The sections are those of tests/research/podman-43f.sh. Without Podman
# the exec crate's `podman_conformance` test skips, saying so, and
# `podman_fake` covers what a fake runtime can.
set -eu
exec "$(dirname "$0")/../tests/research/podman-43f.sh" "$@"
