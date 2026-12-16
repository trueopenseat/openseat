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
#               `apparmor.openseat.io/<profile>`, which is what
#               load-apparmor-profile.sh sets and the Hub selects).
#   OPENSEAT_TEST_SECOND_NODE the name of a second node, for the case of
#               a log read on another node.
#
# What it leaves: nothing. Its directories are under `spaces/ft-<random>`,
# `spaces/ft-<random>-*` and `logs/instances/ft-<random>.log` and are
# removed at the end.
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
aa_label=${OPENSEAT_TEST_NODE_LABEL:-apparmor.openseat.io/$aa_name}
second=${OPENSEAT_TEST_SECOND_NODE:-}
tag=ft-$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')

kc() { kubectl -n "$ns" "$@"; }
# The Hub's part: its user, the volume's group, mask 0007.
hub() { setpriv --reuid "$hub_uid" --regid "$group" --clear-groups sh -c "umask 0007; $1"; }
# A directory as the Hub makes one: 2770, the volume's group.
hub_dir() { hub "mkdir -p '$1' && chmod 2770 '$1'"; }

cleanup() {
    kc delete pod -l "openseat.io/files-test=$tag" --wait=true --ignore-not-found >/dev/null 2>&1
    rm -rf "$vol/spaces/$tag" "$vol/spaces/$tag-stray" "$vol/spaces/$tag-grace" \
        "$vol/spaces/$tag-claims" "$vol/spaces/$tag-tree" "$vol/logs/instances/$tag.log"
}
trap cleanup EXIT

# `emit_pod NAME UID IMAGE SUBPATH COMMAND...`: a pod that meets the
# chart's rules, with one directory of the volume at /data. P_NODE names
# a node for it, P_GRACE its grace in seconds (1 without).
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
  terminationGracePeriodSeconds: ${P_GRACE:-1}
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

# --- A deleted pod that is still there (C18) ----------------------------------
# What the Hub's wait for "shown gone" is for: a delete is accepted while
# the pod's processes still run and still write. Only a `get` that shows
# no pod of that uid says that nothing writes any more.
case4="a pod whose delete was accepted is still shown, and still writes, until a get shows it gone"
grace="$vol/spaces/$tag-grace"
if ! out=$(hub_dir "$grace" 2>&1 && hub_dir "$grace/data" 2>&1); then
    bad "$case4" "the Hub's user cannot make the directory: $(first_line "$out")"
else
    P_GRACE=20 emit_pod "$tag-grace" "$space_uid" "$image" "spaces/$tag-grace/data" \
        sh -c "umask 0007; trap '' TERM; while :; do date +%s > /data/alive; sleep 1; done" |
        kubectl create -f - >/dev/null 2>&1
    for i in $(seq 1 60); do [ -f "$grace/data/alive" ] && break; sleep 1; done
    uid_before=$(kc get pod "$tag-grace" -o 'jsonpath={.metadata.uid}' 2>/dev/null)
    if [ ! -f "$grace/data/alive" ] || [ -z "$uid_before" ]; then
        kc delete pod "$tag-grace" --wait=true >/dev/null 2>&1
        skipped "$case4" "the pod did not start within a minute"
    else
        kc delete pod "$tag-grace" --wait=false >/dev/null 2>&1
        sleep 5
        marked=$(kc get pod "$tag-grace" -o 'jsonpath={.metadata.deletionTimestamp}' 2>/dev/null)
        uid_during=$(kc get pod "$tag-grace" -o 'jsonpath={.metadata.uid}' 2>/dev/null)
        wrote=$(cat "$grace/data/alive" 2>/dev/null || echo 0)
        age=$(( $(date +%s) - wrote ))
        gone=no
        for i in $(seq 1 90); do
            if ! kc get pod "$tag-grace" >/dev/null 2>&1; then gone=yes; break; fi
            sleep 1
        done
        if [ -z "$marked" ] || [ "$uid_during" != "$uid_before" ]; then
            bad "$case4" "five seconds after the delete the pod was not shown as being deleted (a grace of 20 s was asked for)"
        elif [ "$age" -gt 3 ]; then
            bad "$case4" "the pod was shown as being deleted and had not written for $age s: the image's sh did not ignore the signal"
        elif [ "$gone" != yes ]; then
            bad "$case4" "the pod was still shown 90 s after its delete"
        else
            last=$(cat "$grace/data/alive" 2>/dev/null || echo 0)
            sleep 3
            if [ "$(cat "$grace/data/alive" 2>/dev/null || echo 0)" = "$last" ]; then
                ok "$case4"
            else
                bad "$case4" "the file was written after a get showed no pod"
            fi
        fi
    fi
    rm -rf "$grace"
fi

# --- A claim of a build's user id (C18) ---------------------------------------
# The Hub claims an id by writing a file whole under another name and
# linking it to `uid-<n>`: the link is refused when the name is there.
case5="a claim made by a hard link is taken once on this volume"
claims="$vol/spaces/$tag-claims"
if ! out=$(hub_dir "$claims" 2>&1); then
    bad "$case5" "the Hub's user cannot make the directory: $(first_line "$out")"
else
    hub "echo one > '$claims/claiming-1' && echo two > '$claims/claiming-2'" >/dev/null 2>&1
    if ! out=$(hub "ln '$claims/claiming-1' '$claims/uid-1'" 2>&1); then
        bad "$case5" "the first link was refused: $(first_line "$out")"
    elif hub "ln '$claims/claiming-2' '$claims/uid-1'" >/dev/null 2>&1; then
        bad "$case5" "a second link to the same name was accepted"
    elif [ "$(cat "$claims/uid-1")" != one ]; then
        bad "$case5" "the claim does not hold what its first writer wrote"
    else
        ok "$case5"
    fi
    rm -rf "$claims"
fi

# --- A finished tree is removed by any user of the volume's group ------------
# The Hub removes an environment itself, and where it may not, a
# maintenance pod does as a build id taken for that pod, which need not be
# the id that built the tree.
case6="a finished tree (directories 0770, files 0440) is removed by another user of the volume's group"
tree="$vol/spaces/$tag-tree"
if ! out=$(hub_dir "$tree" 2>&1 && hub_dir "$tree/data" 2>&1); then
    bad "$case6" "the Hub's user cannot make the directory: $(first_line "$out")"
else
    emit_pod "$tag-tree" "$space_uid" "$image" "spaces/$tag-tree/data" \
        sh -c "umask 0007; mkdir -p /data/env/lib && echo x > /data/env/lib/f && chmod 440 /data/env/lib/f && chmod 770 /data/env /data/env/lib" |
        kubectl create -f - >/dev/null 2>&1
    built=$(ran "$tag-tree")
    kc delete pod "$tag-tree" --wait=true >/dev/null 2>&1
    if [ "$built" != 0 ]; then
        bad "$case6" "the writer's pod ended with $built"
    elif out=$(hub "rm -rf '$tree/data/env'" 2>&1) && [ ! -e "$tree/data/env" ]; then
        ok "$case6"
    else
        bad "$case6" "the Hub's user could not remove it: $(first_line "$out")"
    fi
    rm -rf "$tree"
fi

# --- What needs the Hub in the cluster (piece 6.1-H) ------------------------
skipped "the python_uv suite through a build pod" "needs the Hub in the cluster: deploy a bundle with a uv.lock and one with a pylock.toml to a space on the kubernetes backend, and see one build pod for each command, the environment under envs/<key>.<claim> with no .openseat-build in it, and an instance that imports the package"
skipped "the r_renv suite through a build pod" "needs the Hub in the cluster and an image with R: deploy a bundle with a renv.lock, and see the library under envs/<key>.<claim>/library"
skipped "the finishing by the agent, and by a maintenance pod when the agent is gone" "needs the Hub in the cluster: the build pod's row has finish with by=agent; kill the agent's container of the last build pod before its command ends, and the result with by=maintenance is in the maintenance pod's row, which was started after the build pod's row ended"
skipped "a pod that is being deleted holds its tree and its user id" "needs the Hub in the cluster: stop the kubelet of the node a build's pod runs on and let the build fail; the build answers deploy.in_progress, envs/<key>.<claim> and kubernetes-envs/uid-<n> stay, and both are gone after the first housekeeping that follows the pod's end"
skipped "a build's pod and a maintenance pod count in max_instances and max_memory" "needs the Hub in the cluster: with max_instances = 1 a build on the backend refuses the start of an instance with node.at_capacity until its pods are gone"
skipped "a relay is refused when the application's socket is not there" "needs the Hub in the cluster: a request to an instance whose application removed its socket is refused by the agent (agent.app_unreachable) before any byte flows, and is not a stream that only ends"
skipped "a build's downloads pass the package proxy through the agent" "needs the Hub in the cluster: a build with a host that is not allowed fails with restore.repository_denied and names the host"

summary
[ "$fail" -eq 0 ]
