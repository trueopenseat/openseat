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
# The sections are those of tests/research/podman-43f.sh; MOVE (piece
# 4.3-K) also builds the helper and the Hub's test `e2e_move`, starts the
# helper as a transient unit and moves a space with data between a
# `systemd` and the `podman` backend of one Hub and back. NEUTRAL (piece
# 4.3-L) runs the neutral suite of the Hub with OPENSEAT_TEST_BACKEND=podman,
# one test at a time, and CUJ runs CUJ-C3 through a running Hub (the Hub's
# test `e2e_images`). VOLUMES (GX4) runs the volumes of galaxies, and raises
# a set-up of before volumes with an app running. Without Podman
# the exec crate's `podman_conformance` test skips, saying so, and
# `podman_fake` covers what a fake runtime can.
set -eu
exec "$(dirname "$0")/../tests/research/podman-43f.sh" "$@"
