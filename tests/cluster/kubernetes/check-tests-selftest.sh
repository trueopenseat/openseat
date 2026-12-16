#!/bin/bash
# How `check-tests.sh` puts back what it changes on a cluster, tried
# without a cluster: a stand-in for `kubectl` keeps a few objects in files
# and answers as the API does where that decides the outcome (it sets
# `uid` and `resourceVersion` on what it stores, refuses to create an
# object that carries them or that is there already, and its `apply`
# leaves the annotation `kubectl apply` leaves). `check` itself is not run: the stand-in's
# `exec` prints a fixed text, so the cases of `check-tests.sh` pass or
# fail as they may, and nothing here looks at them. What is looked at is
# the state of the stand-in's cluster after the script ended, however it
# ended.
#
#   PASS <case> / FAIL <case>: <what was seen>
#   SUMMARY: <n> passed, <n> failed
#
# It needs bash, jq and the usual tools; no cluster, and no rights.
#
#   bash tests/cluster/kubernetes/check-tests-selftest.sh [<script>]
#
# `<script>` is the script to try (default: `check-tests.sh` beside this
# file). Given another, only the cases that run a whole script are tried.
set -u

here=$(cd "$(dirname "$0")" && pwd)
script=${1:-$here/check-tests.sh}
whole_only=${1:+1}
pass=0
fail=0
ok() { printf 'PASS %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL %s: %s\n' "$1" "$2"; fail=$((fail + 1)); }
expect() { # case, whether it held (0), what was seen
    if [ "$2" -eq 0 ]; then ok "$1"; else bad "$1" "$3"; fi
}

for tool in jq sed grep sort mktemp sleep; do
    command -v "$tool" >/dev/null 2>&1 || { echo "FAIL setup: $tool is not in PATH"; exit 1; }
done
top=$(mktemp -d)
trap 'rm -rf "$top"' EXIT
jq_path=$(command -v jq)
# The real one: the script's own pauses get one that does not wait.
sleep_path=$(command -v sleep)

# --- The stand-in for kubectl ------------------------------------------------------
mkdir -p "$top/bin"
cat >"$top/bin/kubectl" <<'FAKE'
#!/bin/bash
# A stand-in for kubectl: objects are files of $OPENSEAT_FAKE_STATE/obj.
state=$OPENSEAT_FAKE_STATE
jq=$OPENSEAT_FAKE_JQ
ns=_ out= file= label= overwrite= ignore= words=()
while [ $# -gt 0 ]; do
    case "$1" in
        -n) ns=$2; shift ;;
        -o) out=$2; shift ;;
        -f) file=$2; shift ;;
        -l) label=$2; shift ;;
        -c) shift ;;
        --overwrite) overwrite=1 ;;
        --ignore-not-found) ignore=1 ;;
        --) shift; break ;;
        --*) ;;
        *) words+=("$1") ;;
    esac
    shift
done
kind_of() { # a kind as it is written, to the one name the files use
    local k=${1%%.*}
    k=$(printf '%s' "$k" | tr 'A-Z' 'a-z')
    case "$k" in networkpolicies) k=networkpolicy ;; namespaces) k=namespace ;; esac
    printf '%s' "$k"
}
path_of() { printf '%s/obj/%s.%s.%s.json' "$state" "$1" "$2" "$3"; }
changed() { printf '%s\n' "$*" >>"$state/calls"; }
# The first object that is put back after the script was sent a signal
# takes a second, and the script is sent the signal of `kill-in-restore`
# meanwhile, once.
slow_and_signalled() {
    if [ -r "$state/kill-in-restore" ] && [ -e "$state/killed" ] && [ ! -e "$state/killed-again" ]; then
        : >"$state/killed-again"
        kill -s "$(cat "$state/kill-in-restore")" "$(cat "$state/script-pid")"
        "$OPENSEAT_FAKE_SLEEP" 1
    fi
}
# Stores the object of a file as the server would. `create` refuses one
# that is there; `apply` leaves its annotation.
store() { # create or apply, file
    local how=$1 from=$2 kind name scope f
    kind=$(kind_of "$("$jq" -r '.kind' "$from")")
    name=$("$jq" -r '.metadata.name' "$from")
    scope=$("$jq" -r '.metadata.namespace // "_"' "$from")
    f=$(path_of "$kind" "$scope" "$name")
    if [ "$how" = create ] && [ -e "$f" ]; then
        echo "Error from server (AlreadyExists): $kind \"$name\" already exists" >&2
        return 1
    fi
    if [ ! -e "$f" ] && [ "$("$jq" -r '.metadata | has("resourceVersion") or has("uid")' "$from")" = true ]; then
        echo "Error from server: resourceVersion should not be set on objects to be created" >&2
        return 1
    fi
    "$jq" --arg how "$how" --arg drop "${OPENSEAT_FAKE_DROPS_LABELS:-}" '
        .metadata.uid = "u-2" | .metadata.resourceVersion = "22"
        | if $how == "apply"
          then .metadata.annotations["kubectl.kubernetes.io/last-applied-configuration"] = "{}"
          else . end
        | if $drop != "" then del(.metadata.labels) else . end' "$from" >"$f.new" && mv "$f.new" "$f"
}
case "${words[0]:-}" in
    exec)
        if [ "${1:-}" = sh ]; then
            exit 0
        fi
        # While the object named in `kill-when` is away, the script is
        # sent the signal of `kill-signal`, once.
        # `label:<key>=<value>` in `kill-when` stands for: while the
        # content namespace carries that label.
        if [ -r "$state/kill-when" ] && [ ! -e "$state/killed" ]; then
            when=$(cat "$state/kill-when")
            now=
            case "$when" in
                label:*)
                    when=${when#label:}
                    [ "$("$jq" -r --arg k "${when%%=*}" '.metadata.labels[$k] // ""' \
                        "$(path_of namespace _ content)")" = "${when#*=}" ] && now=1
                    ;;
                *) ls "$state/obj/$when".* >/dev/null 2>&1 || now=1 ;;
            esac
            if [ -n "$now" ]; then
                : >"$state/killed"
                kill -s "$(cat "$state/kill-signal")" "$(cat "$state/script-pid")"
            fi
        fi
        cat "$state/check-output"
        exit 0
        ;;
    auth)
        echo "${OPENSEAT_FAKE_CAN_I:-yes}"
        ;;
    get)
        kind=$(kind_of "${words[1]}")
        name=${words[2]:-}
        [ "$kind" = namespace ] || [ "$kind" = validatingadmissionpolicybinding ] && [ -z "$label" ] && scope=_
        scope=${scope:-$ns}
        if [ -n "$label" ]; then
            exit 0
        fi
        if [ -z "$name" ]; then
            "$jq" -s '{items: .}' "$state/obj/$kind.$scope".*.json 2>/dev/null || echo '{"items": []}'
            exit 0
        fi
        f=$(path_of "$kind" "$scope" "$name")
        if [ ! -e "$f" ]; then
            echo "Error from server (NotFound): $kind \"$name\" not found" >&2
            exit 1
        fi
        if [ "$out" = name ]; then echo "$kind/$name"; else cat "$f"; fi
        ;;
    delete)
        kind=$(kind_of "${words[1]}")
        scope=$ns
        [ "$kind" = validatingadmissionpolicybinding ] && scope=_
        f=$(path_of "$kind" "$scope" "${words[2]}")
        changed "delete $kind ${words[2]}"
        if [ -e "$f" ]; then rm -f "$f"; elif [ -z "$ignore" ]; then exit 1; fi
        ;;
    apply)
        changed "apply $file"
        [ -z "${OPENSEAT_FAKE_APPLY_FAILS:-}" ] || { echo "error: the server is gone" >&2; exit 1; }
        slow_and_signalled
        store apply "$file" || exit 1
        ;;
    label)
        f=$(path_of namespace _ "${words[2]}")
        how=${words[3]}
        changed "label ${words[2]} $how"
        case "$how" in
            *=*)
                key=${how%%=*} value=${how#*=}
                if [ -z "$overwrite" ] && [ "$("$jq" -r --arg k "$key" '(.metadata.labels // {}) | has($k)' "$f")" = true ]; then
                    echo "error: the label is there; --overwrite is false" >&2
                    exit 1
                fi
                "$jq" --arg k "$key" --arg v "$value" '.metadata.labels[$k] = $v' "$f" >"$f.new" && mv "$f.new" "$f"
                ;;
            *-)
                "$jq" --arg k "${how%-}" 'del(.metadata.labels[$k])' "$f" >"$f.new" && mv "$f.new" "$f"
                ;;
        esac
        ;;
    create)
        if [ -n "$file" ]; then
            # A file, or every `.json` of a directory.
            changed "create -f $file"
            [ -z "${OPENSEAT_FAKE_APPLY_FAILS:-}" ] || { echo "error: the server is gone" >&2; exit 1; }
            slow_and_signalled
            status=0
            if [ -d "$file" ]; then
                for one in "$file"/*.json; do
                    [ -e "$one" ] || continue
                    store create "$one" || status=1
                done
            else
                store create "$file" || status=1
            fi
            exit "$status"
        fi
        kind=$(kind_of "${words[1]}")
        changed "create $kind ${words[2]}"
        printf '{"kind": "%s", "metadata": {"name": "%s", "namespace": "%s"}, "spec": {}}\n' \
            "$kind" "${words[2]}" "$ns" >"$(path_of "$kind" "$ns" "${words[2]}")"
        ;;
    *)
        echo "the stand-in for kubectl does not know: ${words[*]}" >&2
        exit 2
        ;;
esac
FAKE
chmod +x "$top/bin/kubectl"

# A cluster as the chart leaves it: the binding of the admission policy,
# two network policies of the content namespace and the one on the Hub's
# pods, the namespace without a label for injection.
new_cluster() { # directory
    rm -rf "$1"
    mkdir -p "$1/obj" "$1/tmp"
    : >"$1/calls"
    cat >"$1/obj/validatingadmissionpolicybinding._.rel-content.json" <<'EOF'
{"apiVersion": "admissionregistration.k8s.io/v1", "kind": "ValidatingAdmissionPolicyBinding",
 "metadata": {"name": "rel-content", "uid": "u-1", "resourceVersion": "11",
   "creationTimestamp": "2020-01-01T00:00:00Z", "generation": 3,
   "labels": {"app.kubernetes.io/managed-by": "Helm"},
   "annotations": {"meta.helm.sh/release-name": "rel"},
   "managedFields": [{"manager": "helm"}]},
 "spec": {"policyName": "rel-content", "validationActions": ["Deny"],
   "matchResources": {"namespaceSelector": {"matchLabels": {"openseat.io/part": "content"}}}}}
EOF
    for policy in deny-all agent; do
        cat >"$1/obj/networkpolicy.content.$policy.json" <<EOF
{"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
 "metadata": {"name": "$policy", "namespace": "content", "uid": "u-$policy",
   "resourceVersion": "12", "generation": 1},
 "spec": {"podSelector": {}, "policyTypes": ["Ingress", "Egress"], "marker": "$policy"}}
EOF
    done
    # The chart's policy on the Hub's own pods, in the Hub's namespace.
    cat >"$1/obj/networkpolicy.hub.rel-hub.json" <<'EOF'
{"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
 "metadata": {"name": "rel-hub", "namespace": "hub", "uid": "u-rel-hub",
   "resourceVersion": "12", "generation": 1},
 "spec": {"podSelector": {"matchLabels": {"app": "hub"}}, "policyTypes": ["Ingress"], "marker": "rel-hub"}}
EOF
    cat >"$1/obj/namespace._.content.json" <<'EOF'
{"apiVersion": "v1", "kind": "Namespace",
 "metadata": {"name": "content", "uid": "u-ns", "resourceVersion": "13",
   "labels": {"openseat.io/part": "content", "pod-security.kubernetes.io/enforce": "restricted"}},
 "spec": {"finalizers": ["kubernetes"]}, "status": {"phase": "Active"}}
EOF
    # shellcheck disable=SC2016
    printf '%s\n' 'backend `kubernetes` (Kubernetes): the six protections' 'result: ready' >"$1/check-output"
}
# What a cluster is, without what the server sets: every object by its
# kind, name, labels, annotations and spec.
digest() { # directory
    for f in "$1"/obj/*.json; do
        [ -e "$f" ] || continue
        jq -S -c '{kind, name: .metadata.name, namespace: .metadata.namespace,
            labels: .metadata.labels, annotations: .metadata.annotations, spec}' "$f"
    done | sort
}
with_fake() { # directory, then a command
    local dir=$1
    shift
    OPENSEAT_FAKE_STATE=$dir OPENSEAT_FAKE_JQ=$jq_path OPENSEAT_FAKE_SLEEP=$sleep_path \
        PATH="$top/bin:$PATH" "$@"
}

# --- The parts: saving, putting back, a label, a failure -----------------------------
if [ -z "$whole_only" ]; then
    c=$top/parts
    new_cluster "$c"
    sound=$(digest "$c")
    # shellcheck disable=SC2016
    out=$(with_fake "$c" bash -c '
        set -u
        OPENSEAT_CHECK_TESTS_LIB=1 . "$1"
        work=$2
        f=$work/binding.json
        save_object validatingadmissionpolicybinding rel-content "$f" || echo "NOT SAVED"
        jq -e ".metadata | has(\"uid\") or has(\"resourceVersion\") or has(\"managedFields\") or has(\"generation\")" "$f" >/dev/null && echo "SERVER FIELDS KEPT"
        kubectl get validatingadmissionpolicybinding rel-content -o json >"$work/raw.json"
        kubectl delete validatingadmissionpolicybinding rel-content
        # The control: the object as the server gave it cannot be created again.
        kubectl apply -f "$work/raw.json" 2>/dev/null && echo "THE RAW OBJECT WAS CREATED"
        same_object validatingadmissionpolicybinding rel-content "$f" && echo "SAME WHILE AWAY"
        restore_object validatingadmissionpolicybinding rel-content "$f" || echo "NOT RESTORED"
        save_object validatingadmissionpolicybinding no-such "$work/none.json" && echo "SAVED WHAT IS NOT THERE"
        save_object networkpolicy agent "$work/p.json" content || echo "POLICY NOT SAVED"
        kubectl -n content delete networkpolicy agent
        restore_object networkpolicy agent "$work/p.json" content || echo "POLICY NOT RESTORED"
        echo "by hand: [$restore_failed]"
    ' _ "$script" "$top" 2>&1)
    [ "$out" = "by hand: []" ]
    expect "an object is saved without the server's fields and put back as it was" $? "$out"
    [ "$(digest "$c")" = "$sound" ]
    expect "after saving and putting back the cluster is as before" $? "$(digest "$c")"
    grep -q "^create -f $top/binding.json\$" "$c/calls" && ! grep -q "^apply $top/binding.json\$" "$c/calls" &&
        ! grep -q 'last-applied-configuration' "$c"/obj/*.json
    expect "an object that is away is put back with create: apply's annotation is not left on it" $? \
        "$(tr '\n' ';' <"$c/calls")"

    # An object that is there already: left alone when it is as the saved
    # copy, put right with apply when it differs. What is held against
    # the saved copy: the spec, the labels and the annotations.
    new_cluster "$c"
    live=$c/obj/validatingadmissionpolicybinding._.rel-content.json
    # shellcheck disable=SC2016
    out=$(with_fake "$c" bash -c '
        set -u
        OPENSEAT_CHECK_TESTS_LIB=1 . "$1"
        f=$2/there.json live=$3 calls=$OPENSEAT_FAKE_STATE/calls
        change() { jq "$1" "$live" >"$live.new" && mv "$live.new" "$live"; }
        save_object validatingadmissionpolicybinding rel-content "$f" || echo "NOT SAVED"
        restore_object validatingadmissionpolicybinding rel-content "$f" || echo "NOT RESTORED WHEN THE SAME"
        grep -q "^apply " "$calls" && echo "APPLIED WHEN THE SAME"
        for one in ".spec.validationActions = [\"Audit\"]" \
            ".metadata.labels[\"app.kubernetes.io/managed-by\"] = \"other\"" \
            "del(.metadata.labels)" \
            ".metadata.annotations[\"meta.helm.sh/release-name\"] = \"other\"" \
            ".metadata.annotations.more = \"one\""; do
            change "$one"
            same_object validatingadmissionpolicybinding rel-content "$f" && echo "SAME AFTER: $one"
            : >"$calls"
            restore_object validatingadmissionpolicybinding rel-content "$f" || echo "NOT RESTORED AFTER: $one"
            [ "$(tr "\n" ";" <"$calls")" = "create -f $f;apply $f;" ] || echo "CALLS AFTER $one: $(tr "\n" ";" <"$calls")"
            same_object validatingadmissionpolicybinding rel-content "$f" || echo "NOT THE SAME AFTER RESTORING: $one"
        done
        echo "by hand: [$restore_failed]"
    ' _ "$script" "$top" "$live" 2>&1)
    [ "$out" = "by hand: []" ]
    expect "an object that is there is applied only when its spec, a label or an annotation differs" $? "$out"

    new_cluster "$c"
    # shellcheck disable=SC2016
    out=$(with_fake "$c" bash -c '
        set -u
        OPENSEAT_CHECK_TESTS_LIB=1 . "$1"
        echo "before: $(label_state content istio-injection)"
        state=$(label_state content istio-injection)
        kubectl label namespace content istio-injection=enabled --overwrite
        echo "changed: $(label_state content istio-injection)"
        restore_label content istio-injection "$state" || echo "NOT RESTORED"
        echo "after: $(label_state content istio-injection)"
        kubectl label namespace content istio-injection=disabled
        state=$(label_state content istio-injection)
        kubectl label namespace content istio-injection=enabled --overwrite
        restore_label content istio-injection "$state" || echo "NOT RESTORED"
        echo "a value: $(label_state content istio-injection)"
        echo "unreadable: [$(label_state no-such-namespace istio-injection)]"
    ' _ "$script" 2>&1)
    want='before: absent
changed: value=enabled
after: absent
a value: value=disabled
unreadable: []'
    [ "$out" = "$want" ]
    expect "a label is put back to exactly what it was: absent stays absent" $? "$out"

    new_cluster "$c"
    # shellcheck disable=SC2016
    out=$(OPENSEAT_FAKE_APPLY_FAILS=1 with_fake "$c" bash -c '
        set -u
        OPENSEAT_CHECK_TESTS_LIB=1 . "$1"
        sleep() { :; }
        f=$2/failing.json
        save_object validatingadmissionpolicybinding rel-content "$f" || echo "NOT SAVED"
        kubectl delete validatingadmissionpolicybinding rel-content
        restore_object validatingadmissionpolicybinding rel-content "$f" && echo "SAID RESTORED"
        printf "%s" "$restore_failed"
    ' _ "$script" "$top" 2>&1)
    case "$out" in
        *"SAID RESTORED"* | *"NOT SAVED"*) false ;;
        *"validatingadmissionpolicybinding \`rel-content\` is not there as it was: kubectl create -f $top/failing.json"*) true ;;
        *) false ;;
    esac
    expect "an object that cannot be put back is said so, with what to do by hand" $? "$out"

    # Whatever ends the script runs the last step: here an unset variable.
    new_cluster "$c"
    sound=$(digest "$c")
    # shellcheck disable=SC2016
    out=$(with_fake "$c" bash -c '
        set -u
        OPENSEAT_CHECK_TESTS_LIB=1 . "$1"
        work=$(mktemp -d)
        trap finish EXIT
        save_object validatingadmissionpolicybinding rel-content "$work/b.json"
        owe "object|validatingadmissionpolicybinding|rel-content|b.json|" || echo "NOT NOTED"
        [ "$(cat "$work/owed")" = "object|validatingadmissionpolicybinding|rel-content|b.json|" ] || echo "NOT WRITTEN"
        echo "work: $work"
        kubectl delete validatingadmissionpolicybinding rel-content
        echo "$this_variable_is_not_set"
        echo "WENT ON"
    ' _ "$script" 2>&1)
    status=$?
    left=$(printf '%s\n' "$out" | sed -n 's/^work: //p')
    [ "$(digest "$c")" = "$sound" ] && [ "$status" -ne 0 ] && [ -n "$left" ] && [ ! -e "$left" ] &&
        case "$out" in *"WENT ON"* | *"NOT NOTED"* | *"NOT WRITTEN"*) false ;; *"SUMMARY: "*) true ;; *) false ;; esac
    expect "an unset variable ends the script through its last step, which puts back" $? "status $status: $out"
    grep -qx 'trap finish EXIT' "$script"
    expect "the script's last step is its EXIT trap" $? "no line \`trap finish EXIT\`"
fi

# --- The whole script ----------------------------------------------------------------
run_script() { # directory, then variables as `env` takes them
    local dir=$1
    shift
    OPENSEAT_FAKE_STATE=$dir OPENSEAT_FAKE_JQ=$jq_path OPENSEAT_FAKE_SLEEP=$sleep_path \
        PATH="$top/bin:$PATH" TMPDIR="$dir/tmp" \
        OPENSEAT_TEST_HUB_POD=hub/rel-0 OPENSEAT_TEST_RELEASE=rel OPENSEAT_TEST_CONTENT_NS=content \
        OPENSEAT_TEST_SETTLE=0 env "$@" bash "$script" >"$dir/out" 2>&1 &
    echo $! >"$dir/script-pid"
    wait $! 2>/dev/null
}
# Where a run of `run_script` keeps its saved copies.
saved_of() { printf '%s/tmp/openseat-check-tests-rel-content' "$1"; }
# A sleep that does not wait, for the script's own pauses.
cat >"$top/bin/sleep" <<'EOF'
#!/bin/bash
exit 0
EOF
chmod +x "$top/bin/sleep"

c=$top/whole
new_cluster "$c"
sound=$(digest "$c")
run_script "$c"
grep -q '^SUMMARY: ' "$c/out" && ! grep -q 'RESTORE FAILED' "$c/out"
expect "a whole run ends with its summary and no failed restore" $? "$(tail -n 5 "$c/out")"
[ "$(digest "$c")" = "$sound" ]
expect "after a whole run the cluster is as before: binding, policies, labels, rights" $? \
    "$(diff <(printf '%s\n' "$sound") <(digest "$c"))"
grep -q '^delete validatingadmissionpolicybinding rel-content$' "$c/calls" &&
    grep -q '^delete networkpolicy deny-all$' "$c/calls" &&
    grep -q '^label content istio-injection=enabled$' "$c/calls" &&
    grep -q '^create role openseat-check-tests-exec$' "$c/calls"
expect "the whole run did remove the binding and the policies, label the namespace and give a right" $? \
    "$(tr '\n' ';' <"$c/calls")"
# The control run removes the policy on the Hub's pods too: with it in
# force, a content pod's connection to the Hub does not open, and the
# control run would fail for a rule it did not remove.
grep -q '^delete networkpolicy rel-hub$' "$c/calls"
expect "the control run removes the policy on the Hub's pods as well" $? "$(tr '\n' ';' <"$c/calls")"
grep -q "^create -f $(saved_of "$c")/binding.json\$" "$c/calls" && ! grep -q '^apply ' "$c/calls"
expect "the whole run put every object back with create, and none with apply" $? "$(tr '\n' ';' <"$c/calls")"
grep -q "^SAVED: .*put back by hand: kubectl create -f '$(saved_of "$c")' " "$c/out" && [ ! -e "$(saved_of "$c")" ]
expect "the whole run says where the saved copies are and how to put back by hand, and leaves no copy" $? \
    "$(grep '^SAVED' "$c/out"); $(ls "$c/tmp")"

for signal in TERM HUP INT; do
    for away in validatingadmissionpolicybinding networkpolicy; do
        new_cluster "$c"
        echo "$away" >"$c/kill-when"
        echo "$signal" >"$c/kill-signal"
        run_script "$c"
        status=$?
        [ -e "$c/killed" ] && [ "$status" -ne 0 ] && grep -q '^SUMMARY: ' "$c/out" &&
            [ "$(digest "$c")" = "$sound" ]
        expect "$signal while the $away is away: the script puts it back and fails" $? \
            "status $status; $(diff <(printf '%s\n' "$sound") <(digest "$c") | tr '\n' ' '); $(tail -n 3 "$c/out" | tr '\n' ' ')"
    done
done

# A second signal while the first object is being put back: the script
# goes on and puts back the rest. A cluster of its own: a script that
# is ended there leaves a stand-in behind that still writes.
for signal in TERM HUP INT; do
    c=$top/twice-$signal
    new_cluster "$c"
    echo networkpolicy >"$c/kill-when"
    echo TERM >"$c/kill-signal"
    echo "$signal" >"$c/kill-in-restore"
    run_script "$c"
    status=$?
    [ -e "$c/killed-again" ] && [ "$status" -ne 0 ] && grep -q '^SUMMARY: ' "$c/out" &&
        ! grep -q 'RESTORE FAILED' "$c/out" && [ "$(digest "$c")" = "$sound" ]
    expect "$signal while the script puts back after TERM: it puts back everything all the same" $? \
        "status $status; $(diff <(printf '%s\n' "$sound") <(digest "$c") | tr '\n' ' '); $(tail -n 3 "$c/out" | tr '\n' ' ')"
done
c=$top/whole

# A kill that no script survives, while the binding is away: nothing is
# put back, the line `SAVED:` was printed before, and its command puts
# the binding back.
new_cluster "$c"
echo validatingadmissionpolicybinding >"$c/kill-when"
echo KILL >"$c/kill-signal"
run_script "$c"
by_hand=$(sed -n "s/^SAVED: .*put back by hand: \\(kubectl create -f '[^']*'\\) .*/\\1/p" "$c/out")
[ -e "$c/killed" ] && [ "$(digest "$c")" != "$sound" ] && ! grep -q '^SUMMARY: ' "$c/out" &&
    [ "$by_hand" = "kubectl create -f '$(saved_of "$c")'" ] && [ -s "$(saved_of "$c")/binding.json" ] &&
    [ "$(cat "$(saved_of "$c")/owed" 2>/dev/null)" = "object|validatingadmissionpolicybinding|rel-content|binding.json|" ]
expect "after KILL the saved copy and what is owed are where the line SAVED said, before anything was removed" $? \
    "by hand: $by_hand; $(find "$c/tmp" 2>&1 | tr '\n' ' '); $(tr '\n' ' ' <"$c/out")"
if [ -n "$by_hand" ]; then
    with_fake "$c" bash -c "$by_hand" >/dev/null 2>&1
fi
[ "$(digest "$c")" = "$sound" ]
expect "after KILL the command of the line SAVED puts the binding back as it was" $? \
    "$(diff <(printf '%s\n' "$sound") <(digest "$c") | tr '\n' ' ')"

# A second run after such a kill puts back first, from the saved copies
# of the first, and does not take what the first left for what was there.
second_run() { # directory, then variables: a run with no signal, its calls apart
    local dir=$1
    shift
    rm -f "$dir/kill-when" "$dir/killed"
    : >"$dir/calls"
    run_script "$dir" "$@"
}
new_cluster "$c"
echo networkpolicy >"$c/kill-when"
echo KILL >"$c/kill-signal"
run_script "$c"
[ -e "$c/killed" ] && [ "$(digest "$c")" != "$sound" ]
expect "after KILL with the network policies away they are away" $? "$(digest "$c")"
second_run "$c"
status=$?
[ "$(sed -n 1p "$c/calls")" = "create -f $(saved_of "$c")/hub-policy-rel-hub.json" ] &&
    [ "$(sed -n 2p "$c/calls")" = "create -f $(saved_of "$c")/policy-deny-all.json" ] &&
    [ "$(sed -n 3p "$c/calls")" = "create -f $(saved_of "$c")/policy-agent.json" ] &&
    grep -q '^LEFT OVER: ' "$c/out" && grep -q '^PASS what an earlier run left is put back$' "$c/out"
expect "a run after KILL puts back from the saved copies before it does anything else" $? \
    "$(head -n 3 "$c/calls" | tr '\n' ';') $(head -n 6 "$c/out" | tr '\n' ' ')"
[ "$(digest "$c")" = "$sound" ] && grep -q '^SUMMARY: ' "$c/out" && ! grep -q 'RESTORE FAILED' "$c/out" &&
    grep -q '^delete networkpolicy deny-all$' "$c/calls" && [ ! -e "$(saved_of "$c")" ]
expect "after the run that followed KILL the cluster is as before the first, and the control run was made" $? \
    "status $status; $(diff <(printf '%s\n' "$sound") <(digest "$c") | tr '\n' ' '); $(tail -n 3 "$c/out" | tr '\n' ' ')"

# The label for injection: put back to what the first run saved, not to
# `enabled`, which the second run finds.
for before in absent disabled; do
    new_cluster "$c"
    if [ "$before" != absent ]; then
        jq --arg v "$before" '.metadata.labels["istio-injection"] = $v' "$c/obj/namespace._.content.json" \
            >"$c/ns.new" && mv "$c/ns.new" "$c/obj/namespace._.content.json"
    fi
    was=$(digest "$c")
    echo 'label:istio-injection=enabled' >"$c/kill-when"
    echo KILL >"$c/kill-signal"
    run_script "$c"
    [ -e "$c/killed" ] && [ "$(digest "$c")" != "$was" ]
    expect "after KILL with the namespace labelled for injection (before: $before) the label is there" $? \
        "$(digest "$c" | grep Namespace)"
    second_run "$c"
    case "$before" in
        absent) want='label content istio-injection-' ;;
        *) want="label content istio-injection=$before" ;;
    esac
    [ "$(sed -n 1p "$c/calls")" = "$want" ] && [ "$(digest "$c")" = "$was" ] &&
        grep -q "^PASS the namespace's label is put back to what it was (${before/disabled/value=disabled})\$" "$c/out"
    expect "a run after KILL puts the label back to what the first run saved (before: $before)" $? \
        "$(sed -n 1p "$c/calls"); $(digest "$c" | grep Namespace); $(grep 'label is put back' "$c/out")"
done

# What an earlier run left and cannot be put back: the run stops, changes
# nothing, and keeps the copies and the list for the next.
new_cluster "$c"
echo networkpolicy >"$c/kill-when"
echo KILL >"$c/kill-signal"
run_script "$c"
second_run "$c" OPENSEAT_FAKE_APPLY_FAILS=1
status=$?
[ "$status" -eq 1 ] && grep -q '^RESTORE FAILED' "$c/out" && ! grep -q -e '^delete ' -e '^label ' "$c/calls" &&
    [ "$(sort "$(saved_of "$c")/owed" 2>/dev/null | tr '\n' ';')" = "object|networkpolicy|agent|policy-agent.json|content;object|networkpolicy|deny-all|policy-deny-all.json|content;object|networkpolicy|rel-hub|hub-policy-rel-hub.json|hub;" ] &&
    [ -s "$(saved_of "$c")/policy-agent.json" ] && [ -s "$(saved_of "$c")/policy-deny-all.json" ]
expect "what an earlier run left and cannot be put back stops the run, with the copies and the list kept" $? \
    "status $status: $(tail -n 7 "$c/out" | tr '\n' ' '); $(tr '\n' ';' <"$c/calls")"
second_run "$c"
[ "$(digest "$c")" = "$sound" ] && [ ! -e "$(saved_of "$c")" ]
expect "the run after that puts it back" $? "$(diff <(printf '%s\n' "$sound") <(digest "$c") | tr '\n' ' ')"

# An object that comes back without its labels is not as it was.
new_cluster "$c"
run_script "$c" OPENSEAT_FAKE_DROPS_LABELS=1
status=$?
# shellcheck disable=SC2016
[ "$status" -eq 1 ] && grep -q '^RESTORE FAILED' "$c/out" &&
    grep -q 'the validatingadmissionpolicybinding `rel-content` is not there as it was' "$c/out"
expect "a binding that comes back without its labels is a failed restore" $? \
    "status $status: $(tail -n 6 "$c/out" | tr '\n' ' ')"

new_cluster "$c"
run_script "$c" OPENSEAT_FAKE_APPLY_FAILS=1
status=$?
kept=$(sed -n 's/^The saved copies are kept in //p' "$c/out")
# shellcheck disable=SC2016
[ "$status" -eq 1 ] && grep -q '^RESTORE FAILED: the cluster is NOT as this script found it' "$c/out" &&
    grep -q 'the validatingadmissionpolicybinding `rel-content` is not there as it was: kubectl create -f ' "$c/out" &&
    [ "$kept" = "$(saved_of "$c")" ] && [ -s "$kept/binding.json" ]
expect "a binding that cannot be put back stops the script loudly, with the saved copy kept" $? \
    "status $status: $(tail -n 6 "$c/out" | tr '\n' ' ')"
! grep -q -e '^delete networkpolicy' -e '^label ' -e '^create role' "$c/calls"
expect "after a failed restore no other case changes the cluster" $? "$(tr '\n' ';' <"$c/calls")"
[ -z "$kept" ] || rm -rf "$kept"

# Without jq nothing is changed: every tool is looked for first.
new_cluster "$c"
mkdir -p "$top/nojq"
for tool in bash env grep sed tr cut head sort mktemp cat rm mv mkdir rmdir ls kill dirname; do
    ln -sf "$(command -v "$tool")" "$top/nojq/$tool"
done
ln -sf "$top/bin/kubectl" "$top/nojq/kubectl"
ln -sf "$top/bin/sleep" "$top/nojq/sleep"
OPENSEAT_FAKE_STATE=$c OPENSEAT_FAKE_JQ=$jq_path PATH="$top/nojq" \
    OPENSEAT_TEST_HUB_POD=hub/rel-0 OPENSEAT_TEST_RELEASE=rel OPENSEAT_TEST_CONTENT_NS=content \
    OPENSEAT_TEST_SETTLE=0 "$top/nojq/bash" "$script" >"$c/out" 2>&1
status=$?
[ "$status" -eq 1 ] && grep -q '^FAIL setup: jq is not in PATH' "$c/out" && [ ! -s "$c/calls" ] &&
    [ "$(digest "$c")" = "$sound" ]
expect "without jq the script changes nothing and says what is missing" $? \
    "status $status: $(tr '\n' ' ' <"$c/out"); calls: $(tr '\n' ';' <"$c/calls")"

echo "SUMMARY: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
