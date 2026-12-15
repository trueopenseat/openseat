#!/bin/bash
# `openseat-hub check` on a `kubernetes` backend, on a real cluster
# (stage 6, piece 6.1-F): each fault the design lists must be named, with
# its cause, the command must fail, and nothing must be stored. It runs
# `check` in the Hub's pod, where the chart installed the Hub and the Hub
# has started, and prints one line for each case:
#
#   PASS <case>
#   FAIL <case>: <what was seen>
#   SKIP <case>: <why it was not run>
#
# and a last line `SUMMARY: <n> passed, <n> failed, <n> skipped`. The exit
# status is 1 when a case failed, 0 otherwise.
#
# This script has not been run on a cluster yet: no cluster was at hand
# when the piece was written. Each case says what it expects; a case that
# fails on its first run may be the script's fault.
#
# The cluster it is for: the one of `protections-tests.sh` (the chart
# installed, the Hub's pod running, a `kubernetes` backend, the AppArmor
# profile loaded and its nodes labelled, both images there).
#
# Faults of two sorts:
#
# * Those the script makes itself, as an administrator, and puts back:
#   a rule removed, the network policies removed (the control run of the
#   network probe), a namespace labelled for injection, a right given to
#   the Hub's account that the chart does not give.
# * Those that are a state of the cluster or of the configuration, which
#   whoever runs the script prepares and names in OPENSEAT_TEST_FAULTS, a
#   list of words separated by spaces. The script then expects the fault
#   to be named and `check` to fail:
#     no-plugin      the network plug-in enforces no policy
#     other-arch     an entry of `[[images]]` is the manifest of another
#                    architecture than the nodes'
#     soft           the volume is NFS mounted with `soft`
#     root-squash    the NFS export squashes root for the nodes
#     runtime-default-signals
#                    `apparmor_profile = "runtime-default"` on a node whose
#                    default profile refuses signals between a pod's
#                    containers
#     profile-not-loaded
#                    a node carries the profile's label and has not the
#                    profile loaded; OPENSEAT_TEST_UNLOADED_NODE names it
#   Without the variable the cluster is expected to be sound, and the
#   first case expects `check` to succeed.
#
# What it needs
#   KUBECONFIG  the cluster, with administrator rights.
#   kubectl in PATH.
#   OPENSEAT_TEST_HUB_POD="<namespace>/<pod>"
#               the Hub's pod.
#   OPENSEAT_TEST_RELEASE
#               the chart's full name (`<name>-content` is the binding of
#               the admission policy and the Hub's role, `<name>` the
#               Hub's service account).
#   OPENSEAT_TEST_CONTENT_NS
#               the content namespace.
#
# What it can use (each is optional)
#   OPENSEAT_TEST_BACKEND     the backend's name in the configuration
#                             (default `kubernetes`).
#   OPENSEAT_TEST_CHECK       the command in the Hub's pod (default
#                             "openseat-hub check --config /etc/openseat/hub.toml").
#   OPENSEAT_TEST_KEYS_DIR    the Hub's keys directory (default
#                             /etc/openseat/keys).
#   OPENSEAT_TEST_INDEX_IMAGE="<name of an entry>"
#               an entry of `[[images]]` whose reference is an index
#               digest: it must be accepted and its id shown.
#   OPENSEAT_TEST_OTHER_ARCH="<name of an entry>"
#               with the fault `other-arch`: the entry.
#
# Not here, and why: what `check` says of each finding without a cluster
# (a rule removed, a right too many, root squashing by the kubelet's
# message, the profile as the cause, the control run, mount options) is
# shown by `cargo test -p openseat-exec --features host-pod --test
# kubernetes_protect --test kubernetes_probe_pods` and `cargo test -p
# openseat-hub --test check_kubernetes --lib check`.
set -u

pass=0
fail=0
skip=0
ok() { printf 'PASS %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL %s: %s\n' "$1" "$2"; fail=$((fail + 1)); }
skipped() { printf 'SKIP %s: %s\n' "$1" "$2"; skip=$((skip + 1)); }
first_line() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }

undo=
finish() {
    # Whatever a case changed and did not put back.
    [ -n "$undo" ] && eval "$undo" >/dev/null 2>&1
    echo "SUMMARY: $pass passed, $fail failed, $skip skipped"
    [ "$fail" -eq 0 ]
    exit $?
}
trap 'finish' INT TERM

command -v kubectl >/dev/null 2>&1 || { bad setup "kubectl is not in PATH"; finish; }
for name in OPENSEAT_TEST_HUB_POD OPENSEAT_TEST_RELEASE OPENSEAT_TEST_CONTENT_NS; do
    eval "value=\${$name:-}"
    [ -n "$value" ] || { bad setup "$name is not set"; finish; }
done
hub_ns=${OPENSEAT_TEST_HUB_POD%%/*}
hub_pod=${OPENSEAT_TEST_HUB_POD#*/}
full=$OPENSEAT_TEST_RELEASE
ns=$OPENSEAT_TEST_CONTENT_NS
backend=${OPENSEAT_TEST_BACKEND:-kubernetes}
check=${OPENSEAT_TEST_CHECK:-openseat-hub check --config /etc/openseat/hub.toml}
keys=${OPENSEAT_TEST_KEYS_DIR:-/etc/openseat/keys}
faults=" ${OPENSEAT_TEST_FAULTS:-} "
has_fault() { case "$faults" in *" $1 "*) return 0 ;; *) return 1 ;; esac; }

in_hub() { kubectl -n "$hub_ns" exec "$hub_pod" -c hub -- "$@"; }

# Runs `check` in the Hub's pod: its output in $out, its status in $code.
out=
code=0
run_check() {
    # shellcheck disable=SC2086
    out=$(in_hub $check 2>&1)
    code=$?
}
# The problems of the last run.
problems() { printf '%s\n' "$out" | grep 'PROBLEM'; }
names() { # case, a pattern that a PROBLEM line must match
    if problems | grep -Eq -- "$2"; then
        ok "$1"
    else
        bad "$1" "no PROBLEM line matches \`$2\`; the problems were: $(first_line "$(problems)")"
    fi
}
fails() { # case
    if [ "$code" -ne 0 ]; then
        ok "$1"
    else
        bad "$1" "the command succeeded"
    fi
}

# What must not change when `check` runs, as far as it can be seen from
# outside while a Hub writes its own database: the files of the keys
# directory (an agent authority that `check` made would be written
# there), the time of the Hub's own record of the protections, and the
# pods of the content namespace.
keys_before=$(in_hub sh -c "ls -la '$keys' 2>/dev/null | cksum" 2>/dev/null)

# 0. Setup: the command runs at all, and examines the backend.
run_check
case "$out" in
    *"backend \`$backend\` (Kubernetes): NOT EXAMINED"*)
        bad setup "check did not examine the backend: $(first_line "$(problems)")"
        finish
        ;;
    *"backend \`$backend\` (Kubernetes)"*) ;;
    *)
        bad setup "check printed nothing of a backend \`$backend\` of kind kubernetes: $(first_line "$out")"
        finish
        ;;
esac
sound_out=$out
sound_code=$code

# 1. On a sound cluster `check` succeeds. With a fault of the cluster's
#    state it fails and names the fault.
if [ "$faults" = "  " ]; then
    if [ "$sound_code" -eq 0 ] && ! problems >/dev/null; then
        ok "check succeeds on a sound cluster"
    else
        bad "check succeeds on a sound cluster" "status $sound_code: $(first_line "$(problems)")"
    fi
else
    fails "check fails with the faults \`${OPENSEAT_TEST_FAULTS}\`"
fi

# 2. What is said each time, whatever the cluster.
said() { # case, a fixed string the output must hold
    case "$out" in
        *"$2"*) ok "$1" ;;
        *) bad "$1" "the output does not hold \`$2\`" ;;
    esac
}
said "the rule on ephemeral containers is shown as not probed" "not probed: the rule that refuses every ephemeral container"
said "the NFS preconditions are shown as not verified" "not verified"
said "traffic from nodes and host-network pods is stated, not claimed" \
    "not probed: connections from the cluster's nodes and from pods on the host network"
said "the preview line names the cells owed" "PREVIEW"
said "the user-id ranges are shown" "\`space_uids\`"
said "the protections are shown by column" "fs_isolation: instances"
said "the attempts are counted" "the Hub, with dry runs and probe pods, attempted"
said "the Hub's account is refused reading secrets" "secrets"
if printf '%s\n' "$out" | grep -q "backend \`$backend\`: the shared volume"; then
    ok "the volume has its section"
else
    bad "the volume has its section" "no heading for the shared volume"
fi
# With the chart's rights the namespace's own labels are not read.
said "the namespace's labels are said to be not read with the chart's rights" \
    "has no right to read its namespace"

# 3. No probe pod is left, and nothing was stored.
sleep 5
left=$(kubectl -n "$ns" get pods -l openseat.io/kind=check -o name 2>&1)
if [ -z "$left" ]; then
    ok "no probe pod is left after check"
else
    bad "no probe pod is left after check" "$(first_line "$left")"
fi
keys_after=$(in_hub sh -c "ls -la '$keys' 2>/dev/null | cksum" 2>/dev/null)
if [ "$keys_before" = "$keys_after" ]; then
    ok "check leaves the keys directory as it was"
else
    bad "check leaves the keys directory as it was" "its listing changed"
fi
# The record of the protections is the running Hub's: its time must be
# the Hub's last probe, not this check's. `check` prints it.
recorded=$(printf '%s\n' "$sound_out" | grep -m1 'protections last established by the Hub at')
run_check
again=$(printf '%s\n' "$out" | grep -m1 'protections last established by the Hub at')
if [ -z "$recorded" ]; then
    skipped "a second check reads the same record as the first" "check printed no record's time"
elif [ "$recorded" = "$again" ]; then
    ok "a second check reads the same record as the first"
else
    bad "a second check reads the same record as the first" "\`$recorded\` then \`$again\`"
fi

# 4. A rule removed: named by what it leaves open, and check fails.
binding="$full-content"
saved=$(mktemp)
put_back() { # kind, name, file, [namespace]
    if command -v jq >/dev/null 2>&1; then
        jq 'del(.metadata.uid, .metadata.resourceVersion, .metadata.creationTimestamp,
                .metadata.generation, .metadata.managedFields, .status)' "$3" \
            | kubectl apply -f - >/dev/null 2>&1
    else
        kubectl create -f "$3" >/dev/null 2>&1
    fi
}
if kubectl get validatingadmissionpolicybinding "$binding" -o json >"$saved" 2>/dev/null; then
    undo="put_back x x $saved"
    kubectl delete validatingadmissionpolicybinding "$binding" >/dev/null 2>&1
    # Admission takes a moment to stop.
    sleep 10
    run_check
    names "a rule removed is named: the namespace is not constrained" \
        'the content namespace is not constrained.*not in force: '
    fails "check fails with a rule removed"
    if printf '%s\n' "$out" | grep -q 'fs_isolation: instances present'; then
        bad "fs_isolation is not claimed with a rule removed" "it is shown as present"
    else
        ok "fs_isolation is not claimed with a rule removed"
    fi
    put_back x x "$saved"
    undo=
    if kubectl get validatingadmissionpolicybinding "$binding" >/dev/null 2>&1; then
        sleep 10
    else
        bad "the binding is put back" "it could not be created again from $saved: install the chart again"
        finish
    fi
else
    skipped "a rule removed is named" "no binding \`$binding\`"
fi
rm -f "$saved"

# 5. The control run of the network probe (C47): with the namespace's
#    network policies removed, every connection the probe refuses must
#    open. `check` cannot remove a rule, so the administrator's script
#    does, and `check` says that this run is the control run. Not run
#    where the plug-in enforces nothing: there every run is one.
saved=$(mktemp)
if has_fault no-plugin; then
    names "without an enforcing plug-in the network rules are named" 'network'
    if printf '%s\n' "$out" | grep -q 'network_policy: instances present'; then
        bad "network_policy is not claimed without an enforcing plug-in" "it is shown as present"
    else
        ok "network_policy is not claimed without an enforcing plug-in"
    fi
elif kubectl -n "$ns" get networkpolicies.networking.k8s.io -o json >"$saved" 2>/dev/null \
    && [ "$(kubectl -n "$ns" get networkpolicies.networking.k8s.io -o name 2>/dev/null | wc -l)" -gt 0 ]; then
    undo="kubectl apply -f $saved"
    kubectl -n "$ns" delete networkpolicies.networking.k8s.io --all >/dev/null 2>&1
    sleep 10
    run_check
    said "with the policies removed check says it is the control run" "this run is the control run of the network probe"
    fails "check fails with the network policies removed"
    control=$(printf '%s\n' "$out" | grep -m1 'control run of the network probe')
    case "$control" in
        *" 0 did not open"*) ok "in the control run every connection opened" ;;
        *) bad "in the control run every connection opened" "$(first_line "$control")" ;;
    esac
    if command -v jq >/dev/null 2>&1; then
        jq '.items |= map(del(.metadata.uid, .metadata.resourceVersion, .metadata.creationTimestamp,
                .metadata.generation, .metadata.managedFields, .status))' "$saved" \
            | kubectl apply -f - >/dev/null 2>&1
    else
        kubectl apply -f "$saved" >/dev/null 2>&1
    fi
    undo=
    sleep 10
else
    skipped "the control run of the network probe" "the content namespace has no network policy to remove"
fi
rm -f "$saved"

# 6. A namespace labelled for injection (C45). The chart gives the Hub's
#    account no right to read its namespace, so the label is named only
#    where an administrator gave that right: the script gives it for the
#    case and takes it away.
role="openseat-check-tests-namespace"
sa="system:serviceaccount:$hub_ns:$full"
was=$(kubectl get namespace "$ns" -o jsonpath='{.metadata.labels.istio-injection}' 2>/dev/null)
undo="kubectl label namespace $ns istio-injection=${was:-disabled} --overwrite; kubectl -n $ns delete role,rolebinding $role"
kubectl label namespace "$ns" istio-injection=enabled --overwrite >/dev/null 2>&1
run_check
said "a label for injection is not looked for without the right, and that is said" \
    "has no right to read its namespace"
kubectl -n "$ns" create role "$role" --verb=get --resource=namespaces --resource-name="$ns" >/dev/null 2>&1
kubectl -n "$ns" create rolebinding "$role" --role="$role" --serviceaccount="$hub_ns:$full" >/dev/null 2>&1
if [ "$(kubectl auth can-i get namespace "$ns" --as="$sa" 2>/dev/null | head -n 1)" = yes ]; then
    run_check
    names "a namespace labelled for injection is named with its label" \
        'labelled for injection: the label `istio-injection: enabled`'
    fails "check fails on a namespace labelled for injection"
else
    skipped "a namespace labelled for injection is named with its label" \
        "the account could not be given the right to read the namespace"
fi
eval "$undo" >/dev/null 2>&1
undo=

# 7. A right the chart does not give: named, and check fails.
role="openseat-check-tests-secrets"
undo="kubectl -n $ns delete role,rolebinding $role"
kubectl -n "$ns" create role "$role" --verb=list --resource=secrets >/dev/null 2>&1
kubectl -n "$ns" create rolebinding "$role" --role="$role" --serviceaccount="$hub_ns:$full" >/dev/null 2>&1
run_check
names "a right to read secrets is named" 'has a right the chart does not give.*secrets'
fails "check fails when the account can read secrets"
eval "$undo" >/dev/null 2>&1
undo=

# 8. Images: an index digest is accepted and its id shown; the manifest
#    of another architecture is named.
run_check
image_lines() { printf '%s\n' "$out" | grep -F "\`$1\`"; }
if [ -n "${OPENSEAT_TEST_INDEX_IMAGE:-}" ]; then
    lines=$(image_lines "$OPENSEAT_TEST_INDEX_IMAGE")
    case "$lines" in
        *PROBLEM*) bad "an index digest is accepted" "$(first_line "$lines")" ;;
        *sha256:*) ok "an index digest is accepted and its id shown" ;;
        *) bad "an index digest is accepted and its id shown" "no id in: $(first_line "$lines")" ;;
    esac
else
    skipped "an index digest is accepted and its id shown" "OPENSEAT_TEST_INDEX_IMAGE is not set"
fi
if has_fault other-arch; then
    names "a manifest of another architecture is named" 'backend\.image_wrong_platform'
    if [ -n "${OPENSEAT_TEST_OTHER_ARCH:-}" ]; then
        names "the image of another architecture is named by its entry" "$OPENSEAT_TEST_OTHER_ARCH"
    fi
else
    skipped "a manifest of another architecture is named" "the fault \`other-arch\` was not prepared"
fi

# 9. The volume.
if has_fault soft; then
    names "a mount with soft is named" 'NFS mounted with `soft`'
else
    skipped "a mount with soft is named" "the fault \`soft\` was not prepared"
fi
if has_fault root-squash; then
    names "root squashing is named as the cause" 'the cause is root squashing'
    if printf '%s\n' "$out" | grep -q 'fs_isolation: instances present'; then
        bad "nothing is claimed of the volume with root squashing" "fs_isolation is shown as present"
    else
        ok "nothing is claimed of the volume with root squashing"
    fi
else
    skipped "root squashing is named as the cause" "the fault \`root-squash\` was not prepared"
fi

# 10. The AppArmor profile.
if has_fault runtime-default-signals; then
    names "a default profile that refuses signals is named as the cause" \
        'The profile is the cause: no content starts'
else
    skipped "a default profile that refuses signals is named as the cause" \
        "the fault \`runtime-default-signals\` was not prepared"
fi
if has_fault profile-not-loaded; then
    names "a profile that is not loaded on a labelled node is named" \
        'could not run under the profile.*the profile is not loaded there though the node is labelled'
    if [ -n "${OPENSEAT_TEST_UNLOADED_NODE:-}" ]; then
        names "the node without the profile is named" "$OPENSEAT_TEST_UNLOADED_NODE"
    else
        skipped "the node without the profile is named" "OPENSEAT_TEST_UNLOADED_NODE is not set"
    fi
else
    skipped "a profile that is not loaded on a labelled node is named" \
        "the fault \`profile-not-loaded\` was not prepared"
fi

# 11. After everything: no probe pod is left, and the keys are as before.
sleep 5
left=$(kubectl -n "$ns" get pods -l openseat.io/kind=check -o name 2>&1)
if [ -z "$left" ]; then
    ok "no probe pod is left at the end"
else
    bad "no probe pod is left at the end" "$(first_line "$left")"
fi
keys_after=$(in_hub sh -c "ls -la '$keys' 2>/dev/null | cksum" 2>/dev/null)
if [ "$keys_before" = "$keys_after" ]; then
    ok "the keys directory is as it was at the end"
else
    bad "the keys directory is as it was at the end" "its listing changed"
fi

finish
