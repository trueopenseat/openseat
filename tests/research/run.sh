#!/bin/sh
# What the research workflow runs: the experiments a design waits on now.
# Now: Step 0b, with the host set-up of piece 4.3-E as the Hub prints it
# (sections V to ZU of podman-step0b.sh, all of them, in order). The
# answers of Podman's API that piece 4.3-C's tests read are recorded by
# record-podman-fixtures.sh; point this file back at it to record them
# again.
set -eu
exec "$(dirname "$0")/podman-step0b.sh"
