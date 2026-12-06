#!/bin/sh
# What the research workflow runs: one experiment a design waits on, by
# the name of its script here.
#   podman-step0b.sh           Step 0b, with the host set-up of piece 4.3-E
#                              as the Hub prints it (sections V to ZU, all
#                              of them, in order). The default.
#   record-podman-fixtures.sh  The answers of Podman's API that piece
#                              4.3-C's tests read.
#   podman-43f.sh              The checks of piece 4.3-F that need a real
#                              Podman (the `podman` kind itself).
set -eu
script=${1:-podman-step0b.sh}
case $script in
  podman-step0b.sh | record-podman-fixtures.sh | podman-43f.sh) ;;
  *)
    echo "run.sh: no experiment is called '$script'" >&2
    exit 2
    ;;
esac
exec "$(dirname "$0")/$script"
