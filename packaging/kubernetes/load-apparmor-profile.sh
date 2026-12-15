#!/bin/sh
# Loads the AppArmor profiles of True Open Seat Hub's content pods on THIS
# node, and labels the node, as the design's C49 asks (the operator's step,
# Q110). Run it as root on every node that may run content pods, again
# after the node reboots (a loaded profile does not survive a reboot) or
# when the chart carries a new profile version:
#
#   sudo ./load-apparmor-profile.sh --node NODE_NAME [FILE...]
#
# Without FILE it loads every `openseat-content-<n>.apparmor` beside this
# script. `--node NAME` labels the node `apparmor.openseat.io/<profile>=loaded`
# with kubectl (`--kubeconfig FILE`, or the KUBECONFIG of the environment:
# plain `sudo` drops it, so use `sudo -E` or `--kubeconfig`); without it nothing is
# labelled and the script says so. `--unload` removes the profiles and the
# labels. The profile needs apparmor_parser 3.0 or later: with 2.13 (Ubuntu
# 20.04, Debian 11) it is refused and the node must not be labelled.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
node=
unload=no
kubeconfig=
files=
while [ $# -gt 0 ]; do
    case "$1" in
    --node) node=${2:?--node needs a node name}; shift 2 ;;
    --kubeconfig) kubeconfig=${2:?--kubeconfig needs a file}; shift 2 ;;
    --unload) unload=yes; shift ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    -*) echo "load-apparmor-profile: unknown option $1" >&2; exit 2 ;;
    *) files="$files$1
"; shift ;;
    esac
done
if [ -z "$files" ]; then
    for f in "$here"/openseat-content-*.apparmor; do files="$files$f
"; done
fi
kc() {
    if [ -n "$kubeconfig" ]; then kubectl --kubeconfig "$kubeconfig" "$@"; else kubectl "$@"; fi
}

if [ "$(id -u)" != 0 ]; then
    echo "load-apparmor-profile: run as root: loading a profile changes the kernel's policy" >&2
    exit 1
fi
command -v apparmor_parser >/dev/null 2>&1 || {
    echo "load-apparmor-profile: apparmor_parser is not installed (package apparmor)" >&2
    exit 1
}
enabled=$(cat /sys/module/apparmor/parameters/enabled 2>/dev/null || echo N)
if [ "$enabled" != Y ]; then
    echo "load-apparmor-profile: AppArmor is not enabled in this kernel; use apparmor_profile = \"runtime-default\" on such nodes" >&2
    exit 1
fi
major=$(apparmor_parser --version | sed -n '1s/.*version \([0-9][0-9]*\)\..*/\1/p')
if [ -z "$major" ] || [ "$major" -lt 3 ]; then
    echo "load-apparmor-profile: apparmor_parser 3.0 or later is needed (this is: $(apparmor_parser --version | head -n 1))" >&2
    exit 1
fi

while IFS= read -r f; do
    [ -n "$f" ] || continue
    [ -r "$f" ] || { echo "load-apparmor-profile: cannot read $f" >&2; exit 1; }
    name=$(sed -n 's/^profile \([A-Za-z0-9._-]*\) .*/\1/p' "$f" | head -n 1)
    [ -n "$name" ] || { echo "load-apparmor-profile: no profile in $f" >&2; exit 1; }
    label="apparmor.openseat.io/$name"
    if [ "$unload" = yes ]; then
        apparmor_parser -R "$f" || true
        [ -n "$node" ] && kc label node "$node" "$label-" >/dev/null 2>&1 || true
        echo "unloaded $name"
        continue
    fi
    apparmor_parser -r "$f"
    if ! grep -q "^$name (enforce)\$" /sys/kernel/security/apparmor/profiles 2>/dev/null; then
        echo "load-apparmor-profile: $name is not loaded in enforce mode after apparmor_parser" >&2
        exit 1
    fi
    echo "loaded $name (enforce)"
    if [ -n "$node" ]; then
        kc label node "$node" "$label=loaded" --overwrite
    else
        echo "not labelled: run  kubectl label node NODE $label=loaded  (or pass --node)"
    fi
done <<EOF
$files
EOF
