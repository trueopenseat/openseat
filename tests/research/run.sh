#!/bin/sh
# What the research workflow runs: the experiments a design waits on now.
set -eu
exec "$(dirname "$0")/podman-step0b.sh"
