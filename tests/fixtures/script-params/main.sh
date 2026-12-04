#!/bin/bash
# Prints the value of each parameter the run got, one line each. A bash
# variable holds text only, so each has the type `string`.
set -eu
echo "OPENSEAT_FIXTURE script-params"
for name in region year rate draft day; do
  variable="OPENSEAT_PARAM_$name"
  echo "param $name=${!variable-unset} (string)"
done
echo "variant=[${OPENSEAT_VARIANT-unset}]"
