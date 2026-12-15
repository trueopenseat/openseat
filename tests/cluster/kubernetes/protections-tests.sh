#!/bin/bash
# The protections and the images of a `kubernetes` backend on a real
# cluster (stage 6, piece 6.1-D2): what the tests of `openseat-exec`
# cannot show without one. It looks at a Hub that the chart installed and
# that has started, and prints one line for each case:
#
#   PASS <case>
#   FAIL <case>: <what was seen>
#   SKIP <case>: <why it was not run>
#
# and a last line `SUMMARY: <n> passed, <n> failed, <n> skipped`. The exit
# status is 1 when a case failed, 0 otherwise.
#
# This script has not been run on a cluster as a whole yet. What it
# reads was looked at on a one-node k3s 1.37 (piece 6.1-H): the lines of
# `admin status` (a protection the probes decided against is shown as
# `held MISSING: ...` or `held PARTIAL: ...`), the name of the
# application's container, and the columns of `admin images`. The cases
# themselves have not run: a case that fails on its first run may be the
# script's fault.
#
# The cluster it is for: one node (k3s is enough) with
#   * the chart installed (packaging/kubernetes/openseat-hub), the Hub's
#     pod running, and a `kubernetes` backend that is the Hub's default;
#   * the AppArmor profile loaded on the node
#     (packaging/kubernetes/load-apparmor-profile.sh);
#   * both images there (packaging/kubernetes/build-images.sh
#     --import-k3s), and an application image configured in `[[images]]`.
#
# What it needs
#   KUBECONFIG  the cluster, with administrator rights (one case removes
#               the binding of the content namespace's admission policy
#               and puts it back).
#   kubectl in PATH.
#   OPENSEAT_TEST_CLI
#               the `openseat` command of an administrator of that Hub,
#               with whatever it needs to reach it, for instance
#               "openseat --server https://hub.example.com". It is run as
#               `$OPENSEAT_TEST_CLI admin status` and `... admin images`.
#   OPENSEAT_TEST_RELEASE
#               the chart's full name: the admission policy's binding is
#               `<name>-content`.
#   OPENSEAT_TEST_CONTENT_NS
#               the content namespace.
#
# What it can use (each is optional)
#   OPENSEAT_TEST_NO_NETWORK_PLUGIN=1
#               the cluster's network plug-in enforces no policy (k3s
#               started with `--disable-network-policy`): `network_policy`
#               is then expected missing, and present otherwise.
#               `peer_isolation` is expected present either way: it rests
#               on the agent's certificate, not on the network.
#   OPENSEAT_TEST_BARE_IMAGE="<name of an entry>"
#               an entry of `[[images]]` with no interpreter and no tool
#               configured: it must be shown as unusable, "its platform
#               was not verified", since no program of it was executed.
#   OPENSEAT_TEST_HUB_POD="<namespace>/<pod>"
#               the Hub's pod, for the cases that look at the volume from
#               the Hub: the probes' marker at the volume's root.
#   OPENSEAT_TEST_DATA_DIR
#               the Hub's data directory in its pod (default
#               /var/lib/openseat).
#   OPENSEAT_TEST_AGENT_PORT
#               the agents' port (default 7443; the chart's
#               `network.agentPort`).
#   OPENSEAT_TEST_SAME_IMAGE="<name of the entry by index digest> <name of
#               the entry by platform digest>"
#               two entries of `[[images]]` that name one image, by its
#               index digest and by its platform's manifest digest: both
#               must show the same id. Run the script twice, on a node
#               that pulled the one first and on a node (or after
#               `crictl rmi`) that pulled the other first.
#   OPENSEAT_TEST_OTHER_ARCH="<name of an entry>"
#               an entry of `[[images]]` whose reference is the manifest
#               of another architecture than the node's, with a Python or
#               R interpreter configured: it must be shown as
#               `backend.image_wrong_platform`.
#   OPENSEAT_TEST_INTERVAL
#               seconds to wait for the housekeeping's admission probe
#               (default 450: the five minutes, a round of the Hub's
#               clean-up of its pods, and the probe itself).
#
# Not here, and why:
#   * `protections::check_all` (the conformance cases that start content
#     in two spaces and try each forbidden action) needs environments and
#     spaces' directories on this kind, which are a later piece's (6.1-D3);
#     its command is at the end of this file.
#   * two concurrent builds with different ids, a mutated pod refused
#     before a secret, the record not reused when an input or an image's
#     id changes, a profile that refuses signals (and that its record is
#     never taken), a negative case that passes, a pod with another
#     AppArmor label, a connection that fails without its control:
#     `cargo test -p openseat-exec --features host-pod --test
#     kubernetes_protect --test kubernetes_probe_pods` shows each without
#     a cluster.
#   * what `openseat-hub check` says of this kind, with each fault:
#     `check-tests.sh`.
set -u

pass=0
fail=0
skip=0
ok() { printf 'PASS %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL %s: %s\n' "$1" "$2"; fail=$((fail + 1)); }
skipped() { printf 'SKIP %s: %s\n' "$1" "$2"; skip=$((skip + 1)); }
first_line() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }
finish() {
    echo "SUMMARY: $pass passed, $fail failed, $skip skipped"
    [ "$fail" -eq 0 ]
    exit $?
}

command -v kubectl >/dev/null 2>&1 || { bad setup "kubectl is not in PATH"; finish; }
for name in OPENSEAT_TEST_CLI OPENSEAT_TEST_RELEASE OPENSEAT_TEST_CONTENT_NS; do
    eval "value=\${$name:-}"
    [ -n "$value" ] || { bad setup "$name is not set"; finish; }
done
cli=$OPENSEAT_TEST_CLI
binding="$OPENSEAT_TEST_RELEASE-content"
ns=$OPENSEAT_TEST_CONTENT_NS
interval=${OPENSEAT_TEST_INTERVAL:-450}

# The state of one protection of the default backend, as `admin status`
# prints it: `present`, `missing`, `PENDING: ...` or `held ...`. On a
# cluster a protection the probes found missing or partial is shown as
# held (`held MISSING: <the attempt>`, `held PARTIAL: <the limit>`), so
# `missing` is looked for in both forms ([`is_state`]).
state_of() {
    $cli admin status 2>/dev/null | awk -v p="$1" '$1 == p { $1 = ""; sub(/^ +/, ""); print; exit }'
}
is_state() { # what was seen, wanted first word
    case "$2" in
        missing) case "$1" in missing* | "held MISSING"*) return 0 ;; esac ;;
        *) case "$1" in "$2"*) return 0 ;; esac ;;
    esac
    return 1
}
expect_state() { # case, protection, wanted first word
    seen=$(state_of "$2")
    if is_state "$seen" "$3"; then
        ok "$1"
    else
        bad "$1" "\`$2\` is \`$(first_line "$seen")\`, and \`$3\` was expected"
    fi
}
wait_state() { # protection, wanted first word, seconds
    until=$(( $(date +%s) + $3 ))
    while [ "$(date +%s)" -lt "$until" ]; do
        is_state "$(state_of "$1")" "$2" && return 0
        sleep 10
    done
    return 1
}

status=$($cli admin status 2>&1) || { bad setup "admin status: $(first_line "$status")"; finish; }
printf '%s\n' "$status" | grep -q '(kubernetes)' \
    || { bad setup "the default backend is not of kind kubernetes"; finish; }

# 1. What the probe pods established (design, section 3).
#    `peer_isolation` is present also without an enforcing plug-in: an
#    agent answers nothing to a peer without the Hub's certificate.
for protection in fs_isolation distinct_identity peer_isolation survives_hub_restart; do
    expect_state "$protection is present" "$protection" present
done
if [ "${OPENSEAT_TEST_NO_NETWORK_PLUGIN:-}" = 1 ]; then
    expect_state "network_policy is missing without an enforcing plug-in" network_policy missing
else
    expect_state "network_policy is present with an enforcing plug-in" network_policy present
fi
# Partial: memory is enforced, the number of processes is the node's.
case "$(state_of resource_limits)" in
    present*) bad "resource_limits is partial" "it is shown as present" ;;
    "") bad "resource_limits is partial" "admin status does not show it" ;;
    *) ok "resource_limits is partial" ;;
esac

# 2. No check pod is left once the protections are established.
left=$(kubectl -n "$ns" get pods -l openseat.io/kind=check -o name 2>&1)
if [ -z "$left" ]; then
    ok "no check pod is left"
else
    bad "no check pod is left" "$(first_line "$left")"
fi

# 2a. The probes' marker is at the volume's root, where the Hub wrote it
#     before its first probe pod, and no pod of the content namespace has
#     it: a pod that could open it would have more of the volume than its
#     own directories. (A directory of that path exists in every pod, made
#     by the runtime; the file must not.)
data=${OPENSEAT_TEST_DATA_DIR:-/var/lib/openseat}
if [ -n "${OPENSEAT_TEST_HUB_POD:-}" ]; then
    hub_ns=${OPENSEAT_TEST_HUB_POD%%/*}
    hub_pod=${OPENSEAT_TEST_HUB_POD#*/}
    if kubectl -n "$hub_ns" exec "$hub_pod" -- test -f "$data/.openseat-check" >/dev/null 2>&1; then
        ok "the probes' marker is at the volume's root"
    else
        bad "the probes' marker is at the volume's root" "no file $data/.openseat-check in the Hub's pod"
    fi
else
    skipped "the probes' marker is at the volume's root" "OPENSEAT_TEST_HUB_POD is not set"
fi
content_pod=$(kubectl -n "$ns" get pods -l 'openseat.io/kind!=check' \
    --field-selector=status.phase=Running -o jsonpath='{.items[0].metadata.name}' 2>/dev/null)
if [ -n "$content_pod" ]; then
    if kubectl -n "$ns" exec "$content_pod" -c app -- test -e "$data/.openseat-check" >/dev/null 2>&1; then
        bad "no content pod has the marker at the volume's root" "$content_pod opens $data/.openseat-check"
    else
        ok "no content pod has the marker at the volume's root"
    fi
    # 2b. section 3 P2: a pod of the content namespace gets no answer from
    #     another pod's agent. With an enforcing plug-in the connection is
    #     not made; without one it is made and the agent, which speaks only
    #     to the Hub's certificate, answers no message. Needs `nc` or
    #     `bash` in the application's image; skipped without.
    other=$(kubectl -n "$ns" get pods --field-selector=status.phase=Running \
        -o jsonpath='{range .items[*]}{.metadata.name} {.status.podIP}{"\n"}{end}' 2>/dev/null \
        | awk -v me="$content_pod" '$1 != me && $2 != "" { print $2; exit }')
    port=${OPENSEAT_TEST_AGENT_PORT:-7443}
    if [ -z "$other" ]; then
        skipped "a pod gets no answer from another pod's agent" "one running pod only"
    elif kubectl -n "$ns" exec "$content_pod" -c app -- sh -c 'command -v nc' >/dev/null 2>&1; then
        answer=$(kubectl -n "$ns" exec "$content_pod" -c app -- \
            sh -c "printf '{\"type\":\"hello\"}\n' | nc -w 3 $other $port" 2>/dev/null | head -c 64)
        case "$answer" in
            *'{'*) bad "a pod gets no answer from another pod's agent" "$(first_line "$answer")" ;;
            *) ok "a pod gets no answer from another pod's agent" ;;
        esac
    else
        skipped "a pod gets no answer from another pod's agent" "no \`nc\` in the application's image"
    fi
else
    skipped "no content pod has the marker at the volume's root" "no content pod is running"
    skipped "a pod gets no answer from another pod's agent" "no content pod is running"
fi

# 3. A rule removed makes both protections missing within the
#    housekeeping's interval, and present again once it is back.
saved=$(mktemp)
if kubectl get validatingadmissionpolicybinding "$binding" -o json >"$saved" 2>/dev/null; then
    kubectl delete validatingadmissionpolicybinding "$binding" >/dev/null 2>&1
    if wait_state fs_isolation missing "$interval"; then
        ok "a rule removed makes fs_isolation missing"
        expect_state "a rule removed makes distinct_identity missing" distinct_identity missing
    else
        bad "a rule removed makes fs_isolation missing" \
            "after $interval s it is \`$(first_line "$(state_of fs_isolation)")\`"
    fi
    # Put back as it was, without what the cluster added to it.
    restored=$(kubectl get validatingadmissionpolicybinding "$binding" -o name 2>/dev/null)
    if [ -z "$restored" ]; then
        if command -v jq >/dev/null 2>&1; then
            jq 'del(.metadata.uid, .metadata.resourceVersion, .metadata.creationTimestamp,
                    .metadata.generation, .metadata.managedFields, .status)' "$saved" \
                | kubectl apply -f - >/dev/null 2>&1
        else
            kubectl create -f "$saved" >/dev/null 2>&1
        fi
    fi
    if kubectl get validatingadmissionpolicybinding "$binding" >/dev/null 2>&1; then
        # A binding is in force a moment after it is made: whatever runs
        # after this script must not meet the namespace unconstrained.
        in_force() {
            refusal=$(kubectl -n "$ns" create --dry-run=server -f - 2>&1 <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: openseat-protections-tests-breaks-the-rules
spec:
  automountServiceAccountToken: false
  securityContext:
    runAsNonRoot: true
    runAsUser: 12345
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: app
      image: registry.invalid/not-allowed:1
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: ["ALL"] }
EOF
            )
            case "$refusal" in *ValidatingAdmissionPolicy*) return 0 ;; esac
            return 1
        }
        waited=0
        until in_force || [ "$waited" -ge 60 ]; do sleep 2; waited=$((waited + 2)); done
        if in_force; then
            ok "the rule put back refuses a pod that breaks it"
        else
            bad "the rule put back refuses a pod that breaks it" \
                "after 60 s a dry run answered: $(first_line "$refusal")"
        fi
        if wait_state fs_isolation present "$interval"; then
            ok "the rule put back makes fs_isolation present again"
        else
            bad "the rule put back makes fs_isolation present again" \
                "after $interval s it is \`$(first_line "$(state_of fs_isolation)")\`"
        fi
    else
        bad "the binding is put back" \
            "it could not be created again from $saved: install the chart again"
        saved=
    fi
else
    skipped "a rule removed makes fs_isolation missing" "no binding \`$binding\`"
fi
[ -n "$saved" ] && rm -f "$saved"

# 4. Images: the id is the status's `image` field (C58).
images=$($cli admin images 2>&1) || images=
if [ -n "${OPENSEAT_TEST_SAME_IMAGE:-}" ]; then
    # shellcheck disable=SC2086
    set -- $OPENSEAT_TEST_SAME_IMAGE
    one=$(printf '%s\n' "$images" | grep -F -- "$1" | grep -o 'sha256:[0-9a-f]\{64\}' | head -n 1)
    two=$(printf '%s\n' "$images" | grep -F -- "$2" | grep -o 'sha256:[0-9a-f]\{64\}' | head -n 1)
    if [ -n "$one" ] && [ "$one" = "$two" ]; then
        ok "an index digest and a platform digest record the same id"
    else
        bad "an index digest and a platform digest record the same id" "\`$one\` and \`$two\`"
    fi
else
    skipped "an index digest and a platform digest record the same id" \
        "OPENSEAT_TEST_SAME_IMAGE is not set"
fi
if [ -n "${OPENSEAT_TEST_OTHER_ARCH:-}" ]; then
    if printf '%s\n' "$images" | grep -F -- "$OPENSEAT_TEST_OTHER_ARCH" \
        | grep -q 'backend.image_wrong_platform'; then
        ok "a manifest of another architecture is the wrong platform"
    else
        bad "a manifest of another architecture is the wrong platform" \
            "$(first_line "$(printf '%s\n' "$images" | grep -F -- "$OPENSEAT_TEST_OTHER_ARCH")")"
    fi
else
    skipped "a manifest of another architecture is the wrong platform" \
        "OPENSEAT_TEST_OTHER_ARCH is not set"
fi
# An image of which no program was executed says nothing of its platform.
if [ -n "${OPENSEAT_TEST_BARE_IMAGE:-}" ]; then
    if printf '%s\n' "$images" | grep -F -- "$OPENSEAT_TEST_BARE_IMAGE" \
        | grep -q 'platform was not verified'; then
        ok "an image of which no program ran is not usable"
    else
        bad "an image of which no program ran is not usable" \
            "$(first_line "$(printf '%s\n' "$images" | grep -F -- "$OPENSEAT_TEST_BARE_IMAGE")")"
    fi
else
    skipped "an image of which no program ran is not usable" \
        "OPENSEAT_TEST_BARE_IMAGE is not set"
fi

# What is left for the piece that makes spaces' directories and
# environments on this kind (6.1-D3), from a checkout, in the Hub's pod or
# wherever the shared volume is mounted and the content namespace's pods
# are reached: the conformance cases of the protections, which start
# content in two spaces and try each forbidden action.
#
#   cargo test -p openseat-exec --test kubernetes_cluster -- --ignored
#
# (that test program does not exist yet). Expected of `check_all`:
# `fs_isolation`, `distinct_identity`, `peer_isolation` and
# `survives_hub_restart` verified; `network_policy` verified with an
# enforcing plug-in and not declared without one; `resource_limits` not
# declared (it is partial).
skipped "protections::check_all" "needs environments on this kind (piece 6.1-D3)"

finish
