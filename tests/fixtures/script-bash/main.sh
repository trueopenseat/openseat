#!/bin/bash
# A script that runs to completion. It has no environment of its own.
set -eu
echo "OPENSEAT_FIXTURE script-bash"
echo "run ${OPENSEAT_RUN:-}"
echo "space ${OPENSEAT_SPACE:-}"
echo "home ${HOME:-}"
