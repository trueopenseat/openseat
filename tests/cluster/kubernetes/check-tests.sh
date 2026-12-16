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
# It ran on a one-node k3s 1.37 (piece 6.1-H), as a stage of run-all.sh
# beside it: the faults it makes itself, each named by `check` and put
# back. The faults of OPENSEAT_TEST_FAULTS and the case of an index
# digest have not run on a cluster. On that cluster (NFS, runc 1.5) the
# first case fails: `check` counts the volume as mounted without `nosuid`
# and `nodev`, which is what a pod sees there whatever the volume's
# options are (docs/kubernetes.md, "What a first cluster showed"). How
# the script puts back what it changes is also tried without a cluster,
# against a stand-in for `kubectl`, by `check-tests-selftest.sh` beside
# it.
#
# The cluster it is for: the one of `protections-tests.sh` (the chart
# installed, the Hub's pod running, a `kubernetes` backend, the AppArmor
# profile loaded and its nodes labelled, both images there).
#
# IT CHANGES THE CLUSTER, AND PUTS BACK WHAT IT CHANGED. For some cases it
# removes, as an administrator, what constrains the content namespace:
# the binding of the admission policy, the network policies. While one is
# removed the namespace is not constrained. So:
#
# * every tool it needs is looked for before anything is changed;
# * each object is saved, without the fields the server sets, before it
#   is removed, and the script goes on only when the saved copy can be
#   read back;
# * the saved copies are in one directory, the same at every run for one
#   release and content namespace: OPENSEAT_TEST_SAVED_DIR, by default
#   `${TMPDIR:-/tmp}/openseat-check-tests-<release>-<content namespace>`.
#   Beside them the file `owed` lists what is not put back yet: it is
#   written before each change is made. The script prints the directory
#   in a line `SAVED:` before it changes anything;
# * whatever ends the script (its last line, a failed case that stops it,
#   an unset variable, INT, TERM, HUP) runs the same last step, which puts
#   back everything that is still owed; a signal that comes while it puts
#   back is ignored, so that it finishes;
# * each object is put back with `kubectl create` (with `kubectl apply`
#   only where an object of that name is there already and differs, since
#   `apply` leaves an annotation of its own on it), then read again and
#   held against the saved copy: it is there, with the same `spec`,
#   labels and annotations. A label is put back to exactly what it was
#   (a label that was not there is removed);
# * where that fails the script stops at once, runs no other case, and
#   prints `RESTORE FAILED` with what to do by hand and where the saved
#   copies are. Its exit status is then 1.
#
# AFTER A KILL that no script survives (KILL, the machine lost), nothing
# was put back and the directory is still there. Then either
#
#   kubectl create -f <the directory of the line `SAVED:`>
#
# which makes again each object that was removed (one that is still
# there is refused as existing, which is harmless), and look at `owed`
# in it for a label or a right that is not an object; or run this script
# again with the same release and content namespace: it finds `owed`,
# puts back from the saved copies first, each read back as above, and
# only then looks at the cluster. A label of the namespace is put back to
# the state that was saved before the first run changed it, not to what
# the second run finds. Run one at a time for a release: two runs share
# the directory.
#
# Faults of two sorts:
#
# * Those the script makes itself, as an administrator, and puts back:
#   a rule removed, the network policies removed (the control run of the
#   network probe), a namespace labelled for injection, rights given to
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
#   first case expects `check` to succeed and to say "ready".
#   The backend entry needs no `require` of its own for that: the
#   kind's default holds on a sound cluster.
#
# What it needs
#   KUBECONFIG  the cluster, with administrator rights.
#   kubectl and jq in PATH (and grep, sed, tr, cut, head, sort, cat, mv,
#   rm, mkdir, rmdir, sleep).
#   OPENSEAT_TEST_HUB_POD="<namespace>/<pod>"
#               the Hub's pod. Its image must have `sh`, `find`, `sort`
#               and `cksum`, as the chart's Hub image has.
#   OPENSEAT_TEST_RELEASE
#               the chart's full name (`<name>-content` is the binding of
#               the admission policy and the Hub's role, `<name>` the
#               Hub's service account).
#   OPENSEAT_TEST_CONTENT_NS
#               the content namespace.
#
# What it can use (each is optional)
#   OPENSEAT_TEST_SAVED_DIR   the directory of the saved copies, the
#                             script's own (default: see above). It is
#                             made for its user only, and an existing one
#                             must be that user's.
#   OPENSEAT_TEST_BACKEND     the backend's name in the configuration
#                             (default `kubernetes`).
#   OPENSEAT_TEST_CHECK       the command in the Hub's pod (default
#                             "openseat-hub check --config /etc/openseat/hub.toml").
#   OPENSEAT_TEST_KEYS_DIR    the Hub's keys directory (default
#                             /etc/openseat/keys).
#   OPENSEAT_TEST_DATA_DIR    the Hub's data directory, the shared volume
#                             (default /var/lib/openseat).
#   OPENSEAT_TEST_SETTLE      seconds to wait after a rule, a policy or a
#                             right was changed, for the cluster to act
#                             on it (default 10).
#   OPENSEAT_TEST_INDEX_IMAGE="<name of an entry>"
#               an entry of `[[images]]` whose reference is an index
#               digest: it must be accepted and its id shown.
#   OPENSEAT_TEST_OTHER_ARCH="<name of an entry>"
#               with the fault `other-arch`: the entry.
#
# Not here, and why: what `check` says of each finding without a cluster
# (a rule removed, a right too many, root squashing by the kubelet's
# message, the profile as the cause, the control run, mount options, an
# answer the cluster did not give) is shown by `cargo test -p
# openseat-exec --features host-pod --test kubernetes_protect --test
# kubernetes_probe_pods` and `cargo test -p openseat-hub --test
# check_kubernetes --lib check`.
set -u

pass=0
fail=0
skip=0
ok() { printf 'PASS %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL %s: %s\n' "$1" "$2"; fail=$((fail + 1)); }
skipped() { printf 'SKIP %s: %s\n' "$1" "$2"; skip=$((skip + 1)); }
first_line() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }

# --- What is changed, and how it is put back ------------------------------------
#
# `owed` holds, newest last, one line for each change that is not put back
# yet, its parts separated by `|`:
#
#   object|<kind>|<name>|<file in the directory>|<namespace or nothing>
#   label|<namespace>|<key>|<state before: `absent` or `value=<value>`>
#   right|<namespace>|<name of the role and its binding>
#
# `finish` puts back what is left of it. The same lines are in the file
# `owed` of the directory of saved copies, with those that could not be
# put back, for a run after a kill.
work=
owed=
unsettled=
restore_failed=
finished=
completed=
settle=${OPENSEAT_TEST_SETTLE:-10}

# The fields the server sets: an object that carries them is refused when
# it is created again.
server_fields='del(.metadata.uid, .metadata.resourceVersion, .metadata.creationTimestamp,
    .metadata.generation, .metadata.managedFields, .metadata.selfLink,
    .metadata.deletionTimestamp, .metadata.deletionGracePeriodSeconds, .status)'

by_hand() { # what the administrator must do, since the script could not
    restore_failed="${restore_failed}  $1
"
}

kube_in() { # namespace-or-empty, then the arguments of kubectl
    local ns=$1
    shift
    if [ -n "$ns" ]; then
        kubectl -n "$ns" "$@"
    else
        kubectl "$@"
    fi
}

# Saves one object without the server's fields. Fails, and nothing may
# then be changed, unless the saved copy reads back as that object with a
# `spec`.
save_object() { # kind, name, file, [namespace]
    local kind=$1 name=$2 file=$3 ns=${4:-} got
    got=$(kube_in "$ns" get "$kind" "$name" -o json 2>/dev/null) || return 1
    printf '%s\n' "$got" | jq "$server_fields" >"$file" 2>/dev/null || return 1
    [ "$(jq -r '.metadata.name // empty' "$file" 2>/dev/null)" = "$name" ] || return 1
    [ "$(jq -r '.spec | type' "$file" 2>/dev/null)" = object ] || return 1
    [ "$(jq -r '.metadata | has("resourceVersion") or has("uid")' "$file" 2>/dev/null)" = false ]
}

# What is held against the saved copy: the `spec`, the labels and the
# annotations, without the one annotation `kubectl apply` writes.
compared='{spec, labels: (.metadata.labels // {}),
    annotations: ((.metadata.annotations // {})
        | del(.["kubectl.kubernetes.io/last-applied-configuration"]))}'

# Whether the object is there now as the saved copy has it.
same_object() { # kind, name, file, [namespace]
    local kind=$1 name=$2 file=$3 ns=${4:-} now saved
    now=$(kube_in "$ns" get "$kind" "$name" -o json 2>/dev/null | jq -S -c "$compared" 2>/dev/null)
    saved=$(jq -S -c "$compared" "$file" 2>/dev/null)
    [ -n "$now" ] && [ -n "$saved" ] && [ "$now" = "$saved" ]
}

# Puts one saved object back and reads it again. It is created; `apply`
# is used only where an object of that name is there and is not as the
# saved copy, because `apply` writes an annotation of its own that an
# object made by Helm does not carry. On failure it says what to do by
# hand and fails.
restore_object() { # kind, name, file, [namespace]
    local kind=$1 name=$2 file=$3 ns=${4:-} try
    for try in 1 2 3; do
        if ! kubectl create -f "$file" >/dev/null 2>&1 &&
            kube_in "$ns" get "$kind" "$name" -o name >/dev/null 2>&1 &&
            ! same_object "$kind" "$name" "$file" "$ns"; then
            kubectl apply -f "$file" >/dev/null 2>&1
        fi
        if same_object "$kind" "$name" "$file" "$ns"; then
            return 0
        fi
        [ "$try" = 3 ] || sleep 2
    done
    by_hand "the $kind \`$name\`${ns:+ of the namespace \`$ns\`} is not there as it was: kubectl create -f $file (where it is there and differs: kubectl apply -f $file)"
    return 1
}

# A label of a namespace as it is: `absent`, or `value=<its value>`.
# Nothing when the namespace cannot be read.
label_state() { # namespace, key
    kubectl get namespace "$1" -o json 2>/dev/null |
        jq -r --arg k "$2" 'if ((.metadata.labels // {}) | has($k))
            then "value=" + .metadata.labels[$k] else "absent" end' 2>/dev/null
}

# Puts a label back to exactly the state `label_state` gave: a label that
# was not there is removed.
restore_label() { # namespace, key, state
    local ns=$1 key=$2 state=$3 how
    case "$state" in
        absent) how="$key-" ;;
        value=*) how="$key=${state#value=}" ;;
        *)
            by_hand "the label \`$key\` of the namespace \`$ns\`: its state before was not read (\`$state\`)"
            return 1
            ;;
    esac
    if [ "$state" = absent ]; then
        kubectl label namespace "$ns" "$how" >/dev/null 2>&1
    else
        kubectl label namespace "$ns" "$how" --overwrite >/dev/null 2>&1
    fi
    if [ "$(label_state "$ns" "$key")" = "$state" ]; then
        return 0
    fi
    by_hand "the label \`$key\` of the namespace \`$ns\` is not as it was ($state): kubectl label namespace $ns $how$([ "$state" = absent ] || printf ' --overwrite')"
    return 1
}

# Removes a role and its binding of one name that the script made, and
# sees that both are gone.
remove_right() { # namespace, name
    local ns=$1 name=$2 left
    kubectl -n "$ns" delete rolebinding "$name" --ignore-not-found >/dev/null 2>&1
    kubectl -n "$ns" delete role "$name" --ignore-not-found >/dev/null 2>&1
    left="$(kubectl -n "$ns" get rolebinding "$name" -o name 2>/dev/null)$(kubectl -n "$ns" get role "$name" -o name 2>/dev/null)"
    if [ -z "$left" ]; then
        return 0
    fi
    by_hand "a right the script gave the Hub's account is still there: kubectl -n $ns delete role,rolebinding $name"
    return 1
}

# Writes what is owed, and what could not be put back, to the file `owed`
# of the directory of saved copies, and reads it back. Without the
# directory (the parts tried alone) there is no file.
write_owed() {
    [ -n "$work" ] || return 0
    if [ -z "$unsettled$owed" ]; then
        rm -f "$work/owed" "$work/owed.new"
        [ ! -e "$work/owed" ]
        return
    fi
    printf '%s' "$unsettled$owed" >"$work/owed.new" 2>/dev/null &&
        mv -f "$work/owed.new" "$work/owed" 2>/dev/null &&
        [ "$(cat "$work/owed" 2>/dev/null)" = "$(printf '%s' "$unsettled$owed")" ]
}

# Notes a change that is about to be made: one line, as above. Fails,
# and the change must then not be made, when the line could not be
# written to the file.
owe() {
    local before=$owed
    owed="${owed}$1
"
    if write_owed; then
        return 0
    fi
    owed=$before
    return 1
}

# As `owe`; where the line cannot be written the script stops, and what
# is owed already is put back.
owe_or_stop() { # case, the line
    if owe "$2"; then
        return 0
    fi
    bad "$1" "what is owed could not be written to $work/owed, so nothing more was changed"
    exit 1
}

# Puts back what one line says.
settle_one() {
    local what a b c d
    IFS='|' read -r what a b c d <<EOF_LINE
$1
EOF_LINE
    case "$what" in
        object)
            case "$c" in
                '' | */* | .*)
                    by_hand "a line of what is owed names no file of the saved copies: $1"
                    return 1
                    ;;
            esac
            restore_object "$a" "$b" "$work/$c" "$d"
            ;;
        label) restore_label "$a" "$b" "$c" ;;
        right) remove_right "$a" "$b" ;;
        *)
            by_hand "a line of what is owed is not understood: $1"
            return 1
            ;;
    esac
}

# Puts back the newest change that is owed and takes it off the list.
# Fails when what it puts back is not as it was; the line then stays in
# the file, for a later run.
settle_newest() {
    local call rest
    call=$(printf '%s' "$owed" | sed -n '$p')
    rest=$(printf '%s' "$owed" | sed '$d')
    owed=${rest:+$rest
}
    [ -n "$call" ] || return 0
    if settle_one "$call"; then
        write_owed || true
        return 0
    fi
    unsettled="${unsettled}$call
"
    write_owed || true
    return 1
}

# Puts back the newest change. Where that fails the script stops: no
# other case runs on a cluster that is not as it was found.
put_back() { # case, for the line that says so
    if settle_newest; then
        return 0
    fi
    bad "$1" "what the script changed could not be put back"
    exit 1
}

# The last step, whatever ended the script. It runs once.
finish() {
    local status=$?
    [ -z "$finished" ] || return 0
    finished=1
    # A signal that comes now must not end the script before everything
    # is put back, nor end a `kubectl` that puts something back: ignored
    # signals stay ignored in the commands the script runs.
    trap - EXIT
    trap '' INT TERM HUP
    while [ -n "$owed" ]; do
        settle_newest || true
    done
    if [ -z "$completed" ] && [ "$status" -ne 0 ] && [ "$fail" -eq 0 ]; then
        bad "the script ran to its end" "it stopped early with status $status; what it had changed was put back"
    fi
    if [ -n "$restore_failed" ]; then
        fail=$((fail + 1))
        echo "RESTORE FAILED: the cluster is NOT as this script found it. The content namespace may"
        echo "be without a rule that constrains it. Put back by hand, now:"
        printf '%s' "$restore_failed"
        echo "The saved copies are kept in $work"
        echo "A next run of this script, with the same release and content namespace, tries first to put back what $work/owed lists."
    elif [ -n "$work" ]; then
        # The script's own files, and the directory if nothing else is in it.
        rm -f "$work"/*.json "$work/owed" "$work/owed.new"
        rmdir "$work" 2>/dev/null
    fi
    echo "SUMMARY: $pass passed, $fail failed, $skip skipped"
    if [ "$fail" -eq 0 ]; then
        exit 0
    fi
    exit 1
}

# For `check-tests-selftest.sh`: the functions above, and nothing run.
if [ -n "${OPENSEAT_CHECK_TESTS_LIB:-}" ]; then
    # shellcheck disable=SC2317
    return 0 2>/dev/null || exit 0
fi

trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

# --- Setup: everything that is needed, before anything is changed ----------------
for tool in kubectl jq grep sed tr cut head sort cat mv rm mkdir rmdir sleep; do
    command -v "$tool" >/dev/null 2>&1 || {
        bad setup "$tool is not in PATH (nothing was changed)"
        exit 1
    }
done
for name in OPENSEAT_TEST_HUB_POD OPENSEAT_TEST_RELEASE OPENSEAT_TEST_CONTENT_NS; do
    eval "value=\${$name:-}"
    # shellcheck disable=SC2154
    [ -n "$value" ] || {
        bad setup "$name is not set"
        exit 1
    }
done
case "$settle" in
    '' | *[!0-9]*)
        bad setup "OPENSEAT_TEST_SETTLE is not a number of seconds"
        exit 1
        ;;
esac
hub_ns=${OPENSEAT_TEST_HUB_POD%%/*}
hub_pod=${OPENSEAT_TEST_HUB_POD#*/}
full=$OPENSEAT_TEST_RELEASE
ns=$OPENSEAT_TEST_CONTENT_NS
backend=${OPENSEAT_TEST_BACKEND:-kubernetes}
check=${OPENSEAT_TEST_CHECK:-openseat-hub check --config /etc/openseat/hub.toml}
keys=${OPENSEAT_TEST_KEYS_DIR:-/etc/openseat/keys}
data=${OPENSEAT_TEST_DATA_DIR:-/var/lib/openseat}
faults=" ${OPENSEAT_TEST_FAULTS:-} "
has_fault() { case "$faults" in *" $1 "*) return 0 ;; *) return 1 ;; esac; }
sa="system:serviceaccount:$hub_ns:$full"
# The directory of the saved copies: one place for a release and its
# content namespace, so that a run after a kill finds what the killed
# run saved. It is this user's own, and no link.
saved_dir=${OPENSEAT_TEST_SAVED_DIR:-${TMPDIR:-/tmp}/openseat-check-tests-$full-$ns}
if [ -e "$saved_dir" ] || [ -L "$saved_dir" ]; then
    if [ -L "$saved_dir" ] || [ ! -d "$saved_dir" ] || [ ! -O "$saved_dir" ]; then
        bad setup "$saved_dir, for the saved objects, is there and is not a directory of this user (nothing was changed)"
        exit 1
    fi
elif ! (umask 077 && mkdir -p "$saved_dir") 2>/dev/null; then
    bad setup "the directory $saved_dir for the saved objects could not be made (nothing was changed)"
    exit 1
fi
work=$saved_dir
echo "SAVED: copies of what this script removes are kept in $work while it runs. After a kill, put back by hand: kubectl create -f '$work' (a label or a right that is still owed is listed in $work/owed), or run this script again: it puts back first."

# What an earlier run of this script left, when it was killed or could
# not put something back: put back first, from its saved copies, before
# the cluster is looked at. Otherwise this run would take the state the
# earlier run left for the state to put back.
if [ -s "$work/owed" ]; then
    echo "LEFT OVER: an earlier run did not put back everything; it is put back first, from $work:"
    sed 's/^/  /' "$work/owed"
    owed="$(cat "$work/owed")
"
    while [ -n "$owed" ]; do
        settle_newest || true
    done
    if [ -n "$restore_failed" ]; then
        bad "what an earlier run left is put back" "it could not be; no case was run"
        exit 1
    fi
    ok "what an earlier run left is put back"
    sleep "$settle"
fi
# Copies of a run that owed nothing are of no use to this one.
rm -f "$work"/*.json "$work/owed.new"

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
names() { # case, a pattern that one PROBLEM line must match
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
said() { # case, a fixed string the output must hold
    case "$out" in
        *"$2"*) ok "$1" ;;
        *) bad "$1" "the output does not hold \`$2\`" ;;
    esac
}
one_line() { # case, then fixed strings that one line of the output must all hold
    local what=$1 lines
    shift
    lines=$out
    for word in "$@"; do
        lines=$(printf '%s\n' "$lines" | grep -F -- "$word")
    done
    if [ -n "$lines" ]; then
        ok "$what"
    else
        bad "$what" "no line of the output holds all of: $*"
    fi
}
not_said() { # case, a fixed string the output must not hold
    case "$out" in
        *"$2"*) bad "$1" "the output holds \`$2\`" ;;
        *) ok "$1" ;;
    esac
}

# What must not change when `check` runs, as far as it can be seen from
# outside while a Hub writes its own database and logs: the files of the
# keys directory, each by name and content (an agent authority that
# `check` made would be written there); the claims of user ids that a
# check holds, in the Hub's directory of them on the volume (`check`
# takes and gives back its own); the probes' directories on the volume;
# the time of the Hub's own record of the protections; and the pods of
# the content namespace.
hub_tools=
if in_hub sh -c 'command -v find >/dev/null && command -v sort >/dev/null && command -v cksum >/dev/null' >/dev/null 2>&1; then
    hub_tools=1
fi
keys_now() { in_hub sh -c "find '$keys' -type f -exec cksum {} + 2>/dev/null | sort" 2>/dev/null; }
# The claims of checks and the probes' directories that are there.
left_now() {
    in_hub sh -c "{ grep -l '^check:' '$data'/kubernetes-envs/uid-* 2>/dev/null; find '$data/envs' -maxdepth 1 -name 'check-*' 2>/dev/null; } | sort" 2>/dev/null
}
stored_case() { # case for the keys, case for what is left on the volume
    if [ -z "$hub_tools" ]; then
        skipped "$1" "the Hub's pod has no sh, find, sort and cksum to look with"
        skipped "$2" "the Hub's pod has no sh, find, sort and cksum to look with"
        return
    fi
    if [ "$keys_before" = "$(keys_now)" ]; then
        ok "$1"
    else
        bad "$1" "a file of $keys was added, removed or changed"
    fi
    local left
    left=$(left_now)
    if [ -z "$left" ]; then
        ok "$2"
    else
        bad "$2" "$(first_line "$left")"
    fi
}
keys_before=
[ -z "$hub_tools" ] || keys_before=$(keys_now)

# 0. Setup: the command runs at all, and examines the backend.
run_check
case "$out" in
    *"backend \`$backend\` (Kubernetes): NOT EXAMINED"*)
        bad setup "check did not examine the backend: $(first_line "$(problems)")"
        exit 1
        ;;
    *"backend \`$backend\` (Kubernetes)"*) ;;
    *)
        bad setup "check printed nothing of a backend \`$backend\` of kind kubernetes: $(first_line "$out")"
        exit 1
        ;;
esac
sound_out=$out
sound_code=$code

# 1. On a sound cluster `check` succeeds and says "ready". With a fault of
#    the cluster's state it fails.
if [ "$faults" = "  " ]; then
    if [ "$sound_code" -eq 0 ] && ! problems >/dev/null &&
        printf '%s\n' "$out" | grep -qx 'result: ready'; then
        ok "check succeeds on a sound cluster and says ready"
    else
        bad "check succeeds on a sound cluster and says ready" "status $sound_code: $(first_line "$(problems)")"
    fi
    said "on a sound cluster a start of content is not refused" \
        "a start of content is not refused by this kind"
else
    fails "check fails with the faults \`${OPENSEAT_TEST_FAULTS}\`"
fi

# 2. What is said each time, whatever the cluster.
said "the rule on ephemeral containers is shown as not probed" \
    "not probed: the rule that refuses every ephemeral container"
said "the NFS precondition of the firewall is shown as not verified" \
    "not probed: NFS precondition, not verified: a firewall on each node"
said "the NFS precondition of the cluster-wide rule is shown as not verified" \
    "not probed: NFS precondition, not verified: the chart's cluster-wide admission rule"
said "traffic from nodes and host-network pods is stated, not claimed" \
    "not probed: connections from the cluster's nodes and from pods on the host network"
said "the control run is said to be the administrator's" \
    "not probed: the control run with the rules removed: \`check\` does not make it"
said "the preview line names the cells owed" "warning: PREVIEW: this kind was tried on"
one_line "the user-id ranges are shown" "\`space_uids\` " "\`build_uids\` "
one_line "the protections are shown by column" "fs_isolation: instances " "; builds " "; runs "
said "the attempts are counted" "probed now: the Hub, with dry runs and probe pods, attempted"
said "check says that it probed now, and took no record" "backend \`$backend\`: probed now"
one_line "the Hub's account is refused reading secrets, by a review of its own access" \
    "refused, as they must be (" "get secrets in the content namespace" \
    "list secrets in the content namespace"
one_line "the Hub's account is refused exec, logs and the nodes" \
    "refused, as they must be (" "create pods/exec in the content namespace" \
    "get pods/log in the content namespace" "get nodes in the whole cluster"
one_line "the Hub's account has the rights of the chart" \
    "allowed, as they must be (" "create pods in the content namespace" \
    "list networkpolicies in the content namespace"
if printf '%s\n' "$out" | grep -qxF "backend \`$backend\`: the shared volume"; then
    ok "the volume has its section"
else
    bad "the volume has its section" "no heading for the shared volume"
fi
# The namespace's own labels: read where the chart gives the right (it
# does since the release that reads them), said as not read where not.
# Asked by the request itself, which is a request in that namespace.
reads_ns=no
if [ "$(kubectl get namespace "$ns" --as="$sa" -o name 2>/dev/null)" = "namespace/$ns" ]; then
    reads_ns=yes
fi
if [ "$reads_ns" = yes ]; then
    one_line "the namespace's own labels are read with the chart's right" \
        "get namespaces \`$ns\`" "allowed, as they must be ("
    not_said "with the right, the labels are not said to be unread" "has no right to read its namespace"
else
    one_line "without the right the labels are said to be unread, with what gives it" \
        "not probed: " "has no right to read its namespace" \
        "kubectl -n $ns create role openseat-read-namespace --verb=get --resource=namespaces --resource-name=$ns"
    skipped "with the right, the labels are not said to be unread" \
        "the chart that is installed does not give the right to read the namespace"
fi

# 3. No probe pod is left, and nothing was stored.
sleep 5
left=$(kubectl -n "$ns" get pods -l openseat.io/kind=check -o name 2>&1)
if [ -z "$left" ]; then
    ok "no probe pod is left after check"
else
    bad "no probe pod is left after check" "$(first_line "$left")"
fi
stored_case "check leaves the keys directory as it was, file by file" \
    "check leaves no claim of a user id and no probe's directory on the volume"
# The record of the protections is the running Hub's: its time must be
# the Hub's last probe, not this check's. `check` prints it. And a second
# check probes again: it takes no record, its own or the Hub's.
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
said "a second check probes again" "probed now: the Hub, with dry runs and probe pods, attempted"
not_said "a second check takes no record" "the protections the Hub recorded for this Hub and runtime are taken"

# 4. A rule removed: named by what it leaves open, and check fails.
binding="$full-content"
saved="$work/binding.json"
if save_object validatingadmissionpolicybinding "$binding" "$saved"; then
    owe_or_stop "a rule removed is named" "object|validatingadmissionpolicybinding|$binding|binding.json|"
    kubectl delete validatingadmissionpolicybinding "$binding" >/dev/null 2>&1
    # Admission takes a moment to stop.
    sleep "$settle"
    run_check
    names "a rule removed is named: the namespace is not constrained" \
        'the content namespace is not constrained: whoever can create pods there can read every space.s files \(not in force: '
    names "with a rule removed check says that no content starts" \
        'every start of content on this backend is refused now.*the content namespace is not constrained'
    fails "check fails with a rule removed"
    if printf '%s\n' "$out" | grep -q 'fs_isolation: instances MISSING'; then
        ok "fs_isolation is missing with a rule removed"
    else
        bad "fs_isolation is missing with a rule removed" \
            "$(first_line "$(printf '%s\n' "$out" | grep 'fs_isolation: instances')")"
    fi
    put_back "the binding of the admission policy is put back"
    ok "the binding of the admission policy is put back"
    sleep "$settle"
else
    skipped "a rule removed is named" "the binding \`$binding\` could not be saved, so it was not removed"
fi

# 5. The control run of the network probe (C47): with the namespace's
#    network policies removed, and the chart's policy on the Hub's pods,
#    every connection the probe refuses must open. `check` cannot remove a rule, so the administrator's script
#    does, and `check` says that this run is the control run. Not run
#    where the plug-in enforces nothing: there every run is one.
if has_fault no-plugin; then
    run_check
    if printf '%s\n' "$out" | grep -Eq '^ *network_policy: instances MISSING'; then
        ok "without an enforcing plug-in network_policy is missing"
    else
        bad "without an enforcing plug-in network_policy is missing" \
            "$(first_line "$(printf '%s\n' "$out" | grep 'network_policy: instances')")"
    fi
    said "without an enforcing plug-in the default require refuses every deployment" \
        "REQUIRED by isolation.require: every deployment is refused with \`isolation.protection_missing\`"
    one_line "without an enforcing plug-in a connection that opened is listed" \
        "(network_policy, Instances)"
    fails "check fails without an enforcing plug-in"
else
    policies=$(kubectl -n "$ns" get networkpolicies.networking.k8s.io -o json 2>/dev/null |
        jq -r '.items[].metadata.name' 2>/dev/null)
    saved_all=1
    for policy in $policies; do
        save_object networkpolicy "$policy" "$work/policy-$policy.json" "$ns" || saved_all=
    done
    # The chart's policy on the Hub's own pods goes too: with it in force
    # a content pod's connection to the Hub does not open, and the control
    # run would show a rule it did not remove.
    hub_policy=
    if kube_in "$hub_ns" get networkpolicy "$full-hub" >/dev/null 2>&1; then
        hub_policy=$full-hub
        save_object networkpolicy "$hub_policy" "$work/hub-policy-$hub_policy.json" "$hub_ns" || saved_all=
    fi
    if [ -z "$policies" ]; then
        skipped "the control run of the network probe" "the content namespace has no network policy to remove"
    elif [ -z "$saved_all" ]; then
        skipped "the control run of the network probe" \
            "a network policy could not be saved, so none was removed"
    else
        for policy in $policies; do
            owe_or_stop "the control run of the network probe" "object|networkpolicy|$policy|policy-$policy.json|$ns"
            kubectl -n "$ns" delete networkpolicy "$policy" >/dev/null 2>&1
        done
        if [ -n "$hub_policy" ]; then
            owe_or_stop "the control run of the network probe" \
                "object|networkpolicy|$hub_policy|hub-policy-$hub_policy.json|$hub_ns"
            kubectl -n "$hub_ns" delete networkpolicy "$hub_policy" >/dev/null 2>&1
        fi
        sleep "$settle"
        run_check
        said "with the policies removed check says it is the control run" \
            "this run is the control run of the network probe"
        fails "check fails with the network policies removed"
        control=$(printf '%s\n' "$out" | grep -m1 'control run of the network probe')
        tried=$(printf '%s\n' "$out" | grep -m1 'the probe pods tried ')
        total=$(printf '%s\n' "$tried" | sed -n 's/.*tried \([0-9][0-9]*\) connection.*/\1/p')
        opened=$(printf '%s\n' "$tried" | sed -n 's/.* \([0-9][0-9]*\) opened,.*/\1/p')
        # A control run shows every connection the probe tried opening,
        # and none that did not open or could not be judged: one that
        # does not open with no policy at all is one the probe cannot
        # judge with the rules in force either, and is a fault here.
        case "$control" in
            *" 0 did not open and 0 could not be judged"*)
                if [ -n "$total" ] && [ "$total" -gt 0 ] && [ "$opened" = "$total" ]; then
                    ok "in the control run every connection the probe tried opened ($opened of $total)"
                else
                    bad "in the control run every connection the probe tried opened" "$(first_line "$tried")"
                fi
                ;;
            *) bad "in the control run every connection the probe tried opened" "$(first_line "$control")" ;;
        esac
        for policy in $policies $hub_policy; do
            put_back "the network policies are put back"
        done
        ok "the network policies are put back"
        sleep "$settle"
    fi
fi

# 6. A namespace labelled for injection (C45): named with its label, and
#    check fails. The label is put back to what it was: where there was
#    none, it is removed.
was=$(label_state "$ns" istio-injection)
if [ -z "$was" ]; then
    skipped "a namespace labelled for injection is named with its label" \
        "the namespace's labels could not be read, so none was changed"
elif [ "$reads_ns" != yes ]; then
    skipped "a namespace labelled for injection is named with its label" \
        "the chart that is installed does not give the Hub's account the right to read the namespace"
else
    owe_or_stop "a namespace labelled for injection is named with its label" "label|$ns|istio-injection|$was"
    kubectl label namespace "$ns" istio-injection=enabled --overwrite >/dev/null 2>&1
    run_check
    # shellcheck disable=SC2016
    names "a namespace labelled for injection is named with its label" \
        'labelled for injection: the label `istio-injection: enabled`'
    fails "check fails on a namespace labelled for injection"
    put_back "the namespace's label is put back"
    ok "the namespace's label is put back to what it was ($was)"
fi

# 7. Rights the chart does not give: each named by its verb and its
#    resource, and check fails. One right at a time, so that a right to
#    `get` is not taken for one to `list`, nor `pods/exec` for `pods`.
give_right() { # case, name, verb, resource, the words of the right
    local role="openseat-check-tests-$2"
    owe_or_stop "$1 is named" "right|$ns|$role"
    kubectl -n "$ns" create role "$role" --verb="$3" --resource="$4" >/dev/null 2>&1
    kubectl -n "$ns" create rolebinding "$role" --role="$role" --serviceaccount="$hub_ns:$full" >/dev/null 2>&1
    sleep 2
    run_check
    names "$1 is named" "has a right the chart does not give.*: $5 in the content namespace"
    fails "check fails when the account has $1"
    put_back "the right ($1) is taken away"
}
give_right "a right to list secrets" list-secrets list secrets 'list secrets'
give_right "a right to get secrets" get-secrets get secrets 'get secrets'
give_right "a right to run a command in a pod" exec create pods/exec 'create pods/exec'
give_right "a right to read a pod's log" log get pods/log 'get pods/log'

# 8. Images: an index digest is accepted and its id shown; the manifest
#    of another architecture is named.
run_check
image_lines() { printf '%s\n' "$out" | grep -F "  $1 ("; }
if [ -n "${OPENSEAT_TEST_INDEX_IMAGE:-}" ]; then
    lines=$(image_lines "$OPENSEAT_TEST_INDEX_IMAGE")
    case "$lines" in
        *PROBLEM*) bad "an index digest is accepted and its id shown" "$(first_line "$lines")" ;;
        *) if printf '%s\n' "$lines" | grep -Eq 'usable, id sha256:[0-9a-f]{12},'; then
            ok "an index digest is accepted and its id shown"
        else
            bad "an index digest is accepted and its id shown" "no id in: $(first_line "$lines")"
        fi ;;
    esac
else
    skipped "an index digest is accepted and its id shown" "OPENSEAT_TEST_INDEX_IMAGE is not set"
fi
if has_fault other-arch; then
    names "a manifest of another architecture is named" 'backend\.image_wrong_platform'
    if [ -n "${OPENSEAT_TEST_OTHER_ARCH:-}" ]; then
        names "the image of another architecture is named by its entry" \
            "PROBLEM: $OPENSEAT_TEST_OTHER_ARCH \(.*backend\.image_wrong_platform"
    fi
else
    skipped "a manifest of another architecture is named" "the fault \`other-arch\` was not prepared"
fi

# 9. The volume.
if has_fault soft; then
    # shellcheck disable=SC2016
    names "a mount with soft is named" 'NFS mounted with `soft`'
else
    skipped "a mount with soft is named" "the fault \`soft\` was not prepared"
fi
if has_fault root-squash; then
    names "root squashing is named as the cause" 'the cause is root squashing'
    names "with root squashing check says that no probe pod answered" \
        'no probe pod answered, so no protection was probed'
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
        names "the node without the profile is named" \
            "could not run under the profile.*$OPENSEAT_TEST_UNLOADED_NODE"
    else
        skipped "the node without the profile is named" "OPENSEAT_TEST_UNLOADED_NODE is not set"
    fi
else
    skipped "a profile that is not loaded on a labelled node is named" \
        "the fault \`profile-not-loaded\` was not prepared"
fi

# 11. After everything: no probe pod is left, and nothing was stored.
sleep 5
left=$(kubectl -n "$ns" get pods -l openseat.io/kind=check -o name 2>&1)
if [ -z "$left" ]; then
    ok "no probe pod is left at the end"
else
    bad "no probe pod is left at the end" "$(first_line "$left")"
fi
stored_case "the keys directory is as it was at the end, file by file" \
    "no claim of a check's user id and no probe's directory is left at the end"

completed=1
exit 0
