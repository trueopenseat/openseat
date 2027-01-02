#!/usr/bin/env bash
# Whether `dashboard.yml` has something to build: `relevant=true` or `relevant=false`
# in the output of the step. For a pull request HEAD is its merge into the base, so
# the change is that against the first parent. Every other event builds.
#
# The list is that of the workflow's `push`; a test compares the two.
set -euo pipefail

inputs=(
  ":(glob)dashboard/**"
  ":(glob,exclude)dashboard/src/**"
  ":(glob)crates/openseat-types/**"
  ":(glob)crates/openseat-hub/dashboard/rust/**"
  ":(glob)crates/openseat-hub/dashboard/*.css"
  ":(glob)xtask/**"
  ":(glob)scripts/dashboard-*.sh"
  ":(glob)Cargo.toml"
  ":(glob)rust-toolchain.toml"
  ":(glob).github/workflows/dashboard.yml"
)

relevant=true
if [ "${GITHUB_EVENT_NAME:?}" = pull_request ]; then
  # Without a second parent this is not the merge, and the comparison would be of
  # the last commit alone.
  git rev-parse --quiet --verify "HEAD^2^{commit}" >/dev/null || {
    echo "dashboard-changes: HEAD is not the merge of a pull request" >&2
    exit 1
  }
  status=0
  git diff --quiet --no-ext-diff --no-textconv "HEAD^1" HEAD -- "${inputs[@]}" || status=$?
  case "$status" in
    0) relevant=false ;;
    1) ;;
    *) exit "$status" ;;
  esac
fi
echo "relevant=$relevant" | tee -a "${GITHUB_OUTPUT:?}"
