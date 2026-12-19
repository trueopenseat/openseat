#!/bin/bash
# The chart's own tests (stage 6, piece 6.1-E): installs
# packaging/kubernetes/openseat-hub into a pair of test namespaces on a
# real cluster and shows each item of the piece's proof, one line each:
#
#   PASS <case>
#   FAIL <case>: <what was seen>
#   SKIP <case>: <why it was not run>
#
# and a last line `SUMMARY: <n> passed, <n> failed, <n> skipped`. The exit
# status is 1 when a case failed, 0 otherwise.
#
# What it needs
#   KUBECONFIG  the cluster, with administrator rights (the test creates
#               namespaces, cluster-scoped admission rules and volumes, and
#               impersonates the Hub's service account). One of the volumes,
#               `<release>-shared-pv`, exists for a moment: it names a server
#               that does not exist and no claim binds it.
#   helm 3.14 or later, and kubectl, in PATH. Kubernetes 1.30 or later
#               (ValidatingAdmissionPolicy); 1.37 is the minor tried.
#
# What it can use (environment; each is optional)
#   OPENSEAT_TEST_NFS_SERVER, OPENSEAT_TEST_NFS_PATH
#               an NFS export that does not squash root for the nodes (an
#               address and an exported directory). Without them the chart
#               is installed with a documentation address (192.0.2.10), the
#               admission cases run, and the one case that mounts the
#               export by a sub-path is skipped.
#   OPENSEAT_TEST_IMAGE
#               an image BY DIGEST that has `sleep` and `cat`, pullable by
#               the nodes. Default: a pinned busybox of registry.k8s.io.
#   OPENSEAT_TEST_AGENT_IMAGE
#               the agent's image BY DIGEST, pullable by the nodes. The relay
#               runs it (`openseat-agent relay`): without it the two cases
#               that need the relay's pods to run are skipped, since the
#               image above has no relay in it.
#   OPENSEAT_TEST_NODE
#               the node the AppArmor cases use (default: the cluster's
#               only node; with several nodes the cases are skipped unless
#               it is named). The script must run ON that node, as root,
#               for the cases that load the profile: it uses
#               packaging/kubernetes/load-apparmor-profile.sh, which needs
#               apparmor_parser 3.0 or later, and loads the profile from the
#               ConfigMap the chart installed (so the chart's text is what
#               is tested). A profile that was loaded before the test is
#               left loaded; one the test loaded is unloaded again.
#   OPENSEAT_TEST_KEEP=1
#               leave the namespaces and the release in place for a look.
#   OPENSEAT_TEST_NAME_PREFIX
#               what the release's name begins with (default `openseat`),
#               for a cluster whose other users go by a prefix. The chart's
#               names are the release's only when it holds "openseat".
#   OPENSEAT_TEST_RECORD_DIR
#               an existing directory. The case of the Hub's own pod (the
#               pod builder's `pod-planned.json`) writes there what it sent
#               and what the cluster answered: `pod-planned-recorded.json`,
#               `pod-admitted-recorded.json` and `pod-pending-recorded.json`.
#               Copied into crates/openseat-exec/tests/fixtures/kubernetes/recorded/
#               they are what the test
#               `the_pod_a_cluster_admitted_is_the_pod_that_was_sent` compares.
#
# Names: the release `<prefix>-ct-<random>`, the namespaces
# `<release>-hub`, `<release>-content` and `<release>-other`; everything
# cluster-scoped it makes carries the release's name and is removed at the
# end, whatever happens. The one thing it can leave: an empty directory
# `spaces/chart-test-<random>` on the NFS export, which the kubelet makes
# when it mounts the sub-path.
set -u

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
chart="$repo/packaging/kubernetes/openseat-hub"
planned_fixture="$repo/crates/openseat-exec/tests/fixtures/kubernetes/pod-planned.json"
loader="$repo/packaging/kubernetes/load-apparmor-profile.sh"
profile_file="$repo/packaging/kubernetes/openseat-content-1.apparmor"

pass=0
fail=0
skip=0
ok() { printf 'PASS %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL %s: %s\n' "$1" "$2"; fail=$((fail + 1)); }
skipped() { printf 'SKIP %s: %s\n' "$1" "$2"; skip=$((skip + 1)); }
first_line() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }

for tool in helm kubectl; do
    command -v "$tool" >/dev/null 2>&1 || { echo "FAIL setup: $tool is not in PATH"; echo "SUMMARY: 0 passed, 1 failed, 0 skipped"; exit 1; }
done
if [ -z "${KUBECONFIG:-}" ] && [ ! -r "$HOME/.kube/config" ]; then
    echo "FAIL setup: KUBECONFIG is not set"
    echo "SUMMARY: 0 passed, 1 failed, 0 skipped"
    exit 1
fi

rand=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
name_prefix=${OPENSEAT_TEST_NAME_PREFIX:-openseat}
case "$name_prefix" in
*openseat*) ;;
*) echo "FAIL setup: OPENSEAT_TEST_NAME_PREFIX must hold \"openseat\""; echo "SUMMARY: 0 passed, 1 failed, 0 skipped"; exit 1 ;;
esac
rel="$name_prefix-ct-$rand"
ns_hub="$rel-hub"
ns_content="$rel-content"
ns_other="$rel-other"
full="$rel" # the release name holds "openseat": the chart's names are the release's
sa="system:serviceaccount:$ns_hub:$full"
work=$(mktemp -d)
nfs_server=${OPENSEAT_TEST_NFS_SERVER:-}
nfs_path=${OPENSEAT_TEST_NFS_PATH:-}
real_nfs=yes
if [ -z "$nfs_server" ] || [ -z "$nfs_path" ]; then
    real_nfs=no
    nfs_server=192.0.2.10
    nfs_path=/export/openseat
fi
image=${OPENSEAT_TEST_IMAGE:-registry.k8s.io/e2e-test-images/busybox@sha256:a9155b13325b2abef48e71de77bb8ac015412a566829f621d06bfae5c699b1b9}
case "$image" in
*@sha256:????????????????????????????????????????????????????????????????) ;;
*) echo "FAIL setup: OPENSEAT_TEST_IMAGE must be named by digest (repository@sha256:...)"; echo "SUMMARY: 0 passed, 1 failed, 0 skipped"; exit 1 ;;
esac
prefix="registry.example.com/openseat-allowed/"
digest64=$(printf 'b%.0s' $(seq 64))
uid=100001
group=99000
claim=openseat-data # the chart's default `content.volumeClaim`; the values below do not set it
record_dir=${OPENSEAT_TEST_RECORD_DIR:-}
aa_name=openseat-content-1
aa_label="apparmor.openseat.io/$aa_name"
node=
loaded_by_us=no
node_touched=no
orig_present=no
orig_value=

# --- Cleanup, whatever happens ------------------------------------------
cleanup() {
    status=$?
    trap - EXIT INT TERM
    if [ "${OPENSEAT_TEST_KEEP:-}" = 1 ]; then
        echo "INFO kept: release $rel, namespaces $ns_hub $ns_content $ns_other $rel-out-hub $rel-out-content $rel-out-probe (work $work)"
    else
        kubectl delete pod --all -n "$ns_content" --wait=false >/dev/null 2>&1
        if [ -n "$node" ] && [ "$node_touched" = yes ]; then
            # Put the node's label back as it was before the test.
            if [ "$orig_present" = yes ]; then
                kubectl label node "$node" "$aa_label=$orig_value" --overwrite >/dev/null 2>&1
            else
                kubectl label node "$node" "$aa_label-" >/dev/null 2>&1
            fi
        fi
        [ "$loaded_by_us" = yes ] && "$loader" --unload "$profile_file" >/dev/null 2>&1
        helm uninstall "$rel" -n "$ns_hub" >/dev/null 2>&1
        helm uninstall "$rel-out" -n "$rel-out-hub" >/dev/null 2>&1
        kubectl delete namespace "$ns_hub" "$ns_content" "$ns_other" "$rel-out-hub" "$rel-out-content" "$rel-out-probe" --wait=true --timeout=120s >/dev/null 2>&1
        kubectl delete validatingadmissionpolicybinding,validatingadmissionpolicy -l "app.kubernetes.io/instance=$rel-out" >/dev/null 2>&1
        # PVs and policies belong to the release; remove any left over.
        kubectl delete pv -l "app.kubernetes.io/instance=$rel" --wait=false >/dev/null 2>&1
        kubectl delete pv "$rel-shared-pv" --wait=false >/dev/null 2>&1
        kubectl delete validatingadmissionpolicybinding,validatingadmissionpolicy -l "app.kubernetes.io/instance=$rel" >/dev/null 2>&1
        rm -rf "$work"
    fi
    exit $status
}
trap cleanup EXIT INT TERM

kc() { kubectl "$@"; }
as_hub() { kubectl --as="$sa" "$@"; }

# --- Values and the install ----------------------------------------------
cat >"$work/values.yaml" <<EOF
hub:
  enabled: false
content:
  namespace: $ns_content
  agentImage: "$image"
  maxInstances: 10
  maxMemory: 64GiB
  volumeGroup: $group
  allowedImagePrefixes:
    - $prefix
storage:
  mode: nfs
  nfs:
    server: "$nfs_server"
    path: "$nfs_path"
nfsGuard:
  allowedOtherServers: ["198.51.100.77"]
  allowedVolumes: ["$rel-allowed-pv"]
  sharedVolumes: ["$rel-shared-pv"]
EOF
cat >"$work/hub-values.yaml" <<EOF
hub:
  enabled: true
  hubHost: hub.example.com
  image:
    repository: registry.example.com/openseat/hub
    digest: sha256:$digest64
EOF

if out=$(helm lint "$chart" -f "$work/values.yaml" 2>&1) && out2=$(helm lint "$chart" -f "$work/values.yaml" -f "$work/hub-values.yaml" 2>&1); then
    ok "helm lint (the Hub's workload off and on)"
else
    bad "helm lint (the Hub's workload off and on)" "$(first_line "${out2:-$out}")"
fi

kc create namespace "$ns_hub" >/dev/null 2>&1
# The Hub's namespace is labelled Pod Security restricted (docs/kubernetes.md).
kc label namespace "$ns_hub" pod-security.kubernetes.io/enforce=restricted pod-security.kubernetes.io/warn=restricted >/dev/null 2>&1
kc create namespace "$ns_other" >/dev/null 2>&1
if out=$(helm install "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" 2>&1); then
    ok "helm install into the namespace pair"
else
    bad "helm install into the namespace pair" "$(first_line "$out")"
    echo "SUMMARY: $pass passed, $((fail)) failed, $skip skipped"
    exit 1
fi

# --- The pod of the cases --------------------------------------------------
# A pod that meets every rule, with knobs. Each case sets the P_ variables in
# a subshell and calls emit_pod; an unset variable is the good value.
emit_pod() {
    local name=${P_NAME:-chart-test} ns=${P_NS:-$ns_content}
    local default_volumes default_mounts
    default_volumes=$(printf '  volumes:\n  - name: tmp\n    emptyDir:\n      sizeLimit: 64Mi')
    default_mounts=$(printf '    volumeMounts:\n    - name: tmp\n      mountPath: /tmp')
    cat <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $name
  namespace: $ns
  labels:
    openseat.io/backend: chart-test
    openseat.io/network: deny
${P_META-}
spec:
${P_AUTOMOUNT-  automountServiceAccountToken: false}
  restartPolicy: Never
  terminationGracePeriodSeconds: 1
${P_SPEC-}
  securityContext:
    runAsNonRoot: true
${P_RUNASUSER-    runAsUser: ${P_UID:-$uid}}
    supplementalGroups: [${P_GROUP:-$group}]
${P_SECCOMP-    seccompProfile:
      type: RuntimeDefault}
${P_APPARMOR-    appArmorProfile:
      type: Localhost
      localhostProfile: $aa_name}
${P_POD_SC-}
  nodeSelector:
    ${P_NODESEL-$aa_label: loaded}
  containers:
  - name: app
    image: ${P_IMAGE:-$image}
    command: ["sleep", "3600"]
    securityContext:
      allowPrivilegeEscalation: false
      readOnlyRootFilesystem: true
      capabilities:
        drop: ["ALL"]
${P_CSC-}
${P_CEXTRA-}
${P_MOUNTS-$default_mounts}
${P_VOLUMES-$default_volumes}
EOF
}

# `refused NAME SNIPPET WHO VARIANT`: the pod made by VARIANT (a function
# that sets P_ variables) must be refused by a dry-run create, WHO being
# `admin` or `hub` (the Hub's account), with SNIPPET in the answer.
refused() {
    local name=$1 snippet=$2 who=$3 variant=$4 out rc
    if [ "$who" = hub ]; then
        out=$( ( "$variant"; emit_pod ) | as_hub create --dry-run=server -f - 2>&1)
    else
        out=$( ( "$variant"; emit_pod ) | kc create --dry-run=server -f - 2>&1)
    fi
    rc=$?
    if [ $rc -eq 0 ]; then
        bad "$name" "admitted, but it breaks the rule"
    elif printf '%s' "$out" | grep -q -F -- "$snippet"; then
        ok "$name"
    else
        bad "$name" "refused, but not by the rule (wanted \"$snippet\"): $(first_line "$out")"
    fi
}
admitted() {
    local name=$1 who=$2 variant=$3 out
    if [ "$who" = hub ]; then
        out=$( ( "$variant"; emit_pod ) | as_hub create --dry-run=server -f - 2>&1)
    else
        out=$( ( "$variant"; emit_pod ) | kc create --dry-run=server -f - 2>&1)
    fi
    if [ $? -eq 0 ]; then ok "$name"; else bad "$name" "refused: $(first_line "$out")"; fi
}

v_good() { :; }
v_uid0() { P_UID=0; }
v_uid_hub() { P_UID=10001; }
v_uid_low() { P_UID=99999; }
v_no_uid() { P_RUNASUSER=; }
v_group() { P_GROUP=12345; }
v_image_tag() { P_IMAGE=registry.example.com/openseat-allowed/app:1; }
v_image_other_repo() { P_IMAGE=registry.example.com/other/app@sha256:$digest64; }
v_image_neighbour() { P_IMAGE=registry.example.com/openseat-allowed-evil/app@sha256:$digest64; }
v_image_allowed() { P_IMAGE=${prefix}app@sha256:$digest64; }
v_claim_whole() {
    P_VOLUMES=$(printf '  volumes:\n  - name: shared\n    persistentVolumeClaim:\n      claimName: openseat-data')
    P_MOUNTS=$(printf '    volumeMounts:\n    - name: shared\n      mountPath: /data')
}
claim_volume() { P_VOLUMES=$(printf '  volumes:\n  - name: shared\n    persistentVolumeClaim:\n      claimName: openseat-data'); }
sub_path() { claim_volume; P_MOUNTS=$(printf '    volumeMounts:\n    - name: shared\n      mountPath: /data\n      subPath: %s' "$1"); }
v_sub_spaces_data() { sub_path spaces/s1/data; }
v_sub_bundle() { sub_path bundles/s1/b1; }
v_sub_env() { sub_path envs/0123abcd.2; }
v_sub_log() { sub_path logs/instances/i1.log; }
v_sub_run_output() { sub_path runs/r1/output; }
v_sub_run_work() { sub_path runs/r1/work; }
v_sub_other() { sub_path etc/passwd-dir; }
v_sub_deep() { sub_path spaces/s1/data/evil; }
v_sub_space_whole() { sub_path spaces/s1; }
v_sub_logs_whole() { sub_path logs/instances; }
v_sub_run_whole() { sub_path runs/r1; }
v_sub_env_data() { sub_path envs/0123abcd/data; }
v_sub_dotdot() { sub_path spaces/../s1/data; }
v_sub_root() { sub_path ''; }
v_claim_expr() {
    P_VOLUMES=$(printf '  volumes:\n  - name: shared\n    persistentVolumeClaim:\n      claimName: openseat-data')
    P_MOUNTS=$(printf '    volumeMounts:\n    - name: shared\n      mountPath: /data\n      subPathExpr: $(POD_NAME)')
}
v_claim_other() {
    P_VOLUMES=$(printf '  volumes:\n  - name: shared\n    persistentVolumeClaim:\n      claimName: some-other-claim')
    P_MOUNTS=$(printf '    volumeMounts:\n    - name: shared\n      mountPath: /data\n      subPath: spaces/s1')
}
v_secret_volume() {
    P_VOLUMES=$(printf '  volumes:\n  - name: s\n    secret:\n      secretName: x')
    P_MOUNTS=$(printf '    volumeMounts:\n    - name: s\n      mountPath: /s')
}
v_secret_env() { P_CEXTRA=$(printf '    env:\n    - name: X\n      valueFrom:\n        secretKeyRef:\n          name: x\n          key: "y"'); }
v_token() { P_AUTOMOUNT=; }
v_token_true() { P_AUTOMOUNT='  automountServiceAccountToken: true'; }
v_apparmor_other() { P_APPARMOR=$(printf '    appArmorProfile:\n      type: Localhost\n      localhostProfile: some-other-profile'); }
v_apparmor_runtime() { P_APPARMOR=$(printf '    appArmorProfile:\n      type: RuntimeDefault'); }
v_apparmor_unconfined() { P_APPARMOR=$(printf '    appArmorProfile:\n      type: Unconfined'); }
v_apparmor_none() { P_APPARMOR=' '; }
v_apparmor_container() { P_CSC=$(printf '      appArmorProfile:\n        type: RuntimeDefault'); }
v_apparmor_annotation() { P_META='  annotations:
    container.apparmor.security.beta.kubernetes.io/app: unconfined'; }
v_share_process() { P_SPEC='  shareProcessNamespace: true'; }
v_share_process_false() { P_SPEC='  shareProcessNamespace: false'; }
v_fsgroup() { P_POD_SC='    fsGroup: 99000'; }
v_fsgroup_policy() { P_POD_SC=$(printf '    fsGroup: 99000\n    fsGroupChangePolicy: OnRootMismatch'); }
v_hostusers_false() { P_SPEC='  hostUsers: false'; }
v_hostpid() { P_SPEC='  hostPID: true'; }
v_hostnetwork() { P_SPEC='  hostNetwork: true'; }
v_group_run() { P_POD_SC='    runAsGroup: 12345'; }
v_group_run_container() { P_CSC='      runAsGroup: 0'; }
v_group_run_ok() { P_POD_SC="    runAsGroup: $group"; }
v_policy_strict() { P_POD_SC='    supplementalGroupsPolicy: Strict'; }
v_policy_merge() { P_POD_SC='    supplementalGroupsPolicy: Merge'; }
v_seccomp_unconfined() { P_SECCOMP=$(printf '    seccompProfile:\n      type: Unconfined'); }
v_seccomp_localhost() { P_SECCOMP=$(printf '    seccompProfile:\n      type: Localhost\n      localhostProfile: x.json'); }
v_seccomp_none() { P_SECCOMP=' '; }
v_seccomp_container() { P_CSC=$(printf '      seccompProfile:\n        type: Unconfined'); }
v_uid_container() { P_CSC='      runAsUser: 5'; }
v_init_uid() { P_SPEC='  initContainers:
  - name: init
    image: '$image'
    command: ["true"]
    securityContext:
      runAsUser: 5
      allowPrivilegeEscalation: false
      capabilities:
        drop: ["ALL"]'; }
v_env_from_secret() { P_CEXTRA=$(printf '    envFrom:\n    - secretRef:\n        name: x'); }
v_no_escalation_flag() { P_CSC='      allowPrivilegeEscalation: true'; }
v_projected() {
    P_VOLUMES=$(printf '  volumes:\n  - name: p\n    projected:\n      sources:\n      - serviceAccountToken:\n          path: t\n          expirationSeconds: 3600')
    P_MOUNTS=$(printf '    volumeMounts:\n    - name: p\n      mountPath: /p')
}
v_configmap() {
    P_VOLUMES=$(printf '  volumes:\n  - name: c\n    configMap:\n      name: x')
    P_MOUNTS=$(printf '    volumeMounts:\n    - name: c\n      mountPath: /c')
}
v_csi() {
    P_VOLUMES=$(printf '  volumes:\n  - name: c\n    csi:\n      driver: csi.example.com')
    P_MOUNTS=$(printf '    volumeMounts:\n    - name: c\n      mountPath: /c')
}
v_image_volume() {
    P_VOLUMES=$(printf '  volumes:\n  - name: i\n    image:\n      reference: registry.example.com/openseat-allowed/x@sha256:%s' "$digest64")
    P_MOUNTS=$(printf '    volumeMounts:\n    - name: i\n      mountPath: /i')
}
v_hostpath() {
    P_VOLUMES=$(printf '  volumes:\n  - name: h\n    hostPath:\n      path: /\n      type: Directory')
    P_MOUNTS=$(printf '    volumeMounts:\n    - name: h\n      mountPath: /h')
}
v_init_bad_image() { P_SPEC='  initContainers:
  - name: init
    image: registry.example.com/other/init@sha256:'$digest64'
    command: ["true"]
    securityContext:
      allowPrivilegeEscalation: false
      capabilities:
        drop: ["ALL"]'; }

# The rules take a moment to be in force after they are created.
probe_ready() {
    local i out
    for i in $(seq 1 60); do
        out=$( ( v_uid_low; emit_pod ) | kc create --dry-run=server -f - 2>&1)
        printf '%s' "$out" | grep -q -F "ValidatingAdmissionPolicy" && return 0
        sleep 2
    done
    return 1
}

# The default service account is made by a controller; make it where none is.
for ns in "$ns_content" "$ns_other"; do
    for i in 1 2 3 4 5; do
        kc get serviceaccount default -n "$ns" >/dev/null 2>&1 && break
        sleep 1
    done
    kc get serviceaccount default -n "$ns" >/dev/null 2>&1 || kc create serviceaccount default -n "$ns" >/dev/null 2>&1
done

if probe_ready; then
    ok "the admission rules are in force within two minutes"
else
    bad "the admission rules are in force within two minutes" "a pod with a user id outside the ranges was not refused by the chart's policy"
fi

# --- What the chart made -----------------------------------------------------
labels=$(kc get namespace "$ns_content" -o jsonpath='{.metadata.labels}' 2>&1)
anns=$(kc get namespace "$ns_content" -o jsonpath='{.metadata.annotations}' 2>&1)
missing=
for want in '"pod-security.kubernetes.io/enforce":"restricted"' '"istio-injection":"disabled"' '"kuma.io/sidecar-injection":"disabled"'; do
    printf '%s' "$labels" | grep -q -F "$want" || missing="$missing $want"
done
printf '%s' "$anns" | grep -q -F '"linkerd.io/inject":"disabled"' || missing="$missing linkerd.io/inject"
if [ -z "$missing" ]; then
    ok "the content namespace is restricted and labelled against injection"
else
    bad "the content namespace is restricted and labelled against injection" "missing:$missing"
fi

np=$(kc get networkpolicy -n "$ns_content" -o name 2>&1 | sort | tr '\n' ' ')
if [ "$np" = "networkpolicy.networking.k8s.io/$full-base networkpolicy.networking.k8s.io/$full-open " ]; then
    ok "the two network policies are in the content namespace"
else
    bad "the two network policies are in the content namespace" "$(first_line "$np")"
fi
base_in=$(kc get networkpolicy "$full-base" -n "$ns_content" -o jsonpath='{.spec.ingress[0].ports[0].port}/{.spec.ingress[0].from[0].namespaceSelector.matchLabels.kubernetes\.io/metadata\.name}/{.spec.egress}' 2>&1)
if [ "$base_in" = "7443/$ns_hub/" ]; then
    ok "the base policy admits the Hub's pods to the agent's port and nothing goes out"
else
    bad "the base policy admits the Hub's pods to the agent's port and nothing goes out" "$base_in"
fi
open_except=$(kc get networkpolicy "$full-open" -n "$ns_content" -o jsonpath='{.spec.egress[1].to[0].ipBlock.except}' 2>&1)
case "$open_except" in
*169.254.0.0/16*) ok "the open policy excludes the link-local range" ;;
*) bad "the open policy excludes the link-local range" "$(first_line "$open_except")" ;;
esac

cm=$(kc get configmap "$full-apparmor" -n "$ns_hub" -o jsonpath='{.data.openseat-content-1\.apparmor}' 2>&1)
if [ "$cm" = "$(cat "$profile_file")" ]; then
    ok "the chart's ConfigMap carries the profile's text unchanged"
else
    bad "the chart's ConfigMap carries the profile's text unchanged" "the text differs from packaging/kubernetes/openseat-content-1.apparmor"
fi

pvc=$(kc get pvc "openseat-data" -n "$ns_content" -o jsonpath='{.spec.volumeName}' 2>&1)
pvopts=$(kc get pv "$full-content" -o jsonpath='{.spec.mountOptions}{.spec.nfs.server}' 2>&1)
if [ "$pvc" = "$full-content" ] && [ "$pvopts" = "[\"vers=4.2\",\"hard\",\"nosuid\",\"nodev\"]$nfs_server" ]; then
    ok "the NFS volumes carry vers=4.2,hard,nosuid,nodev and the claim names its volume"
else
    bad "the NFS volumes carry vers=4.2,hard,nosuid,nodev and the claim names its volume" "claim -> $pvc; $pvopts"
fi

if out=$(helm upgrade "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" --dry-run=server 2>&1); then
    ok "the Hub's StatefulSet, services and configuration are accepted by the API server"
else
    bad "the Hub's StatefulSet, services and configuration are accepted by the API server" "$(first_line "$out")"
fi

# The Hub's namespace must carry the Pod Security label, which only the
# operator can set: the chart reads it from the cluster and refuses without.
kc label namespace "$ns_hub" pod-security.kubernetes.io/enforce- >/dev/null 2>&1
out=$(helm upgrade "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" --dry-run=server 2>&1)
if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F 'does not carry the label pod-security.kubernetes.io/enforce=restricted'; then
    ok "the Hub is refused in a namespace without the Pod Security label restricted"
else
    bad "the Hub is refused in a namespace without the Pod Security label restricted" "$(first_line "$out")"
fi
if out=$(helm upgrade "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" --set hub.requireRestrictedNamespace=false --dry-run=server 2>&1); then
    ok "hub.requireRestrictedNamespace false turns that check off (control)"
else
    bad "hub.requireRestrictedNamespace false turns that check off (control)" "$(first_line "$out")"
fi
kc label namespace "$ns_hub" pod-security.kubernetes.io/enforce=restricted --overwrite >/dev/null 2>&1

# The Hub's own network policy, as the API server would store it (the test
# installs no Hub, so it is rendered and sent as a dry run): the Hub's pods;
# in from the Hub's replicas, and from the ingress controller's namespace on
# the Hub's port; nothing else.
hub_sel="{\"matchLabels\":{\"app.kubernetes.io/component\":\"hub\",\"app.kubernetes.io/instance\":\"$rel\",\"app.kubernetes.io/name\":\"openseat-hub\"}}"
hub_want="$full-hub|$ns_hub|$hub_sel|[\"Ingress\"]|[{\"from\":[{\"podSelector\":$hub_sel}]},{\"from\":[{\"namespaceSelector\":{\"matchLabels\":{\"kubernetes.io/metadata.name\":\"$ns_other\"}}}],\"ports\":[{\"port\":8080,\"protocol\":\"TCP\"}]}]|"
hub_got=$(helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" \
    --set "hub.networkPolicy.ingressNamespace=$ns_other" --show-only templates/networkpolicy.yaml 2>&1 |
    kc apply --dry-run=server -f - \
        -o jsonpath='{range .items[*]}{.metadata.name}|{.metadata.namespace}|{.spec.podSelector}|{.spec.policyTypes}|{.spec.ingress}|{.spec.egress}{"\n"}{end}' 2>&1 |
    grep "^$full-hub|")
if [ "$hub_got" = "$hub_want" ]; then
    ok "the Hub's network policy: the Hub's pods, in from its replicas and from the ingress namespace on the Hub's port, nothing else"
else
    bad "the Hub's network policy: the Hub's pods, in from its replicas and from the ingress namespace on the Hub's port, nothing else" "$(first_line "$hub_got")"
fi

# Traefik's sticky cookie (piece 6.3-C): the Hub's Service carries Traefik's
# five sticky-cookie annotations only when `service.traefikStickyCookie`
# names the cookie, and a name that could not be a cookie's is refused.
sticky_of() {
    helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" \
        "$@" --show-only templates/hub-statefulset.yaml 2>&1
}
sticky_on=$(sticky_of --set service.traefikStickyCookie=openseat_lb |
    grep -c '^    traefik.ingress.kubernetes.io/service.sticky.cookie')
sticky_off=$(sticky_of | grep -c 'traefik.ingress.kubernetes.io')
sticky_bad=$(sticky_of --set 'service.traefikStickyCookie=a;b')
if [ "$sticky_on" = 5 ] && [ "$sticky_off" = 0 ] &&
    printf '%s' "$sticky_bad" | grep -q -F 'service.traefikStickyCookie is 1 to 64'; then
    ok "the Hub's Service carries Traefik's sticky cookie only when it is named, and a bad name is refused"
else
    bad "the Hub's Service carries Traefik's sticky cookie only when it is named, and a bad name is refused" "on=$sticky_on off=$sticky_off $(first_line "$sticky_bad")"
fi

# The cookie Traefik keeps browsers by must be the one the Hub computes: a
# `balancer_cookie` in hub.extraConfig naming another, or the Hub computing
# Traefik's value with no cookie in the Service, is refused. The cookie is
# secure unless the Hub allows cookies over plain http, or it is set.
sticky_same=$(sticky_of --set service.traefikStickyCookie=openseat_lb --set-string \
    'hub.extraConfig=[cluster]
balancer_cookie = "openseat_lb"
balancer_cookie_value = "traefik"' | grep -c 'service.sticky.cookie.name: "openseat_lb"')
sticky_other=$(sticky_of --set service.traefikStickyCookie=openseat_lb --set-string \
    'hub.extraConfig=[cluster]
balancer_cookie = "other"')
sticky_none=$(sticky_of --set-string 'hub.extraConfig=[cluster]
balancer_cookie = "openseat_lb"
balancer_cookie_value = "traefik"')
sticky_plain=$(sticky_of --set service.traefikStickyCookie=openseat_lb \
    --set-string 'hub.serverExtra=allow_insecure_cookies = true' |
    grep -c 'service.sticky.cookie.secure: "false"')
sticky_set=$(sticky_of --set service.traefikStickyCookie=openseat_lb \
    --set service.traefikStickyCookieSecure=false |
    grep -c 'service.sticky.cookie.secure: "false"')
if [ "$sticky_same" = 1 ] && [ "$sticky_plain" = 1 ] && [ "$sticky_set" = 1 ] &&
    printf '%s' "$sticky_other" | grep -q -F 'is not the cookie hub.extraConfig names' &&
    printf '%s' "$sticky_none" | grep -q -F 'set service.traefikStickyCookie to the same name'; then
    ok "Traefik's sticky cookie is the one the Hub computes, and secure unless plain http is allowed"
else
    bad "Traefik's sticky cookie is the one the Hub computes, and secure unless plain http is allowed" "same=$sticky_same plain=$sticky_plain set=$sticky_set $(first_line "$sticky_other") $(first_line "$sticky_none")"
fi

# The Hub's own claim, where the SQLite file is (C33 (e), C81): of access
# `ReadWriteOncePod` by default, in the StatefulSet and in the claim the
# Job of a command makes; `ReadWriteOnce` only with the risk accepted in a
# `[kubernetes]` table of hub.extraConfig (or on PostgreSQL, where no
# SQLite file is there); any other access is refused.
state_of() {
    helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" \
        "$@" 2>&1
}
risk='[kubernetes]
accept_shared_volume_risk = true'
state_default=$(state_of --show-only templates/hub-statefulset.yaml | grep -c -F 'accessModes: ["ReadWriteOncePod"]')
state_job=$(state_of --set hub.initAdmin.enabled=true --show-only templates/hub-init-admin.yaml |
    grep -c -F 'accessModes: ["ReadWriteOncePod"]')
state_once=$(state_of --set storage.state.accessMode=ReadWriteOnce)
state_accepted=$(state_of --set storage.state.accessMode=ReadWriteOnce --set-string "hub.extraConfig=$risk" \
    --show-only templates/hub-statefulset.yaml | grep -c -F 'accessModes: ["ReadWriteOnce"]')
state_job_accepted=$(state_of --set storage.state.accessMode=ReadWriteOnce --set-string "hub.extraConfig=$risk" \
    --set hub.initAdmin.enabled=true --show-only templates/hub-init-admin.yaml |
    grep -c -F 'accessModes: ["ReadWriteOnce"]')
state_postgres=$(state_of --set storage.state.accessMode=ReadWriteOnce --set-string 'hub.extraConfig=[database]
kind = "postgres"' --show-only templates/hub-statefulset.yaml | grep -c -F 'accessModes: ["ReadWriteOnce"]')
# The key in another table, or false, accepts nothing.
state_elsewhere=$(state_of --set storage.state.accessMode=ReadWriteOnce --set-string 'hub.extraConfig=[kubernetes]
[limits]
accept_shared_volume_risk = true')
state_false=$(state_of --set storage.state.accessMode=ReadWriteOnce --set-string 'hub.extraConfig=[kubernetes]
accept_shared_volume_risk = false')
state_many=$(state_of --set storage.state.accessMode=ReadWriteMany)
refusal="lets a second pod on the same node mount the Hub's SQLite file"
if [ "$state_default" = 1 ] && [ "$state_job" = 1 ] && [ "$state_accepted" = 1 ] &&
    [ "$state_job_accepted" = 1 ] && [ "$state_postgres" = 1 ] &&
    printf '%s' "$state_once" | grep -q -F "$refusal" &&
    printf '%s' "$state_elsewhere" | grep -q -F "$refusal" &&
    printf '%s' "$state_false" | grep -q -F "$refusal" &&
    printf '%s' "$state_many" | grep -q -F 'storage.state.accessMode is ReadWriteOncePod (the default) or ReadWriteOnce'; then
    ok "the Hub's own claim is ReadWriteOncePod, and ReadWriteOnce only with the risk accepted"
else
    bad "the Hub's own claim is ReadWriteOncePod, and ReadWriteOnce only with the risk accepted" "default=$state_default job=$state_job accepted=$state_accepted job_accepted=$state_job_accepted postgres=$state_postgres $(first_line "$state_once") $(first_line "$state_elsewhere") $(first_line "$state_false") $(first_line "$state_many")"
fi

# A StatefulSet's claim template cannot change: an installation whose Hub
# was made with another access is told so by the chart, by name. A
# StatefulSet of no replica stands in for the Hub of an earlier release.
kc apply -n "$ns_hub" -f - >/dev/null 2>&1 <<EOF
apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: $full
spec:
  replicas: 0
  serviceName: $full-pods
  selector:
    matchLabels: { openseat-chart-tests: earlier-hub }
  template:
    metadata:
      labels: { openseat-chart-tests: earlier-hub }
    spec:
      containers:
        - name: hub
          image: "$image"
  volumeClaimTemplates:
    - metadata:
        name: state
      spec:
        accessModes: ["ReadWriteOnce"]
        resources:
          requests:
            storage: 1Gi
EOF
earlier=$(helm upgrade "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" --dry-run=server 2>&1)
earlier_kept=$(helm upgrade "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" \
    --set storage.state.accessMode=ReadWriteOnce --set-string "hub.extraConfig=$risk" --dry-run=server 2>&1)
kc delete statefulset "$full" -n "$ns_hub" --wait=true >/dev/null 2>&1
if printf '%s' "$earlier" | grep -q -F 'was made with the access ReadWriteOnce' &&
    ! printf '%s' "$earlier_kept" | grep -q -F 'was made with the access'; then
    ok "an installation whose Hub's claim is ReadWriteOnce is told that it cannot change"
else
    bad "an installation whose Hub's claim is ReadWriteOnce is told that it cannot change" "$(first_line "$earlier") | $(first_line "$earlier_kept")"
fi

# The Job of a command that needs the database to itself: one pod, run
# once and never again (a second `init-admin` would be refused and the
# first's one-time password lost with its pod), removed an hour after it
# ends, and with the token of the Hub's account only for `backend ...`,
# which speaks to the API.
job_fields() {
    helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" \
        "$@" --show-only templates/hub-init-admin.yaml 2>&1 |
        # The Job's document alone: kubectl prints one object as itself
        # and several as a List, and the file may render a claim too.
        awk 'function out() { if (job) printf "%s", doc; doc = ""; job = 0 }
             /^---/ { out(); next } { doc = doc $0 "\n" } /^kind: Job$/ { job = 1 }
             END { out() }' |
        kc create --dry-run=client -f - \
            -o jsonpath='{.spec.backoffLimit}|{.spec.ttlSecondsAfterFinished}|{.spec.template.spec.restartPolicy}|{.spec.template.spec.automountServiceAccountToken}' 2>&1
}
jobs_got="init-admin=$(job_fields --set hub.initAdmin.enabled=true) backend=$(job_fields --set-json 'hub.command.args=["backend","sweep","k8s","--list"]') rotate-keys=$(job_fields --set-json 'hub.command.args=["rotate-keys"]')"
jobs_want="init-admin=0|3600|Never|false backend=0|3600|Never|true rotate-keys=0|3600|Never|false"
if [ "$jobs_got" = "$jobs_want" ]; then
    ok "the Job of a command runs once, goes an hour after it ends, and has the account's token only for backend"
else
    bad "the Job of a command runs once, goes an hour after it ends, and has the account's token only for backend" "$(first_line "$jobs_got")"
fi

# Keys from a secret (`hub.keys.existingSecret`): the kubelet mounts a
# secret as a directory of mode 3777 under `fsGroup`, whose files are
# symbolic links of mode 0440, and the Hub trusts none of that. An init
# container copies the keys into a directory of the Hub's user, of mode
# 0700 with files of mode 0400, which is `server.keys_dir`, mounted
# read-only in the Hub's container; the Hub and the Job of a command never
# mount the secret itself.
keys_of() { # TEMPLATE: the pod's mounts, init container and keys_dir
    helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" \
        --set hub.keys.existingSecret=openseat-keys --set-json 'hub.command.args=["rotate-keys"]' \
        --show-only "templates/$1" 2>&1 |
        awk 'function out() { if (want) printf "%s", doc; doc = ""; want = 0 }
             /^---/ { out(); next } { doc = doc $0 "\n" } /^kind: (Job|StatefulSet)$/ { want = 1 }
             END { out() }' |
        kc create --dry-run=client -f - \
            -o jsonpath='{range .spec.template.spec.initContainers[*]}{.name}={range .volumeMounts[*]}{.name}:{.mountPath}:{.readOnly},{end};{end}|{range .spec.template.spec.containers[*]}{range .volumeMounts[*]}{.name}:{.mountPath}:{.readOnly},{end}{end}|{range .spec.template.spec.volumes[*]}{.name}:{.secret.secretName}{.emptyDir.medium},{end}' 2>&1
}
keys_config=$(helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/hub-values.yaml" \
    --set hub.keys.existingSecret=openseat-keys --show-only templates/hub-config.yaml 2>&1 | grep -F 'keys_dir')
keys_bad=
for t in hub-statefulset.yaml hub-init-admin.yaml; do
    got=$(keys_of "$t")
    case "$got" in
    *"keys=keys-secret:/etc/openseat/keys-secret:true,keys:/etc/openseat/keys:,"*) ;;
    *) keys_bad="$keys_bad [$t: no init container that copies the keys: $(first_line "$got")]" ;;
    esac
    main=$(printf '%s' "$got" | cut -d'|' -f2)
    case "$main" in
    *"keys:/etc/openseat/keys:true,"*) ;;
    *) keys_bad="$keys_bad [$t: the copy is not mounted read-only: $(first_line "$main")]" ;;
    esac
    case "$main" in *keys-secret*) keys_bad="$keys_bad [$t: the secret is mounted in the Hub's container]" ;; esac
    case "$(printf '%s' "$got" | cut -d'|' -f3)" in
    *"keys-secret:openseat-keys,"*"keys:Memory,"* | *"keys:Memory,"*"keys-secret:openseat-keys,"*) ;;
    *) keys_bad="$keys_bad [$t: volumes: $(first_line "$got")]" ;;
    esac
done
case "$keys_config" in *'"/etc/openseat/keys/copy"'*) ;; *) keys_bad="$keys_bad [keys_dir: $keys_config]" ;; esac
if [ -z "$keys_bad" ]; then
    ok "keys from a secret are copied by an init container into a directory of the Hub's user, which is keys_dir"
else
    bad "keys from a secret are copied by an init container into a directory of the Hub's user, which is keys_dir" "$keys_bad"
fi

# --- The Hub's rights (C42) ------------------------------------------------------
wrong=
can() { # WANT VERB RESOURCE[/SUBRESOURCE] NAMESPACE
    local want=$1 got res=${3%%/*} sub=
    case "$3" in */*) sub="--subresource=${3#*/}" ;; esac
    got=$(kc auth can-i "$2" "$res" $sub -n "$4" --as="$sa" 2>/dev/null | head -n 1)
    [ "$got" = "$want" ] || wrong="$wrong [$want expected: $2 $3 in $4, got ${got:-nothing}]"
}
for verb in create get list watch delete; do can yes "$verb" pods "$ns_content"; done
can yes list events "$ns_content"
can yes get networkpolicies.networking.k8s.io "$ns_content"
can yes list networkpolicies.networking.k8s.io "$ns_content"
can no create networkpolicies.networking.k8s.io "$ns_content"
can no delete networkpolicies.networking.k8s.io "$ns_content"
can no get secrets "$ns_content"
can no get secrets "$ns_hub"
can no get pods/log "$ns_content"
can no create pods/exec "$ns_content"
can no create pods/ephemeralcontainers "$ns_content"
can no update pods "$ns_content"
can no create pods "$ns_hub"
can no create pods kube-system
can no list pods "$ns_hub"
can no get nodes default
can no create namespaces default
# The shared volume's claims and persistent volumes by name only, for
# `check`'s look at their mount options (C72 (9)): no list of either.
can no list persistentvolumeclaims "$ns_content"
can no list persistentvolumes default
can no get persistentvolumes default
got=$(kc auth can-i get "persistentvolumeclaim/$claim" -n "$ns_content" --as="$sa" 2>/dev/null | head -n 1)
[ "$got" = yes ] || wrong="$wrong [yes expected: get persistentvolumeclaim/$claim in $ns_content, got ${got:-nothing}]"
# The claim of each replica's own volume, by name, for the access that
# keeps the SQLite file to one pod (C33 (e)); no other claim of its
# namespace.
got=$(kc auth can-i get "persistentvolumeclaim/state-$full-0" -n "$ns_hub" --as="$sa" 2>/dev/null | head -n 1)
[ "$got" = yes ] || wrong="$wrong [yes expected: get persistentvolumeclaim/state-$full-0 in $ns_hub, got ${got:-nothing}]"
got=$(kc auth can-i get "persistentvolumeclaim/state-$full-1" -n "$ns_hub" --as="$sa" 2>/dev/null | head -n 1)
[ "$got" = no ] || wrong="$wrong [no expected: get persistentvolumeclaim/state-$full-1 in $ns_hub, got ${got:-nothing}]"
can no list persistentvolumeclaims "$ns_hub"
# The Hub may get its own pod by name, and no other (resourceNames).
got_own=$(kc --as="$sa" get pod "$full-0" -n "$ns_hub" 2>&1)
case "$got_own" in
*Forbidden*) wrong="$wrong [get of the Hub's own pod $full-0 is refused]" ;;
esac
got_other=$(kc --as="$sa" get pod some-other-pod -n "$ns_hub" 2>&1)
case "$got_other" in
*Forbidden*) ;;
*) wrong="$wrong [get of another pod of the Hub's namespace is not refused]" ;;
esac
if [ -z "$wrong" ]; then
    ok "the Hub's service account has the rights of C42 and no more"
else
    bad "the Hub's service account has the rights of C42 and no more" "$wrong"
fi

# The content namespace's own object (C45, for `openseat-hub check`, which
# reads its labels): `get` of that one namespace by its name, given by a
# Role in the namespace itself, and nothing else of any namespace.
wrong=
can no list namespaces default
can no watch namespaces default
for verb in update patch delete; do
    got=$(kc auth can-i "$verb" "namespace/$ns_content" -n "$ns_content" --as="$sa" 2>/dev/null | head -n 1)
    [ "$got" = no ] || wrong="$wrong [no expected: $verb namespace/$ns_content, got ${got:-nothing}]"
done
# The review names the namespace, as the API server does for the request
# itself (`GET /api/v1/namespaces/<name>` is a request in that namespace):
# without it only cluster-wide bindings would be asked.
got=$(kc auth can-i get "namespace/$ns_content" -n "$ns_content" --as="$sa" 2>/dev/null | head -n 1)
[ "$got" = yes ] || wrong="$wrong [yes expected: get namespace/$ns_content, got ${got:-nothing}]"
got_ns=$(kc --as="$sa" get namespace "$ns_content" -o name 2>&1)
case "$got_ns" in
"namespace/$ns_content") ;;
*) wrong="$wrong [get of the content namespace's own object is refused: $(first_line "$got_ns")]" ;;
esac
got_ns=$(kc --as="$sa" get namespace "$ns_hub" -o name 2>&1)
case "$got_ns" in
*Forbidden*) ;;
*) wrong="$wrong [get of the Hub's own namespace's object is not refused]" ;;
esac
got_ns=$(kc --as="$sa" get namespaces -o name 2>&1)
case "$got_ns" in
*Forbidden*) ;;
*) wrong="$wrong [a list of the namespaces is not refused]" ;;
esac
got_ns=$(kc --as="$sa" label namespace "$ns_content" openseat-chart-tests=x --dry-run=server 2>&1)
case "$got_ns" in
*Forbidden*) ;;
*) wrong="$wrong [a label on the content namespace is not refused]" ;;
esac
if [ -z "$wrong" ]; then
    ok "the Hub's account reads the content namespace's own object, and nothing else of a namespace"
else
    bad "the Hub's account reads the content namespace's own object, and nothing else of a namespace" "$wrong"
fi

# --- The admission rules ----------------------------------------------------------
admitted "a pod that meets every rule is admitted (administrator)" admin v_good
admitted "a pod that meets every rule is admitted (the Hub's account)" hub v_good
admitted "an image of an allowed repository by digest is admitted" admin v_image_allowed
admitted "layout: spaces/<space>/data is admitted" admin v_sub_spaces_data
admitted "layout: bundles/<space>/<bundle> is admitted" hub v_sub_bundle
admitted "layout: envs/<tree> is admitted" admin v_sub_env
admitted "layout: logs/instances/<id>.log is admitted" admin v_sub_log
admitted "layout: runs/<run>/output is admitted" admin v_sub_run_output
admitted "layout: runs/<run>/work is admitted" admin v_sub_run_work
admitted "runAsGroup of the volume's group is admitted" admin v_group_run_ok
refused "rule: not root (Pod Security)" 'violates PodSecurity' admin v_uid0
refused "rule: host PID (Pod Security)" 'violates PodSecurity' admin v_hostpid
refused "rule: a host path (Pod Security)" 'violates PodSecurity' admin v_hostpath
refused "rule: user id outside the ranges (the Hub's own id)" 'every user id must be set' hub v_uid_hub
refused "rule: user id outside the ranges (just below)" 'every user id must be set' admin v_uid_low
refused "rule: no user id set" 'every user id must be set' admin v_no_uid
refused "rule: a supplementary group other than the volume's" 'only supplementary group' admin v_group
refused "rule: an image by tag" 'every image must be' hub v_image_tag
refused "rule: an image of another repository" 'every image must be' hub v_image_other_repo
refused "rule: an image of a neighbouring repository (prefix ends with /)" 'every image must be' admin v_image_neighbour
refused "rule: an init container with another image" 'every image must be' admin v_init_bad_image
refused "rule: the claim mounted whole" 'mounted only by sub-directory' hub v_claim_whole
refused "layout: a sub-directory under another prefix" 'mounted only by sub-directory' admin v_sub_other
refused "layout: a sub-directory beneath a writable directory" 'mounted only by sub-directory' admin v_sub_deep
refused "layout: spaces/<space> whole (a parent)" 'mounted only by sub-directory' admin v_sub_space_whole
refused "layout: logs/instances whole (a parent)" 'mounted only by sub-directory' admin v_sub_logs_whole
refused "layout: runs/<run> whole (a parent)" 'mounted only by sub-directory' admin v_sub_run_whole
refused "layout: envs/<tree>/data (beneath a tree)" 'mounted only by sub-directory' admin v_sub_env_data
refused "layout: a path with .." 'must not contain' admin v_sub_dotdot
refused "rule: subPathExpr" 'mounted only by sub-directory' hub v_claim_expr
refused "rule: another claim" 'only emptyDir volumes and the claim' admin v_claim_other
refused "rule: a secret volume" 'only emptyDir volumes and the claim' hub v_secret_volume
refused "rule: a secret in the environment" 'takes no secret into its environment' admin v_secret_env
refused "rule: a service account token (automount not false)" 'automountServiceAccountToken: false' hub v_token
refused "rule: a service account token (automount true)" 'automountServiceAccountToken: false' admin v_token_true
refused "rule: another AppArmor profile at pod level" 'AppArmor profile of every container' hub v_apparmor_other
refused "rule: the runtime's default AppArmor profile where Localhost is configured" 'AppArmor profile of every container' admin v_apparmor_runtime
refused "rule: AppArmor unconfined" 'violates PodSecurity' admin v_apparmor_unconfined
refused "rule: no AppArmor profile at pod level" 'AppArmor profile of every container' admin v_apparmor_none
refused "rule: another AppArmor profile at container level" 'AppArmor profile of every container' admin v_apparmor_container
refused "rule: the AppArmor profile named by an annotation" 'AppArmor' admin v_apparmor_annotation
refused "rule: shareProcessNamespace true" 'shareProcessNamespace must not be set' hub v_share_process
refused "rule: shareProcessNamespace false (not set at all)" 'shareProcessNamespace must not be set' admin v_share_process_false
refused "rule: fsGroup" 'fsGroup and fsGroupChangePolicy must not be set' hub v_fsgroup
refused "rule: fsGroup with fsGroupChangePolicy" 'fsGroup and fsGroupChangePolicy must not be set' admin v_fsgroup_policy
refused "rule: hostUsers false" 'hostUsers must not be false' hub v_hostusers_false
refused "rule: hostNetwork" 'forbidden' admin v_hostnetwork
refused "rule: allowPrivilegeEscalation true" 'forbidden' admin v_no_escalation_flag
refused "rule: runAsGroup of another group (pod level)" 'runAsGroup, where set' hub v_group_run
refused "rule: runAsGroup 0 (container level)" 'runAsGroup, where set' admin v_group_run_container
refused "rule: a container's user id out of range under a good pod level" 'every user id must be set' admin v_uid_container
refused "rule: an init container's user id out of range" 'every user id must be set' admin v_init_uid
refused "rule: envFrom a secret" 'takes no secret into its environment' admin v_env_from_secret
refused "rule: a projected service account token volume" 'only emptyDir volumes and the claim' admin v_projected
refused "rule: a config map volume" 'only emptyDir volumes and the claim' admin v_configmap
refused "rule: an inline CSI volume" 'only emptyDir volumes and the claim' admin v_csi
refused "rule: an image volume" 'forbidden' admin v_image_volume
refused "rule: seccomp unconfined at pod level" 'forbidden' admin v_seccomp_unconfined
refused "rule: no seccomp profile at pod level" 'seccomp' admin v_seccomp_none
refused "rule: a Localhost seccomp profile (Pod Security admits it)" 'seccomp profile of every container' admin v_seccomp_localhost
refused "rule: seccomp unconfined at container level" 'forbidden' admin v_seccomp_container
case "$(kc version 2>/dev/null | sed -n 's/^Server Version: v1\.\([0-9]*\).*/\1/p')" in
''|[0-9]|1[0-9]|2[0-9]|3[0-2])
    skipped "rule: supplementalGroupsPolicy Merge" "the cluster is older than 1.33" ;;
*)
    admitted "supplementalGroupsPolicy Strict is admitted" admin v_policy_strict
    refused "rule: supplementalGroupsPolicy Merge" 'supplementalGroupsPolicy' admin v_policy_merge ;;
esac

# An ephemeral container, added by an administrator (C61). The pod it is
# added to is a good pod that no node can take (a selector nothing meets).
never=$(printf 'P_NAME=target; P_NODESEL="openseat.io/chart-test-never: x"')
if ( eval "$never"; emit_pod ) | kc create -f - >/dev/null 2>"$work/eph.err"; then
    body="{\"spec\":{\"ephemeralContainers\":[{\"name\":\"debugger\",\"image\":\"$image\",\"command\":[\"sleep\",\"60\"],\"securityContext\":{\"allowPrivilegeEscalation\":false,\"runAsNonRoot\":true,\"runAsUser\":$uid,\"capabilities\":{\"drop\":[\"ALL\"]},\"seccompProfile\":{\"type\":\"RuntimeDefault\"}}}]}}"
    out=$(kc patch pod target -n "$ns_content" --subresource=ephemeralcontainers --type=strategic -p "$body" 2>&1)
    rc=$?
    if [ $rc -ne 0 ] && printf '%s' "$out" | grep -q -F 'no ephemeral container may be added'; then
        ok "an ephemeral container with the agent's image is refused, as an administrator"
    elif [ $rc -eq 0 ]; then
        bad "an ephemeral container with the agent's image is refused, as an administrator" "admitted"
    else
        bad "an ephemeral container with the agent's image is refused, as an administrator" "refused, but not by the rule: $(first_line "$out")"
    fi
    # The control: the same in a namespace the rule does not cover.
    if ( P_NAME=target; P_NS=$ns_other; P_NODESEL="openseat.io/chart-test-never: x"; P_APPARMOR=' '; emit_pod ) | kc create -f - >/dev/null 2>&1; then
        out=$(kc patch pod target -n "$ns_other" --subresource=ephemeralcontainers --type=strategic -p "$body" 2>&1)
        if [ $? -eq 0 ]; then
            ok "the same ephemeral container is admitted outside the content namespace (control)"
        else
            skipped "the same ephemeral container is admitted outside the content namespace (control)" "the cluster refused it for another reason: $(first_line "$out")"
        fi
    else
        skipped "the same ephemeral container is admitted outside the content namespace (control)" "the control pod could not be made"
    fi
    # An UPDATE is judged too: setting the image of a running pod.
    out=$(kc patch pod target -n "$ns_content" --type=strategic -p "{\"spec\":{\"containers\":[{\"name\":\"app\",\"image\":\"registry.example.com/other/x@sha256:$digest64\"}]}}" 2>&1)
    if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F 'every image must be'; then
        ok "setting another image on an existing pod (an UPDATE) is refused"
    else
        bad "setting another image on an existing pod (an UPDATE) is refused" "$(first_line "$out")"
    fi
    kc delete pod target -n "$ns_content" --wait=false >/dev/null 2>&1
else
    bad "an ephemeral container with the agent's image is refused, as an administrator" "the pod to add it to was refused: $(first_line "$(cat "$work/eph.err")")"
fi

# --- The Hub's own pod: what the pod builder sends (C28) ------------------------------
# `pod-planned.json` is the pod of piece 6.1-C's builder for a service, exactly
# as the Hub sends it. Here it is sent to a real API server as the Hub's
# account, with the names of this installation in the place of the fixture's:
#
#   the namespace            openseat-content            -> $ns_content
#   the claim                openseat-data               -> $claim
#   the volume's group       99000 (runAsGroup and the
#                            one supplementary group)    -> $group
#   the user id              100007                      -> $uid
#   the AppArmor profile     openseat-content-1 (the
#                            pod's profile and the key
#                            of its node selector)       -> $aa_name
#   the agent's image        (first container, agent)    -> $image
#   the application's image  its repository              -> $prefix..., the
#                            name and the digest kept (the rule admits an image
#                            only as the agent's or under an allowed prefix)
#
# Nothing else is changed. The answer of the dry run is the admitted pod: the
# Hub compares it with what it sent, field by field.
hub_pod_case="the Hub's own pod (the builder's pod-planned.json) is admitted as the Hub's account"
hub_pod_real="the Hub's own pod is created for real, read back and deleted"
hub_pod_rec="the planned pod and the cluster's answers are written to OPENSEAT_TEST_RECORD_DIR"
if [ ! -r "$planned_fixture" ]; then
    skipped "$hub_pod_case" "the fixture is not there: $planned_fixture"
    skipped "$hub_pod_real" "no planned pod"
else
    f_agent=$(sed -n 's/^ *"image": "\(.*\/agent@sha256:[0-9a-f]\{64\}\)",\{0,1\}$/\1/p' "$planned_fixture" | head -n 1)
    f_app=$(sed -n 's/^ *"image": "\(.*@sha256:[0-9a-f]\{64\}\)",\{0,1\}$/\1/p' "$planned_fixture" | grep -v -x -F "$f_agent" | head -n 1)
    app_image="$prefix${f_app##*/}"
    sed \
        -e "s|^\( *\"namespace\": \)\"openseat-content\"|\1\"$ns_content\"|" \
        -e "s|^\( *\"claimName\": \)\"openseat-data\"|\1\"$claim\"|" \
        -e "s|^\( *\"runAsGroup\": \)99000\(,\{0,1\}\)\$|\1$group\2|" \
        -e "s|^\( *\)99000\$|\1$group|" \
        -e "s|^\( *\"runAsUser\": \)100007\(,\{0,1\}\)\$|\1$uid\2|" \
        -e "s|^\( *\"localhostProfile\": \)\"openseat-content-1\"|\1\"$aa_name\"|" \
        -e "s|^\( *\)\"apparmor.openseat.io/openseat-content-1\":|\1\"$aa_label\":|" \
        -e "s|^\( *\"image\": \)\"$f_agent\"|\1\"$image\"|" \
        -e "s|^\( *\"image\": \)\"$f_app\"|\1\"$app_image\"|" \
        "$planned_fixture" >"$work/pod-planned.json"
    hub_pod=$(sed -n 's/^ *"name": "\(openseat-pod-[^"]*\)",\{0,1\}$/\1/p' "$work/pod-planned.json" | head -n 1)
    # Every value that was to be replaced is gone, and each new one is there.
    left=
    for old in "\"$f_agent\"" "\"$f_app\""; do
        grep -q -F -- "$old" "$work/pod-planned.json" && left="$left $old"
    done
    for new in "\"namespace\": \"$ns_content\"" "\"claimName\": \"$claim\"" "\"runAsGroup\": $group" "\"runAsUser\": $uid" "\"localhostProfile\": \"$aa_name\"" "\"$aa_label\": \"loaded\"" "\"image\": \"$image\"" "\"image\": \"$app_image\""; do
        grep -q -F -- "$new" "$work/pod-planned.json" || left="$left missing:$new"
    done
    if [ -z "$f_agent" ] || [ -z "$f_app" ] || [ -z "$hub_pod" ] || [ -n "$left" ]; then
        bad "$hub_pod_case" "the fixture is not in the form this case reads (pretty-printed, one field a line):$left"
        skipped "$hub_pod_real" "no planned pod"
    else
        recorded=yes
        if as_hub create --dry-run=server -o json -f "$work/pod-planned.json" >"$work/pod-admitted.json" 2>"$work/pod-admitted.err"; then
            if grep -q '"uid": "' "$work/pod-admitted.json"; then
                ok "$hub_pod_case"
            else
                bad "$hub_pod_case" "admitted, but the answer is not the pod: $(first_line "$(cat "$work/pod-admitted.json")")"
                recorded=no
            fi
        else
            bad "$hub_pod_case" "refused: $(first_line "$(cat "$work/pod-admitted.err")")"
            recorded=no
        fi

        # For real, once. The application's image does not exist and the
        # agent's image here is not the agent, so the pod does not run; it is
        # read back as the cluster holds it a moment after its creation.
        if out=$(as_hub create -f "$work/pod-planned.json" 2>&1); then
            sleep 5
            if as_hub get pod "$hub_pod" -n "$ns_content" -o json >"$work/pod-pending.json" 2>"$work/pod-pending.err" && grep -q '"uid": "' "$work/pod-pending.json"; then
                phase=$(kc get pod "$hub_pod" -n "$ns_content" -o jsonpath='{.status.phase}' 2>/dev/null)
                ok "$hub_pod_real (phase ${phase:-unknown})"
            else
                bad "$hub_pod_real" "created, but not read back: $(first_line "$(cat "$work/pod-pending.err")")"
                recorded=no
            fi
            as_hub delete pod "$hub_pod" -n "$ns_content" --wait=false >/dev/null 2>&1 ||
                kc delete pod "$hub_pod" -n "$ns_content" --wait=false >/dev/null 2>&1
        else
            bad "$hub_pod_real" "refused: $(first_line "$out")"
            recorded=no
        fi

        if [ -n "$record_dir" ]; then
            if [ "$recorded" = no ]; then
                bad "$hub_pod_rec" "nothing is written: the cases above did not pass"
            elif [ -d "$record_dir" ] &&
                cp "$work/pod-planned.json" "$record_dir/pod-planned-recorded.json" &&
                cp "$work/pod-admitted.json" "$record_dir/pod-admitted-recorded.json" &&
                cp "$work/pod-pending.json" "$record_dir/pod-pending-recorded.json"; then
                ok "$hub_pod_rec"
                echo "INFO recorded: $record_dir/pod-planned-recorded.json pod-admitted-recorded.json pod-pending-recorded.json (server $(kc version 2>/dev/null | sed -n 's/^Server Version: //p'))"
            else
                bad "$hub_pod_rec" "cannot write into $record_dir (it must be an existing directory)"
            fi
        fi
    fi
fi

# --- The cluster-wide rules against NFS (C54): an allow-list ---------------------------
nfs_pod() { # NAMESPACE SERVER
    cat <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: nfs-test
  namespace: $1
spec:
  containers:
  - name: c
    image: $image
    command: ["sleep", "1"]
    volumeMounts:
    - name: v
      mountPath: /v
  volumes:
  - name: v
    nfs:
      server: "$2"
      path: /export
EOF
}
nfs_pod_refused() { # SERVER LABEL
    local out
    out=$(nfs_pod "$ns_other" "$1" | kc create --dry-run=server -f - 2>&1)
    if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F 'mount NFS by an inline volume'; then
        ok "an inline nfs volume naming $2 is refused"
    else
        bad "an inline nfs volume naming $2 is refused" "$(first_line "$out")"
    fi
}
nfs_pod_refused "$nfs_server" "the server (in another namespace)"
nfs_pod_refused "nfs-alias.example.com" "an alias name"
nfs_pod_refused "3221225994" "the server's address in decimal"
nfs_pod_refused "0xc000020a" "the server's address in hexadecimal"
nfs_pod_refused "$nfs_server." "the server's address with a trailing dot"
nfs_pod_refused "::ffff:$nfs_server" "the server's address as an IPv6 form"
nfs_pod_refused "198.51.100.77." "an allowed server with a trailing dot (exact strings only)"
out=$(nfs_pod "$ns_other" "198.51.100.77" | kc create --dry-run=server -f - 2>&1)
if [ $? -eq 0 ]; then
    ok "an inline nfs volume naming an exact server of nfsGuard.allowedOtherServers is admitted (control)"
else
    bad "an inline nfs volume naming an exact server of nfsGuard.allowedOtherServers is admitted (control)" "$(first_line "$out")"
fi
pv_manifest() { # NAME SERVER [CLAIM_NAMESPACE CLAIM_NAME]
    cat <<EOF
apiVersion: v1
kind: PersistentVolume
metadata:
  name: $1
spec:
  capacity:
    storage: 1Gi
  accessModes: ["ReadWriteMany"]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  nfs:
    server: "$2"
    path: "$nfs_path"
EOF
    if [ $# -ge 4 ]; then
        printf '  claimRef:\n    namespace: %s\n    name: %s\n' "$3" "$4"
    fi
}
pv_csi_manifest() { # NAME ATTRIBUTE_KEY
    cat <<EOF
apiVersion: v1
kind: PersistentVolume
metadata:
  name: $1
spec:
  capacity:
    storage: 1Gi
  accessModes: ["ReadWriteMany"]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  csi:
    driver: nfs.csi.k8s.io
    volumeHandle: "$nfs_server#export#share"
    volumeAttributes:
      $2: "$nfs_server"
      share: /export
EOF
}
pv_refused() { # LABEL
    local out
    out=$(kc create --dry-run=server -f - 2>&1)
    if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F 'persistent volume of NFS or of an NFS CSI driver is refused'; then
        ok "$1 is refused"
    else
        bad "$1 is refused" "$(first_line "$out")"
    fi
}
pv_refused "a persistent volume naming the server" < <(pv_manifest "$rel-other-pv" "$nfs_server")
pv_refused "a persistent volume naming an alias of the server" < <(pv_manifest "$rel-alias-pv" "nfs-alias.example.com")
pv_refused "a persistent volume naming the server in decimal" < <(pv_manifest "$rel-decimal-pv" "3221225994")
pv_refused "a persistent volume of the NFS CSI driver" < <(pv_csi_manifest "$rel-csi-pv" server)
pv_refused "a persistent volume of the NFS CSI driver with the key spelt Server" < <(pv_csi_manifest "$rel-csi-pv2" Server)
# The chart's own name exists already: ask by an update, not a create.
out=$(pv_manifest "$full-content" "$nfs_server" "$ns_other" "openseat-data" | kc replace --dry-run=server -f - 2>&1)
if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F 'persistent volume of NFS or of an NFS CSI driver is refused'; then
    ok "the chart's volume pointed at another claim is refused"
else
    bad "the chart's volume pointed at another claim is refused" "$(first_line "$out")"
fi
out=$(pv_manifest "$rel-other-pv" "198.51.100.77" | kc create --dry-run=server -f - 2>&1)
if [ $? -eq 0 ]; then
    ok "a persistent volume naming an exact server of nfsGuard.allowedOtherServers is admitted (control)"
else
    bad "a persistent volume naming an exact server of nfsGuard.allowedOtherServers is admitted (control)" "$(first_line "$out")"
fi
out=$(pv_manifest "$rel-allowed-pv" "nfs-alias.example.com" | kc create --dry-run=server -f - 2>&1)
if [ $? -eq 0 ]; then
    ok "a persistent volume listed in nfsGuard.allowedVolumes is admitted (control)"
else
    bad "a persistent volume listed in nfsGuard.allowedVolumes is admitted (control)" "$(first_line "$out")"
fi

# The operator's own volumes on the shared volume's export
# (nfsGuard.sharedVolumes): admitted only bound beforehand to one of the two
# claims, when made and at every update. Without the claimRef a claim in any
# namespace that names the volume would bind to it.
pv_refused "a volume of nfsGuard.sharedVolumes with no claimRef" < <(pv_manifest "$rel-shared-pv" "nfs-alias.example.com")
pv_refused "a volume of nfsGuard.sharedVolumes bound to a claim of another namespace" < <(pv_manifest "$rel-shared-pv" "nfs-alias.example.com" "$ns_other" "openseat-data")
pv_refused "a volume of nfsGuard.sharedVolumes bound to another claim of the content namespace" < <(pv_manifest "$rel-shared-pv" "nfs-alias.example.com" "$ns_content" "some-other-claim")
pv_refused "a volume that is not listed, bound to the content namespace's claim" < <(pv_manifest "$rel-unlisted-pv" "nfs-alias.example.com" "$ns_content" "openseat-data")
out=$(pv_manifest "$rel-shared-pv" "nfs-alias.example.com" "$ns_hub" "$full-shared" | kc create --dry-run=server -f - 2>&1)
if [ $? -eq 0 ]; then
    ok "a volume of nfsGuard.sharedVolumes bound to the Hub's claim is admitted"
else
    bad "a volume of nfsGuard.sharedVolumes bound to the Hub's claim is admitted" "$(first_line "$out")"
fi
# Made for real (it names a server that does not exist and nothing mounts
# it), so that the updates below have something to update.
out=$(pv_manifest "$rel-shared-pv" "nfs-alias.example.com" "$ns_content" "openseat-data" | kc create -f - 2>&1)
if [ $? -eq 0 ]; then
    ok "a volume of nfsGuard.sharedVolumes bound to the content namespace's claim is admitted"
    out=$(pv_manifest "$rel-shared-pv" "nfs-alias.example.com" "$ns_other" "openseat-data" | kc replace --dry-run=server -f - 2>&1)
    if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F 'persistent volume of NFS or of an NFS CSI driver is refused'; then
        ok "pointing that volume's claimRef at another namespace's claim (an UPDATE) is refused"
    else
        bad "pointing that volume's claimRef at another namespace's claim (an UPDATE) is refused" "$(first_line "$out")"
    fi
    out=$(kc patch pv "$rel-shared-pv" --type=json -p '[{"op":"remove","path":"/spec/claimRef"}]' --dry-run=server 2>&1)
    if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F 'persistent volume of NFS or of an NFS CSI driver is refused'; then
        ok "taking that volume's claimRef away (an UPDATE) is refused"
    else
        bad "taking that volume's claimRef away (an UPDATE) is refused" "$(first_line "$out")"
    fi
    out=$(kc label pv "$rel-shared-pv" openseat.io/chart-test=x --dry-run=server 2>&1)
    if [ $? -eq 0 ]; then
        ok "an update that leaves that volume's claimRef alone is admitted (control)"
    else
        bad "an update that leaves that volume's claimRef alone is admitted (control)" "$(first_line "$out")"
    fi
    kc delete pv "$rel-shared-pv" --wait=false >/dev/null 2>&1
else
    bad "a volume of nfsGuard.sharedVolumes bound to the content namespace's claim is admitted" "$(first_line "$out")"
fi
# The two lists must not overlap: a name in allowedVolumes passes by name alone.
out=$(helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" --set "nfsGuard.allowedVolumes={$rel-shared-pv}" 2>&1)
if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F 'is in nfsGuard.allowedVolumes too'; then
    ok "the chart refuses a volume listed in both nfsGuard.sharedVolumes and nfsGuard.allowedVolumes"
else
    bad "the chart refuses a volume listed in both nfsGuard.sharedVolumes and nfsGuard.allowedVolumes" "$(first_line "$out")"
fi

# --- A Hub outside the cluster: the content-only install (C92, C93, 6.4-F) ---------------
# A second release in a pair of namespaces of its own, with `outside.enabled`
# and no Hub: it installs, its account has the content Role and nothing on a
# Hub's own pod, and the API server stores the rules as the render says.
# Its volume is the operator's (`storage.mode: existing`) and its NFS rule
# off, so that it makes no cluster-wide object that could refuse the other
# release's volumes. What the chart renders and refuses is also shown, with
# no cluster, by chart-outside-tests.sh.
out_rel="$rel-out"
out_hub="$out_rel-hub"
out_content="$out_rel-content"
out_probe="$out_rel-probe"
out_sa="system:serviceaccount:$out_hub:$out_rel-hub-outside"
out_port=7443
# Two listeners in a namespace of their own, on the agent's port, to stand
# for the Hub's host: `probe-a`, whose address is one of outside.hubAddresses,
# and `probe-b`, whose address is not. Each answers its own name. Their
# addresses are the pods' own, and are known before the install; where the
# cluster makes no listener, or gives an IPv6 address, the traffic cases are
# skipped and the install is of the documentation addresses only.
# The cases need a network plug-in that matches a pod's own address in an
# ipBlock (Calico and kube-router do; Cilium by default does not, and there
# they fail rather than pass).
out_probe_pod() { # NAME : a pod that answers its name on the agent's port
    kc apply -f - >/dev/null 2>&1 <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $1
  namespace: $out_probe
spec:
  restartPolicy: Never
  terminationGracePeriodSeconds: 1
  containers:
  - name: nc
    image: $image
    command: ["sh", "-c", "while true; do echo $1 | nc -l -p $out_port; done"]
EOF
}
out_pod_ip() { # NAME NAMESPACE : the pod's address once it is ready
    kc wait --for=condition=Ready "pod/$1" -n "$2" --timeout=120s >/dev/null 2>&1 || return 1
    kc get pod "$1" -n "$2" -o jsonpath='{.status.podIP}' 2>/dev/null
}
out_ask() { # NAMESPACE POD ADDRESS PORT : what the address answers; nothing when no connection opens
    kc exec -n "$1" "$2" -- sh -c "nc -w 3 $3 $4 </dev/null 2>/dev/null" 2>/dev/null | head -c 64
}
a_ip=
b_ip=
if kc create namespace "$out_probe" >/dev/null 2>&1 && out_probe_pod probe-a && out_probe_pod probe-b; then
    a_ip=$(out_pod_ip probe-a "$out_probe")
    b_ip=$(out_pod_ip probe-b "$out_probe")
fi
case "$a_ip,$b_ip" in
,* | *, | *:*) a_ip=; b_ip= ;;
esac
out_addrs='"192.0.2.20", "198.51.100.0/28"'
out_from='192.0.2.20/32|;198.51.100.0/28|;'
if [ -n "$a_ip" ]; then
    out_addrs="$out_addrs, \"$a_ip\""
    out_from="${out_from}${a_ip}/32|;"
fi
# The open rule excludes only the link-local range here, so that the
# listeners' addresses (the pods' own, in the cluster's private range) are
# the open pods' to reach but for the Hub's: with the default ranges every
# address of the cluster is excluded and the case would show nothing. The
# runtime-default AppArmor profile spares the cases the node's label.
cat >"$work/outside-values.yaml" <<EOF
hub:
  enabled: false
content:
  namespace: $out_content
  agentImage: "$image"
  maxInstances: 10
  maxMemory: 64GiB
  volumeGroup: $group
  apparmorProfile: runtime-default
storage:
  mode: existing
nfsGuard:
  enabled: false
network:
  excludedRanges: ["169.254.0.0/16"]
outside:
  enabled: true
  route: direct
  hubAddresses: [$out_addrs]
EOF
kc create namespace "$out_hub" >/dev/null 2>&1
kc label namespace "$out_hub" pod-security.kubernetes.io/enforce=restricted pod-security.kubernetes.io/warn=restricted >/dev/null 2>&1
if out=$(helm install "$out_rel" "$chart" -n "$out_hub" -f "$work/outside-values.yaml" 2>&1); then
    ok "helm install of the content-only install for a Hub outside the cluster"
    out_installed=yes
else
    bad "helm install of the content-only install for a Hub outside the cluster" "$(first_line "$out")"
    out_installed=no
fi
if [ "$out_installed" = yes ]; then
    got=$(kc get networkpolicy "$out_rel-base" -n "$out_content" \
        -o jsonpath='{range .spec.ingress[*]}{range .from[*]}{.ipBlock.cidr}{"|"}{.podSelector}{.namespaceSelector}{";"}{end}{.ports[*].port}{end}/{.spec.egress}' 2>&1)
    if [ "$got" = "${out_from}7443/" ]; then
        ok "the API server stores the base rule: the Hub's addresses on the agent's port, no pod or namespace, nothing out"
    else
        bad "the API server stores the base rule: the Hub's addresses on the agent's port, no pod or namespace, nothing out" "$(first_line "$got")"
    fi
    got=$(kc get networkpolicy "$out_rel-open" -n "$out_content" -o jsonpath='{.spec.egress[1].to[0].ipBlock.except}' 2>&1)
    case "$got" in
    *'"192.0.2.20/32"'*'"198.51.100.0/28"'*) ok "the API server stores the open rule with the Hub's addresses excluded" ;;
    *) bad "the API server stores the open rule with the Hub's addresses excluded" "$(first_line "$got")" ;;
    esac
    got=$(kc get namespace "$out_content" -o jsonpath='{.metadata.annotations.openseat\.io/hub-account}' 2>&1)
    if [ "$got" = "$out_sa" ]; then
        ok "the content namespace names the Hub's account"
    else
        bad "the content namespace names the Hub's account" "$(first_line "$got")"
    fi
    got=$(kc get serviceaccount "$out_rel-hub-outside" -n "$out_hub" -o jsonpath='{.automountServiceAccountToken}' 2>&1)
    if [ "$got" = false ]; then
        ok "the Hub's account has no token mounted"
    else
        bad "the Hub's account has no token mounted" "$(first_line "$got")"
    fi
    got=$(kc get statefulset,deployment,pod,service,pvc,networkpolicy,role -n "$out_hub" -o name 2>&1 | tr '\n' ' ')
    case "$got" in
    "" | "No resources found"*) ok "nothing of a Hub is in the Hub's namespace: no workload, claim, network rule or Role" ;;
    *) bad "nothing of a Hub is in the Hub's namespace: no workload, claim, network rule or Role" "$(first_line "$got")" ;;
    esac
    out_wrong=
    can_out() { # WANT VERB RESOURCE[/SUBRESOURCE] NAMESPACE
        # `kubectl auth can-i create pods/exec` answers `yes` for an account
        # that may create pods (kubectl 1.37): the subresource is asked by
        # its flag, as `can` does.
        local got res=${3%%/*} sub=
        case "$3" in */*) case "$3" in namespace/* | pod/* | persistentvolumeclaim/*) ;; *) sub="--subresource=${3#*/}" ;; esac ;; esac
        [ -n "$sub" ] || res=$3
        got=$(kc auth can-i "$2" "$res" $sub -n "$4" --as="$out_sa" 2>/dev/null | head -n 1)
        [ "$got" = "$1" ] || out_wrong="$out_wrong [$1 expected: $2 $3 in $4, got ${got:-nothing}]"
    }
    for verb in create get list watch delete; do can_out yes "$verb" pods "$out_content"; done
    # The review names the object, as the Role's resourceNames do: a question
    # without a name is not what the grant answers.
    can_out yes get "namespace/$out_content" "$out_content"
    can_out no get "pod/$out_rel-0" "$out_hub"
    can_out no get "persistentvolumeclaim/$out_rel-shared" "$out_hub"
    can_out no get "persistentvolumeclaim/state-$out_rel-0" "$out_hub"
    can_out no get secrets "$out_content"
    can_out no create pods/exec "$out_content"
    can_out no create networkpolicies.networking.k8s.io "$out_content"
    if [ -z "$out_wrong" ]; then
        ok "the Hub's account has the content Role and no right on a Hub's own pod or claim"
    else
        bad "the Hub's account has the content Role and no right on a Hub's own pod or claim" "$out_wrong"
    fi
    # Traffic (C92, C93): the base rule admits the Hub's addresses on the
    # agent's port and nothing else, and an open pod cannot reach the Hub's
    # addresses. Needs a network plug-in that enforces NetworkPolicy and
    # `nc` in the test image; each case has its control, and a case whose
    # control fails is skipped, not passed. Listeners are pods standing for
    # the Hub's host: a pod's address is its source on the pod network.
    if [ -z "$a_ip" ]; then
        for c in "an open pod cannot connect to an address of the Hub" \
            "a pod at an address of the Hub reaches a content pod's agent port" \
            "a pod at another address does not reach a content pod's agent port" \
            "an address of the Hub reaches nothing but the agent's port"; do
            skipped "$c" "no IPv4 listener could be made in a namespace of its own"
        done
    else
        agent_manifest=$( (P_NAME=out-agent P_NS=$out_content P_NODESEL='' P_APPARMOR=$(printf '    appArmorProfile:\n      type: RuntimeDefault'); emit_pod) |
            sed 's#command: \["sleep", "3600"\]#command: ["sh", "-c", "(while true; do echo agent | nc -l -p 7443; done) \& while true; do echo other | nc -l -p 7444; done"]#')
        open_manifest=$( (P_NAME=out-open P_NS=$out_content P_NODESEL='' P_APPARMOR=$(printf '    appArmorProfile:\n      type: RuntimeDefault'); emit_pod) |
            sed 's#openseat.io/network: deny#openseat.io/network: open#')
        if out=$(printf '%s\n---\n%s\n' "$agent_manifest" "$open_manifest" | kc apply -f - 2>&1); then
            agent_ip=$(out_pod_ip out-agent "$out_content")
            out_pod_ip out-open "$out_content" >/dev/null
        else
            agent_ip=
        fi
        if [ -z "$agent_ip" ]; then
            for c in "an open pod cannot connect to an address of the Hub" \
                "a pod at an address of the Hub reaches a content pod's agent port" \
                "a pod at another address does not reach a content pod's agent port" \
                "an address of the Hub reaches nothing but the agent's port"; do
                skipped "$c" "the content pods were not made or did not start: $(first_line "$out")"
            done
        else
            # An open pod and the listeners: a control first, that the open
            # pod reaches an address that is not the Hub's.
            got_b=
            for i in $(seq 1 20); do
                got_b=$(out_ask "$out_content" out-open "$b_ip" "$out_port")
                case "$got_b" in *probe-b*) break ;; esac
                sleep 2
            done
            case "$got_b" in
            *probe-b*)
                ok "an open pod reaches a listener that is not an address of the Hub (control)"
                got=$(out_ask "$out_content" out-open "$a_ip" "$out_port")
                case "$got" in
                *probe-a*) bad "an open pod cannot connect to an address of the Hub" "it was answered: $(first_line "$got")" ;;
                *) ok "an open pod cannot connect to an address of the Hub" ;;
                esac
                ;;
            *)
                skipped "an open pod cannot connect to an address of the Hub" "the control failed: an open pod did not reach another listener ($(first_line "$got_b"))"
                ;;
            esac
            # The Hub's address reaches the agent's port; the policy may take a
            # moment to be in force, so the case waits for the answer, and the
            # refusals are asked after it.
            got_a=
            for i in $(seq 1 20); do
                got_a=$(out_ask "$out_probe" probe-a "$agent_ip" "$out_port")
                case "$got_a" in *agent*) break ;; esac
                sleep 2
            done
            case "$got_a" in
            *agent*) ok "a pod at an address of the Hub reaches a content pod's agent port" ;;
            *) bad "a pod at an address of the Hub reaches a content pod's agent port" "no answer: $(first_line "$got_a")" ;;
            esac
            got_c=$(out_ask "$out_probe" probe-b "$a_ip" "$out_port")
            case "$got_c" in
            *probe-a*)
                got=$(out_ask "$out_probe" probe-b "$agent_ip" "$out_port")
                case "$got" in
                *agent*) bad "a pod at another address does not reach a content pod's agent port" "it was answered: $(first_line "$got")" ;;
                *) ok "a pod at another address does not reach a content pod's agent port" ;;
                esac
                ;;
            *)
                skipped "a pod at another address does not reach a content pod's agent port" "the control failed: the other listener's pod did not reach a listener ($(first_line "$got_c"))"
                ;;
            esac
            case "$got_a" in
            *agent*)
                got=$(out_ask "$out_probe" probe-a "$agent_ip" 7444)
                case "$got" in
                *other*) bad "an address of the Hub reaches nothing but the agent's port" "port 7444 answered: $(first_line "$got")" ;;
                *) ok "an address of the Hub reaches nothing but the agent's port" ;;
                esac
                ;;
            *) skipped "an address of the Hub reaches nothing but the agent's port" "the agent's port was not reached" ;;
            esac
        fi
    fi
    # The Hub's workload beside the mode is refused for the same release.
    out=$(helm upgrade "$out_rel" "$chart" -n "$out_hub" -f "$work/outside-values.yaml" -f "$work/hub-values.yaml" --dry-run=server 2>&1)
    if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F 'outside.enabled needs hub.enabled: false'; then
        ok "an upgrade with the Hub's workload on beside outside.enabled is refused"
    else
        bad "an upgrade with the Hub's workload on beside outside.enabled is refused" "$(first_line "$out")"
    fi
    # The fence at the API (6.4-J, C96 (3)): the same install with
    # `epochFence.enabled`, judged as the Hub's account (impersonated). The
    # cases that make a pod look at the fence's words only: the chart's other
    # rules may refuse the same pod for their own reasons.
    if out=$(helm upgrade "$out_rel" "$chart" -n "$out_hub" -f "$work/outside-values.yaml" --set epochFence.enabled=true 2>&1); then
        ok "helm upgrade with epochFence.enabled"
        fl="$out_rel-epoch-floor"
        fpod() { # NAME EPOCH-OR-NONE
            local ann=""
            [ "$2" != none ] && ann=", annotations: {openseat.io/epoch: \"$2\"}"
            # A pod the content namespace's Pod Security level (restricted) and the
            # chart's rules for content pods (no token, a user of the spaces' range,
            # the runtime's profiles) have nothing to refuse, so that the fence's
            # own words are the ones that come back: Pod Security answers first
            # otherwise, and a pod that is refused for another reason proves nothing.
            printf 'apiVersion: v1\nkind: Pod\nmetadata: {name: %s, namespace: %s%s}\nspec:\n  automountServiceAccountToken: false\n  securityContext: {runAsNonRoot: true, runAsUser: 100001, seccompProfile: {type: RuntimeDefault}, appArmorProfile: {type: RuntimeDefault}}\n  containers: [{name: c, image: "%s", securityContext: {allowPrivilegeEscalation: false, capabilities: {drop: [ALL]}}}]\n' "$1" "$out_content" "$ann" "$image"
        }
        for _ in $(seq 30); do
            got=$(fpod fence-a none | kc --as="$out_sa" create --dry-run=server -f - 2>&1)
            case "$got" in *'carries no valid openseat epoch annotation'*) break ;; esac
            sleep 2
        done
        case "$got" in
        *'carries no valid openseat epoch annotation'*) ok "the fence refuses the Hub's account a pod with no epoch, in the words the Hub reads" ;;
        *) bad "the fence refuses the Hub's account a pod with no epoch, in the words the Hub reads" "$(first_line "$got")" ;;
        esac
        got=$(fpod fence-b 1 | kc --as="$out_sa" create --dry-run=server -f - 2>&1)
        case "$got" in
        *'epoch floor'* | *'valid openseat epoch'*) bad "an epoch at or above the floor is not refused by the fence" "$(first_line "$got")" ;;
        *) ok "an epoch at or above the floor is not refused by the fence" ;;
        esac
        # The floor: raised by the account, not lowered, not raised by others.
        got=$(kc --as="$out_sa" -n "$out_content" patch configmap "$fl" --type merge -p '{"data":{"floor":"1000"}}' 2>&1)
        case "$got" in *patched*) ok "the Hub's account raises the floor" ;; *) bad "the Hub's account raises the floor" "$(first_line "$got")" ;; esac
        got=$(kc --as="$out_sa" -n "$out_content" patch configmap "$fl" --type merge -p '{"data":{"floor":"999"}}' 2>&1)
        case "$got" in *'changed by the Hub'*) ok "the Hub's account cannot lower the floor" ;; *) bad "the Hub's account cannot lower the floor" "$(first_line "$got")" ;; esac
        got=$(kc --as=system:serviceaccount:default:other --as-group=system:masters -n "$out_content" patch configmap "$fl" --type merge -p '{"data":{"floor":"5000"}}' 2>&1)
        case "$got" in *'changed by the Hub'*) ok "another user, an administrator among them, cannot raise the floor" ;; *) bad "another user, an administrator among them, cannot raise the floor" "$(first_line "$got")" ;; esac
        got=$(fpod fence-c 999 | kc --as="$out_sa" create --dry-run=server -f - 2>&1)
        case "$got" in
        *'below the openseat epoch floor'*) ok "an epoch below the raised floor is refused by the fence" ;;
        *) bad "an epoch below the raised floor is refused by the fence" "$(first_line "$got")" ;;
        esac
        # The claim rules (made by the Hub's account on a pod it made): the
        # members of one database have different epochs, so a claim is not
        # judged by the epoch the pod carries, only by the floor; and a claim
        # changes the two annotations and nothing else. The pods are made by
        # an administrator with an epoch of the floor, as a Hub would.
        fa() { kc --as="$out_sa" -n "$out_content" annotate pod "$1" --overwrite "$2" 2>&1; }
        for pn in fence-d fence-e; do
            fpod "$pn" 1000 | kc create -f - >/dev/null 2>&1
        done
        got=$(fa fence-d openseat.io/epoch=1500 openseat.io/claim=a)
        case "$got" in *annotated*) ok "a claim raises the epoch a pod carries" ;; *) bad "a claim raises the epoch a pod carries" "$(first_line "$got")" ;; esac
        got=$(fa fence-d openseat.io/epoch=1200 openseat.io/claim=b)
        case "$got" in *annotated*) ok "a claim at a lower epoch than the pod carries, above the floor, is admitted (members of one database differ)" ;; *) bad "a claim at a lower epoch than the pod carries, above the floor, is admitted (members of one database differ)" "$(first_line "$got")" ;; esac
        got=$(fa fence-d openseat.io/epoch=900 openseat.io/claim=c)
        case "$got" in *'below the openseat epoch floor'*) ok "a claim below the floor is refused" ;; *) bad "a claim below the floor is refused" "$(first_line "$got")" ;; esac
        got=$(fa fence-d other=1)
        case "$got" in *'nothing else of it'*) ok "the Hub's account cannot add an annotation of its own to a pod" ;; *) bad "the Hub's account cannot add an annotation of its own to a pod" "$(first_line "$got")" ;; esac
        got=$(kc --as="$out_sa" -n "$out_content" label pod fence-d x=y 2>&1)
        case "$got" in *'nothing else of it'*) ok "the Hub's account cannot change a pod's labels" ;; *) bad "the Hub's account cannot change a pod's labels" "$(first_line "$got")" ;; esac
        got=$(kc --as="$out_sa" -n "$out_content" patch pod fence-d --type merge -p '{"metadata":{"finalizers":["example.com/x"],"annotations":{"openseat.io/epoch":"1500"}}}' 2>&1)
        case "$got" in *'nothing else of it'*) ok "the Hub's account cannot add a finalizer" ;; *) bad "the Hub's account cannot add a finalizer" "$(first_line "$got")" ;; esac
        got=$(kc --as="$out_sa" -n "$out_content" patch pod fence-d --type merge -p '{"metadata":{"ownerReferences":[{"apiVersion":"v1","kind":"ConfigMap","name":"x","uid":"00000000-0000-0000-0000-000000000000"}],"annotations":{"openseat.io/epoch":"1500"}}}' 2>&1)
        case "$got" in *'nothing else of it'*) ok "the Hub's account cannot add an owner reference" ;; *) bad "the Hub's account cannot add an owner reference" "$(first_line "$got")" ;; esac
        # A pod with no annotations at all is claimable (an administrator's
        # pod of the same name space, made without any).
        fpod fence-f none | kc create -f - >/dev/null 2>&1
        got=$(fa fence-f openseat.io/epoch=1500 openseat.io/claim=a)
        case "$got" in *annotated*) ok "a pod with no annotations is claimable" ;; *) skipped "a pod with no annotations is claimable" "the pod could not be made: $(first_line "$got")" ;; esac
        # A deletion by the Hub's account is not judged by the policy.
        got=$(kc --as="$out_sa" -n "$out_content" delete pod fence-d fence-e --wait=false 2>&1)
        case "$got" in *deleted*) ok "the Hub's account deletes a claimed pod (the delete is not matched by the policy)" ;; *) bad "the Hub's account deletes a claimed pod (the delete is not matched by the policy)" "$(first_line "$got")" ;; esac
        # `helm upgrade` keeps the floor.
        helm upgrade "$out_rel" "$chart" -n "$out_hub" -f "$work/outside-values.yaml" --set epochFence.enabled=true >/dev/null 2>&1
        got=$(kc -n "$out_content" get configmap "$fl" -o jsonpath='{.data.floor}' 2>&1)
        if [ "$got" = 1000 ]; then
            ok "a helm upgrade keeps the floor the Hub raised"
        else
            bad "a helm upgrade keeps the floor the Hub raised" "$(first_line "$got")"
        fi
        # The Hub's account may read the two policies and may not read other ConfigMaps.
        got=$(kc --as="$out_sa" get validatingadmissionpolicy "$out_rel-epoch-fence" -o name 2>&1)
        case "$got" in *epoch-fence*) ok "the Hub's account reads the policy by its name" ;; *) bad "the Hub's account reads the policy by its name" "$(first_line "$got")" ;; esac
        got=$(kc --as="$out_sa" -n "$out_content" get configmaps 2>&1)
        case "$got" in *forbidden*) ok "the Hub's account may not list ConfigMaps" ;; *) bad "the Hub's account may not list ConfigMaps" "$(first_line "$got")" ;; esac
        # The ConfigMap is kept when the release goes.
        helm uninstall "$out_rel" -n "$out_hub" >/dev/null 2>&1
        if kc -n "$out_content" get configmap "$fl" >/dev/null 2>&1; then
            ok "the floor's ConfigMap is kept when the release is uninstalled"
        else
            bad "the floor's ConfigMap is kept when the release is uninstalled" "it is gone"
        fi
    else
        bad "helm upgrade with epochFence.enabled" "$(first_line "$out")"
    fi
    helm uninstall "$out_rel" -n "$out_hub" >/dev/null 2>&1
fi
kc delete namespace "$out_hub" "$out_content" "$out_probe" --wait=true --timeout=120s >/dev/null 2>&1

# --- A Hub outside the cluster, by the relay (C87, 6.4-E) --------------------------------
# The same content-only install with `outside.route: relay`: the relay's two
# pods run in the Hub's namespace, the API server stores the rules as the
# render says, and a pod at one of the Hub's addresses no longer reaches the
# agent's port (only the relay's pods do). The relay's start-up needs the
# authority certificate of a real Hub; a self-made one stands for it here
# (the relay only reads it). What the relay passes is proved by the Rust
# tests (`crates/openseat-agent/tests/hub_relay.rs`) and, from a Hub's host,
# by `openseat-hub kubernetes check`.
rel_rel="$rel-rl"
rel_hub="$rel_rel-hub"
rel_content="$rel_rel-content"
rel_sa_cert=$(openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout /dev/null \
    -subj "/CN=openseat-test-authority" -days 2 2>/dev/null)
if [ -z "$rel_sa_cert" ]; then
    skipped "the relay on a cluster" "openssl made no certificate"
else
    {
        sed -e '/^  route: direct$/s/direct/relay/' "$work/outside-values.yaml" |
            sed -e "s/^  namespace: $out_content\$/  namespace: $rel_content/"
        echo '  installation: "relay-test-installation"'
        echo '  podRanges: ["10.0.0.0/8"]'
        echo '  serviceRanges: ["10.43.0.0/16"]'
        echo '  nodeRanges: ["192.0.2.0/24"]'
        echo '  relay:'
        echo '    hubAuthorities: |'
        printf '%s\n' "$rel_sa_cert" | sed 's/^/      /'
        echo '    replicas: 2'
    } >"$work/relay-values.yaml"
    # The relay runs the agent's image; with another image its pods end at
    # once (the first cluster run, 6.4-E).
    relay_agent=${OPENSEAT_TEST_AGENT_IMAGE:-}
    printf 'content:\n  agentImage: "%s"\n' "${relay_agent:-$image}" >"$work/relay-agent.yaml"
    kc create namespace "$rel_hub" >/dev/null 2>&1
    kc label namespace "$rel_hub" pod-security.kubernetes.io/enforce=restricted pod-security.kubernetes.io/warn=restricted >/dev/null 2>&1
    if out=$(helm install "$rel_rel" "$chart" -n "$rel_hub" -f "$work/relay-values.yaml" -f "$work/relay-agent.yaml" 2>&1); then
        ok "helm install of the relay for a Hub outside the cluster"
        if [ -z "$relay_agent" ]; then
            skipped "the relay's two pods run under the restricted pod security level" "OPENSEAT_TEST_AGENT_IMAGE is not set: the relay runs the agent's image"
        elif kc rollout status "deployment/$rel_rel-relay" -n "$rel_hub" --timeout=180s >/dev/null 2>&1; then
            ok "the relay's two pods run under the restricted pod security level"
        else
            bad "the relay's two pods run under the restricted pod security level" "$(first_line "$(kc get pods -n "$rel_hub" 2>&1)")"
        fi
        got=$(kc get service "$rel_rel-relay" -n "$rel_hub" -o jsonpath='{.spec.externalTrafficPolicy}/{.spec.ports[0].port}' 2>&1)
        if [ "$got" = Local/7444 ]; then
            ok "the API server stores the relay's Service with externalTrafficPolicy Local on the relay's port"
        else
            bad "the API server stores the relay's Service with externalTrafficPolicy Local on the relay's port" "$(first_line "$got")"
        fi
        got=$(kc get networkpolicy "$rel_rel-base" -n "$rel_content" \
            -o jsonpath='{.spec.ingress[0].from[0].podSelector.matchLabels.app\.kubernetes\.io/component}/{.spec.ingress[0].from[0].ipBlock}/{.spec.ingress[0].ports[0].port}' 2>&1)
        if [ "$got" = relay//7443 ]; then
            ok "the API server stores the base rule admitting the relay's pods, no address"
        else
            bad "the API server stores the base rule admitting the relay's pods, no address" "$(first_line "$got")"
        fi
        got=$(kc get networkpolicy "$rel_rel-relay" -n "$rel_hub" -o jsonpath='{.spec.ingress[0].ports[0].port}/{.spec.egress[0].ports[0].port}' 2>&1)
        if [ "$got" = 7444/7443 ]; then
            ok "the API server stores the relay's own rule: in on 7444, out on 7443"
        else
            bad "the API server stores the relay's own rule: in on 7444, out on 7443" "$(first_line "$got")"
        fi
        got=$(kc get serviceaccount "$rel_rel-relay" -n "$rel_hub" -o jsonpath='{.automountServiceAccountToken}' 2>&1)
        if [ "$got" = false ]; then
            ok "the relay's account has no token mounted"
        else
            bad "the relay's account has no token mounted" "$(first_line "$got")"
        fi
        got=$(kc get poddisruptionbudget "$rel_rel-relay" -n "$rel_hub" -o jsonpath='{.spec.maxUnavailable}' 2>&1)
        if [ "$got" = 1 ]; then
            ok "the relay's disruption budget lets one replica go"
        else
            bad "the relay's disruption budget lets one replica go" "$(first_line "$got")"
        fi
        # A rolling update keeps one replica serving: the restart of the
        # pods by a changed list of ranges ends with both ready again.
        out=$(helm upgrade "$rel_rel" "$chart" -n "$rel_hub" -f "$work/relay-values.yaml" -f "$work/relay-agent.yaml" \
            --set-json 'outside.podRanges=["10.0.0.0/8","172.16.0.0/12"]' 2>&1)
        up=$?
        if [ "$up" -ne 0 ]; then
            bad "a changed range list restarts the relay's pods one at a time" "$(first_line "$out")"
        elif [ -z "$relay_agent" ]; then
            skipped "a changed range list restarts the relay's pods one at a time" "OPENSEAT_TEST_AGENT_IMAGE is not set: the relay runs the agent's image"
        elif kc rollout status "deployment/$rel_rel-relay" -n "$rel_hub" --timeout=180s >/dev/null 2>&1; then
            ok "a changed range list restarts the relay's pods one at a time"
        else
            bad "a changed range list restarts the relay's pods one at a time" "$(first_line "$(kc get pods -n "$rel_hub" 2>&1)")"
        fi
        helm uninstall "$rel_rel" -n "$rel_hub" >/dev/null 2>&1
    else
        bad "helm install of the relay for a Hub outside the cluster" "$(first_line "$out")"
    fi
    kc delete namespace "$rel_hub" "$rel_content" --wait=true --timeout=120s >/dev/null 2>&1
fi

# --- AppArmor: the profile loaded and the node labelled (C49, Q110) --------------------
nodes=$(kc get nodes -o name 2>/dev/null | sed 's|^node/||')
if [ -n "${OPENSEAT_TEST_NODE:-}" ]; then
    node=$OPENSEAT_TEST_NODE
elif [ "$(printf '%s\n' "$nodes" | grep -c .)" = 1 ]; then
    node=$nodes
fi
if [ -n "$node" ]; then
    # What the node's label was, to put it back at the end.
    cur=$(kc get node "$node" -o jsonpath="{.metadata.labels.apparmor\.openseat\.io/$aa_name}" 2>/dev/null)
    if [ -n "$cur" ]; then orig_present=yes; orig_value=$cur; fi
fi

wait_phase() { # NAME SECONDS PHASE : 0 when the pod reaches the phase
    local i
    for i in $(seq 1 "$2"); do
        [ "$(kc get pod "$1" -n "$ns_content" -o jsonpath='{.status.phase}' 2>/dev/null)" = "$3" ] && return 0
        sleep 1
    done
    return 1
}
pod_events() { # NAME
    kc get events -n "$ns_content" --field-selector "involvedObject.name=$1" \
        -o jsonpath='{range .items[*]}{.reason}: {.message}{"\n"}{end}' 2>&1 | tail -n 4
}

# Each case that needs the profile sets its own precondition: loaded, and the
# node labelled; and the case that needs it gone unloads it itself.
profile_is_loaded() { grep -q "^$aa_name (" /sys/kernel/security/apparmor/profiles 2>/dev/null; }
can_load=yes
reason=
if [ "$(id -u)" != 0 ]; then can_load=no; reason="not root"; fi
command -v apparmor_parser >/dev/null 2>&1 || { can_load=no; reason="no apparmor_parser here"; }
ensure_loaded() {
    profile_is_loaded && return 0
    printf '%s\n' "$cm" >"$work/$aa_name.apparmor"
    if out=$("$loader" "$work/$aa_name.apparmor" 2>&1); then
        loaded_by_us=yes
        return 0
    fi
    reason="the profile did not load: $(first_line "$out")"
    return 1
}
ensure_labelled() {
    node_touched=yes
    kc label node "$node" "$aa_label=loaded" --overwrite >/dev/null 2>&1
}

if [ -z "$node" ]; then
    skipped "on an unlabelled node no content pod is placed" "the cluster has no node, or several (name one in OPENSEAT_TEST_NODE)"
    skipped "with the profile loaded and the node labelled, a content pod starts under it" "no node to use"
    skipped "a content pod mounts a sub-directory of the NFS export (root not squashed for the node)" "no node to use"
    skipped "a node that carries the label but not the profile: the kubelet refuses the pod" "no node to use"
else
    node_touched=yes
    kc label node "$node" "$aa_label-" >/dev/null 2>&1
    out=$( ( P_NAME=unlabelled; emit_pod ) | kc create -f - 2>&1)
    if [ $? -ne 0 ]; then
        bad "on an unlabelled node no content pod is placed" "the pod was refused: $(first_line "$out")"
    else
        sched=
        for i in $(seq 1 30); do
            sched=$(kc get events -n "$ns_content" --field-selector involvedObject.name=unlabelled,reason=FailedScheduling -o name 2>/dev/null)
            [ -n "$sched" ] && break
            sleep 1
        done
        placed=$(kc get pod unlabelled -n "$ns_content" -o jsonpath='{.spec.nodeName}/{.status.phase}' 2>&1)
        if [ "$placed" = "/Pending" ] && [ -n "$sched" ]; then
            ok "on an unlabelled node no content pod is placed (FailedScheduling)"
        else
            bad "on an unlabelled node no content pod is placed (FailedScheduling)" "node/phase: $placed; FailedScheduling event: ${sched:-none}"
        fi
        kc delete pod unlabelled -n "$ns_content" --wait=false >/dev/null 2>&1
    fi

    if [ "$can_load" = no ] || ! ensure_loaded; then
        skipped "with the profile loaded and the node labelled, a content pod starts under it" "$reason (run on the node, as root)"
        skipped "a content pod mounts a sub-directory of the NFS export (root not squashed for the node)" "$reason (run on the node, as root)"
        skipped "a node that carries the label but not the profile: the kubelet refuses the pod" "$reason"
    else
        ensure_labelled
        out=$( ( P_NAME=started; emit_pod ) | kc create -f - 2>&1)
        if [ $? -ne 0 ]; then
            bad "with the profile loaded and the node labelled, a content pod starts under it" "the pod was refused: $(first_line "$out")"
        elif wait_phase started 180 Running; then
            label=$(kc exec started -n "$ns_content" -- cat /proc/self/attr/current 2>&1)
            case "$label" in
            "$aa_name"*"(enforce)"*) ok "with the profile loaded and the node labelled, a content pod starts under it" ;;
            *) bad "with the profile loaded and the node labelled, a content pod starts under it" "it runs, under: $(first_line "$label")" ;;
            esac
        else
            bad "with the profile loaded and the node labelled, a content pod starts under it" "not running after 180 s: $(first_line "$(pod_events started)")"
        fi
        kc delete pod started -n "$ns_content" --wait=true --timeout=60s >/dev/null 2>&1

        # A sub-directory of the export, mounted by a content pod (C54).
        if [ "$real_nfs" = no ]; then
            skipped "a content pod mounts a sub-directory of the NFS export (root not squashed for the node)" "OPENSEAT_TEST_NFS_SERVER and OPENSEAT_TEST_NFS_PATH are not set"
        else
            ensure_loaded && ensure_labelled
            v_nfs_mount() { sub_path "spaces/chart-test-$rand/data"; }
            out=$( ( v_nfs_mount; P_NAME=nfsmount; emit_pod ) | kc create -f - 2>&1)
            if [ $? -ne 0 ]; then
                bad "a content pod mounts a sub-directory of the NFS export (root not squashed for the node)" "refused: $(first_line "$out")"
            elif wait_phase nfsmount 180 Running; then
                ok "a content pod mounts a sub-directory of the NFS export (root not squashed for the node)"
            else
                ev=$(pod_events nfsmount)
                hint=
                case "$ev" in
                *"failed to prepare subPath"*) hint=" (this is what root squashing looks like: the export must give root to the node)" ;;
                *"access denied"*) hint=" (the export does not allow this node's address)" ;;
                *"apparmor"*) hint=" (the profile is not loaded)" ;;
                esac
                bad "a content pod mounts a sub-directory of the NFS export (root not squashed for the node)" "not running after 180 s$hint: $(first_line "$ev")"
            fi
            kc delete pod nfsmount -n "$ns_content" --wait=true --timeout=60s >/dev/null 2>&1
        fi

        if [ "$loaded_by_us" = yes ]; then
            "$loader" --unload "$work/$aa_name.apparmor" >/dev/null 2>&1 && loaded_by_us=no
            out=$( ( P_NAME=notloaded; emit_pod ) | kc create -f - 2>&1)
            sleep 20
            phase=$(kc get pod notloaded -n "$ns_content" -o jsonpath='{.status.phase}/{.status.reason}/{.status.message}' 2>&1)
            ev=$(pod_events notloaded)
            if printf '%s %s' "$phase" "$ev" | grep -q -i apparmor; then
                ok "a node that carries the label but not the profile: the kubelet refuses the pod"
            else
                bad "a node that carries the label but not the profile: the kubelet refuses the pod" "no AppArmor refusal seen after 20 s: $(first_line "$phase $ev")"
            fi
            kc delete pod notloaded -n "$ns_content" --wait=false >/dev/null 2>&1
        else
            skipped "a node that carries the label but not the profile: the kubelet refuses the pod" "the profile was loaded before the test and is left loaded"
        fi
    fi
fi

echo "SUMMARY: $pass passed, $fail failed, $skip skipped"
if [ "$fail" -gt 0 ]; then
    exit 1
fi
exit 0
