#!/bin/bash
# What piece 6.1-D3 (files and environments of the `kubernetes` kind) can
# show only on a real cluster. The Hub's own code is proved on the tests'
# cluster of host processes (crates/openseat-exec/tests/kubernetes_files.rs),
# where every pod is the tests' own user: there the Hub can remove every
# file, no node makes a directory, and there is one host. This script shows
# the facts of the volume that code relies on, with pods of other user ids,
# the kubelet and, where there are two, a second node. One line each:
#
#   PASS <case>
#   FAIL <case>: <what was seen>
#   SKIP <case>: <why it was not run>
#
# and a last line `SUMMARY: <n> passed, <n> failed, <n> skipped`. The exit
# status is 1 when a case failed, 0 otherwise.
#
# What it needs: a cluster with the chart installed as `chart-tests.sh`
# installs it (a one-node k3s is enough for all but the last case), the
# AppArmor profile loaded and the node labelled, an NFS export that does
# not squash root for the nodes, and both images.
#   KUBECONFIG  the cluster, with the right to create pods in the content
#               namespace.
#   OPENSEAT_TEST_NAMESPACE   the content namespace of the release.
#   OPENSEAT_TEST_VOLUME_DIR  the shared volume mounted on this machine,
#               whole: the Hub's data directory. The script acts on it as
#               the Hub does, as the user OPENSEAT_TEST_HUB_UID, with
#               `setpriv`; so it runs as root.
#   OPENSEAT_TEST_HUB_UID     the Hub's user id (not in `space_uids`).
#   OPENSEAT_TEST_GROUP       the volume's group (`content.volumeGroup`).
#   OPENSEAT_TEST_SPACE_UID   a user id of `space_uids` that no space has.
#   OPENSEAT_TEST_AGENT_IMAGE the agent's image, by digest
#               (`content.agentImage`); it holds `openseat-agent` at
#               /usr/local/bin and nothing else that the cases use.
#   OPENSEAT_TEST_IMAGE       an image by digest with `sh`, `sleep`,
#               `mkdir`, `chmod` and `date`, under an allowed prefix.
# What it can use (each is optional)
#   OPENSEAT_TEST_CLAIM       the claim's name (default `openseat-data`).
#   OPENSEAT_TEST_APPARMOR    the profile's name (default
#               `openseat-content-1`); `runtime-default` for none.
#   OPENSEAT_TEST_NODE_LABEL  the node label of the profile (default
#               `openseat.io/apparmor-openseat-content-1`).
#   OPENSEAT_TEST_SECOND_NODE the name of a second node, for the case of
#               a log read on another node.
#
# What it leaves: nothing. Its directories are under `spaces/ft-<random>`
# and `logs/instances/ft-<random>.log` and are removed at the end.
#
# Not run by this script, because they need the Hub itself in the cluster
# (the harness of piece 6.1-H): the two environment suites through a real
# build pod, the finishing by the agent and by a maintenance pod, and the
# package proxy through the agent. They are listed as SKIP lines with what
# to run.
set -u

pass=0
fail=0
skip=0
ok() { printf 'PASS %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL %s: %s\n' "$1" "$2"; fail=$((fail + 1)); }
skipped() { printf 'SKIP %s: %s\n' "$1" "$2"; skip=$((skip + 1)); }
first_line() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }
summary() { echo "SUMMARY: $pass passed, $fail failed, $skip skipped"; }

for name in OPENSEAT_TEST_NAMESPACE OPENSEAT_TEST_VOLUME_DIR OPENSEAT_TEST_HUB_UID \
    OPENSEAT_TEST_GROUP OPENSEAT_TEST_SPACE_UID OPENSEAT_TEST_AGENT_IMAGE OPENSEAT_TEST_IMAGE; do
    if [ -z "${!name:-}" ]; then
        bad setup "$name is not set"
        summary
        exit 1
    fi
done
for tool in kubectl setpriv; do
    command -v "$tool" >/dev/null 2>&1 || { bad setup "$tool is not in PATH"; summary; exit 1; }
done
[ "$(id -u)" = 0 ] || { bad setup "run as root: the Hub's part is done with setpriv"; summary; exit 1; }

ns=$OPENSEAT_TEST_NAMESPACE
vol=$OPENSEAT_TEST_VOLUME_DIR
hub_uid=$OPENSEAT_TEST_HUB_UID
group=$OPENSEAT_TEST_GROUP
space_uid=$OPENSEAT_TEST_SPACE_UID
agent_image=$OPENSEAT_TEST_AGENT_IMAGE
image=$OPENSEAT_TEST_IMAGE
claim=${OPENSEAT_TEST_CLAIM:-openseat-data}
aa_name=${OPENSEAT_TEST_APPARMOR:-openseat-content-1}
aa_label=${OPENSEAT_TEST_NODE_LABEL:-openseat.io/apparmor-openseat-content-1}
second=${OPENSEAT_TEST_SECOND_NODE:-}
tag=ft-$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')

kc() { kubectl -n "$ns" "$@"; }
# The Hub's part: its user, the volume's group, mask 0007.
hub() { setpriv --reuid "$hub_uid" --regid "$group" --clear-groups sh -c "umask 0007; $1"; }
# A directory as the Hub makes one: 2770, the volume's group.
hub_dir() { hub "mkdir -p '$1' && chmod 2770 '$1'"; }

cleanup() {
    kc delete pod -l "openseat.io/files-test=$tag" --wait=true --ignore-not-found >/dev/null 2>&1
    rm -rf "$vol/spaces/$tag" "$vol/spaces/$tag-stray" "$vol/logs/instances/$tag.log"
}
trap cleanup EXIT

# `emit_pod NAME UID IMAGE SUBPATH COMMAND...`: a pod that meets the
# chart's rules, with one directory of the volume at /data. P_NODE names
# a node for it.
emit_pod() {
    local name=$1 uid=$2 img=$3 sub=$4
    shift 4
    local cmd="" word
    for word in "$@"; do cmd="$cmd\"$word\", "; done
    local apparmor node
    if [ "$aa_name" = runtime-default ]; then
        apparmor=$(printf '    appArmorProfile:\n      type: RuntimeDefault')
        node=""
    else
        apparmor=$(printf '    appArmorProfile:\n      type: Localhost\n      localhostProfile: %s' "$aa_name")
        node=$(printf '  nodeSelector:\n    %s: loaded' "$aa_label")
    fi
    cat <<POD
apiVersion: v1
kind: Pod
metadata:
  name: $name
  namespace: $ns
  labels:
    openseat.io/backend: files-test
    openseat.io/network: deny
    openseat.io/files-test: $tag
spec:
  automountServiceAccountToken: false
  restartPolicy: Never
  terminationGracePeriodSeconds: 1
${P_NODE:+  nodeName: $P_NODE}
  securityContext:
    runAsNonRoot: true
    runAsUser: $uid
    supplementalGroups: [$group]
    seccompProfile:
      type: RuntimeDefault
$apparmor
$node
  containers:
  - name: app
    image: $img
    command: [${cmd%, }]
    securityContext:
      allowPrivilegeEscalation: false
      readOnlyRootFilesystem: true
      capabilities:
        drop: ["ALL"]
    volumeMounts:
    - name: shared
      mountPath: /data
      subPath: $sub
  volumes:
  - name: shared
    persistentVolumeClaim:
      claimName: $claim
POD
}

# `ran NAME`: waits for the pod's container to end and prints its exit
# status; `none` when it did not end within two minutes.
ran() {
    local i code
    for i in $(seq 1 120); do
        code=$(kc get pod "$1" -o 'jsonpath={.status.containerStatuses[0].state.terminated.exitCode}' 2>/dev/null)
        [ -n "$code" ] && { printf '%s' "$code"; return; }
        sleep 1
    done
    printf none
}

# --- A file whose writer took the group's rights away (§5, C40) ------------
case1="a file whose writer took the group's rights away is removed by a maintenance pod"
data="$vol/spaces/$tag/data"
if ! out=$(hub_dir "$vol/spaces/$tag" 2>&1 && hub_dir "$data" 2>&1); then
    bad "$case1" "the Hub's user cannot make the directory: $(first_line "$out")"
else
    emit_pod "$tag-writer" "$space_uid" "$image" "spaces/$tag/data" \
        sh -c "umask 0007; mkdir /data/closed && echo x > /data/closed/f && chmod 700 /data/closed" |
        kubectl create -f - >/dev/null 2>&1
    wrote=$(ran "$tag-writer")
    kc delete pod "$tag-writer" --wait=true >/dev/null 2>&1
    if [ "$wrote" != 0 ]; then
        bad "$case1" "the writer's pod ended with $wrote"
    elif hub "rm -rf '$data'" >/dev/null 2>&1; then
        # Not a failure of the Hub: the volume does not keep users apart,
        # and then no maintenance pod is ever needed.
        skipped "$case1" "the Hub's user could remove the tree itself: this volume presents every writer as one user"
    else
        ok "the Hub's user cannot remove what a writer closed (the case a maintenance pod is for)"
        emit_pod "$tag-maint" "$space_uid" "$agent_image" "spaces/$tag/data" \
            /usr/local/bin/openseat-agent --maintain empty /data |
            kubectl create -f - >/dev/null 2>&1
        emptied=$(ran "$tag-maint")
        kc delete pod "$tag-maint" --wait=true >/dev/null 2>&1
        if [ "$emptied" != 0 ]; then
            bad "$case1" "the maintenance pod ended with $emptied"
        elif out=$(hub "rmdir '$data' && rmdir '$vol/spaces/$tag'" 2>&1); then
            ok "$case1"
        else
            bad "$case1" "the Hub's user could not remove the emptied directories: $(first_line "$out")"
        fi
    fi
fi

# --- A directory the node made (C55) -----------------------------------------
case2="a directory the kubelet made for a missing sub-path is not the Hub's, and the Hub removes it once the pod is deleted"
stray="$vol/spaces/$tag-stray"
emit_pod "$tag-stray" "$space_uid" "$image" "spaces/$tag-stray/data" sleep 3600 |
    kubectl create -f - >/dev/null 2>&1
for i in $(seq 1 60); do [ -d "$stray/data" ] && break; sleep 1; done
if [ ! -d "$stray/data" ]; then
    kc delete pod "$tag-stray" --wait=true >/dev/null 2>&1
    skipped "$case2" "the kubelet made no directory within a minute (the pod was not admitted, or did not start)"
else
    owner=$(stat -c '%u:%g %a' "$stray/data")
    kc delete pod "$tag-stray" --wait=true >/dev/null 2>&1
    if [ "$owner" = "$hub_uid:$group 2770" ]; then
        bad "$case2" "the directory looks like one of the Hub's own ($owner): the check of C55 cannot tell them apart"
    elif out=$(hub "rmdir '$stray/data' && rmdir '$stray'" 2>&1); then
        ok "$case2 (it was $owner)"
    else
        bad "$case2" "it was $owner and the Hub's user could not remove it: $(first_line "$out")"
    fi
fi

# --- A log read on another node (S5 C72, C64 (5)) ----------------------------
case3="a reader on another node sees a log line within two seconds of its sync"
if [ -z "$second" ]; then
    skipped "$case3" "OPENSEAT_TEST_SECOND_NODE is not set (needs a cluster of at least two nodes with the NFS server outside them)"
else
    logdir="$vol/logs/instances/$tag.log"
    hub_dir "$vol/logs" >/dev/null 2>&1
    hub_dir "$vol/logs/instances" >/dev/null 2>&1
    hub_dir "$logdir" >/dev/null 2>&1
    # The owner appends a line with the time each second and syncs it.
    P_NODE=$second emit_pod "$tag-log" "$space_uid" "$image" "logs/instances/$tag.log" \
        sh -c 'umask 0007; i=0; while [ $i -lt 30 ]; do date +%s >> /data/instance.log; sync /data/instance.log 2>/dev/null || sync; i=$((i + 1)); sleep 1; done' |
        kubectl create -f - >/dev/null 2>&1
    worst=0
    seen=0
    for i in $(seq 1 40); do
        # Opened again for each look, as the Hub reads a log.
        last=$(hub "tail -n 1 '$logdir/instance.log'" 2>/dev/null)
        if [ -n "$last" ]; then
            seen=$((seen + 1))
            lag=$(( $(date +%s) - last ))
            [ "$lag" -gt "$worst" ] && worst=$lag
        fi
        sleep 1
    done
    kc delete pod "$tag-log" --wait=true >/dev/null 2>&1
    if [ "$seen" -lt 10 ]; then
        bad "$case3" "the log was read $seen times in 40 seconds"
    elif [ "$worst" -le 2 ]; then
        ok "$case3 (the oldest last line was $worst s old; clocks of the two machines must agree)"
    else
        bad "$case3" "the last line was up to $worst s old"
    fi
fi

# --- What needs the Hub in the cluster (piece 6.1-H) ------------------------
skipped "the python_uv suite through a build pod" "needs the Hub in the cluster: deploy a bundle with a uv.lock and one with a pylock.toml to a space on the kubernetes backend, and see one build pod for each command, the environment under envs/<key>.<claim> with no .openseat-build in it, and an instance that imports the package"
skipped "the r_renv suite through a build pod" "needs the Hub in the cluster and an image with R: deploy a bundle with a renv.lock, and see the library under envs/<key>.<claim>/library"
skipped "the finishing by the agent, and by a maintenance pod when the agent is gone" "needs the Hub in the cluster: the build pod's row has finish with by=agent; kill the agent's container of the last build pod before its command ends and the row has by=maintenance"
skipped "a build's downloads pass the package proxy through the agent" "needs the Hub in the cluster: a build with a host that is not allowed fails with restore.repository_denied and names the host"

summary
[ "$fail" -eq 0 ]
