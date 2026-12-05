#!/bin/sh
# What the research workflow runs: the experiments a design waits on now.
# Now: the answers of Podman's API that piece 4.3-C's tests read. Step 0b
# is `podman-step0b.sh`, run by pointing this file back at it.
set -eu
exec "$(dirname "$0")/record-podman-fixtures.sh"
