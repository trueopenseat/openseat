#!/bin/bash
# The cluster harness of the `kubernetes` kind (stage 6, piece 6.1-H): the
# Hub in a real cluster, from the chart to a served page, end to end. It
# installs the chart with the Hub's own workload on a prepared one-node
# cluster, lets the Hub establish its protections in real pods, publishes
# a small application through the Hub's API, restarts the Hub, replaces its
# pod while an instance runs (the succession of piece 6.1-G), publishes an
# application that speaks the Hub socket and a per-user one (piece 6.2-B),
# deletes the space, and runs the other cluster scripts of this directory
# against that installation. One line for each case:
#
#   PASS <case>
#   FAIL <case>: <what was seen>
#   SKIP <case>: <why it was not run>
#
# and a last line `SUMMARY: <n> passed, <n> failed, <n> skipped`, which
# counts the cases of the scripts it runs as well (their lines are passed
# on, each after the script's name). The exit status is 1 when a case
# failed, 0 otherwise.
#
# The cluster it is for: ONE node (k3s is enough), Kubernetes 1.30 or
# later, a network plug-in that enforces NetworkPolicy, and an NFS export
# that does not squash root for the node. Run it ON that node, as root:
# it loads the AppArmor profile, makes a directory in the export, and acts
# on the volume as the Hub's user. The node needs about 2 CPUs that no pod
# has requested (the probes are six pods at once, of 300 m each) and more
# than 15% of its disk free: a kubelet that is short of disk removes the
# images no pod uses, the imported ones among them, and then evicts pods.
#
# What it needs (environment)
#   KUBECONFIG  the cluster, with administrator rights.
#   helm 3.14 or later, kubectl, curl, python3 and setpriv in PATH.
#   OPENSEAT_TEST_HUB_IMAGE, OPENSEAT_TEST_AGENT_IMAGE
#               both images BY DIGEST, as the node holds them: the lines
#               `hub, in k3s:` and `agent, in k3s:` of
#               `packaging/kubernetes/build-images.sh --import-k3s`.
#   OPENSEAT_TEST_CONTENT_IMAGE
#               an image BY DIGEST with a Python and uv that the node
#               holds by its digest alone (no tag beside it): the image of
#               tests/images/podman-test.Containerfile, built and imported
#               by tests/cluster/kubernetes/import-image.sh.
#   OPENSEAT_TEST_NFS_SERVER
#               the address the node mounts the export from.
#   OPENSEAT_TEST_NFS_EXPORT
#               the exported directory, which is also a directory of this
#               machine (the node is its own NFS server, or has the export
#               mounted at the same path). The harness makes
#               `<export>/<release>` and removes it at the end.
#   OPENSEAT_TEST_CLI
#               the `openseat` client program of this tree (`cargo build
#               -p openseat-cli` makes `target/debug/openseat`). Default:
#               `openseat` in PATH.
#
# What it can use (each is optional)
#   OPENSEAT_TEST_PYTHON_VERSION, OPENSEAT_TEST_PYTHON_PATH,
#   OPENSEAT_TEST_UV_DIR
#               the interpreter and the directory of uv in the content
#               image. Default: 3.13, /usr/local/bin/python3.13, /opt/uv
#               (tests/images/podman-test.Containerfile).
#   OPENSEAT_TEST_PORT
#               a free port of this machine's loopback address, for the
#               port-forward to the Hub. Default 18480.
#   OPENSEAT_TEST_REQUIRE
#               the backend entry's `require`, as words. Default `default`:
#               the key is left out, and the kind's own default holds
#               (`fs_isolation`, `peer_isolation`, `network_policy` and
#               `survives_hub_restart`).
#   OPENSEAT_TEST_FIRST_PROCESS
#               the chart's `hub.firstProcess`: `hub` (default) or `tini`.
#               `hub` on a node whose default AppArmor profile refuses a
#               signal between two processes of a container: with `tini`
#               the stage `restart` then fails, and says so.
#   OPENSEAT_TEST_NAME_PREFIX
#               what the release's name begins with (default `openseat`),
#               for a cluster whose other users go by a prefix; it must
#               hold "openseat". Passed on to chart-tests.sh.
#   OPENSEAT_TEST_STAGES
#               the stages to run, as words. Default "chart install
#               status content runs protections restart succession
#               hubsocket delete check files command", which
#               is also their order whatever the order of the words.
#               `install` is needed by every later one, and `content` by
#               `restart`, `succession` and `delete`. `hubsocket` publishes
#               two spaces of its own (the `hub-socket` and `per-user`
#               fixtures of the Hub's tests) and deletes them again. `chart` is chart-tests.sh, which
#               installs a release of its own before this one.
#   OPENSEAT_TEST_INTERVAL
#               passed on to protections-tests.sh: the seconds it waits
#               for the housekeeping's admission probe (default 450, twice).
#   OPENSEAT_TEST_FIXTURE
#               the bundle to publish. Default: the FastAPI fixture of the
#               Hub's tests (crates/openseat-hub/tests/fixtures/fastapi),
#               which has a uv.lock; its build reaches pypi.org through
#               the Hub.
#   OPENSEAT_K3S_CTR
#               the command that reaches the node's containerd (default
#               `k3s ctr`). Where it is found, the stage `restart` first
#               has a pod of another namespace (`<release>-tag`) run the
#               content image by a tag, which the node then names the
#               image by (C58); the instance must survive the restart with
#               a warning. The tag and the namespace are removed again.
#   OPENSEAT_K3S_CRICTL
#               the command that reaches the node's container runtime as
#               crictl (default `k3s crictl`). The stage `succession`
#               reads with it whether the container of a Hub pod deleted
#               by force still runs on the node, and that container's log.
#   OPENSEAT_TEST_KEEP=1
#               leave everything in place for a look, and say where.
#
# Names: the release `<prefix>-h-<random>` in the namespace `<release>-hub`,
# the content namespace `<release>-content`. Everything cluster-scoped it
# makes carries the release's name. At the end, whatever happened, it
# removes the release, both namespaces, the volumes, the admission rules,
# the directory in the export, and the node's label and the profile if it
# set them; the stage `hubsocket` runs one pod in `kube-system` (the
# ingress namespace the chart's rules allow), `<release>-probe`, and
# removes it. The images stay.
set -u

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
chart="$repo/packaging/kubernetes/openseat-hub"
loader="$repo/packaging/kubernetes/load-apparmor-profile.sh"
profile_file="$repo/packaging/kubernetes/openseat-content-1.apparmor"

pass=0
fail=0
skip=0
ok() { printf 'PASS %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL %s: %s\n' "$1" "$2"; fail=$((fail + 1)); }
skipped() { printf 'SKIP %s: %s\n' "$1" "$2"; skip=$((skip + 1)); }
first_line() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }
# What a failed command of the client said: its `error:` line, which a
# deployment's log tail would hide, else its last lines.
error_of() {
    printf '%s\n' "$1" | grep -m1 '^error:' || printf '%s\n' "$1" | tail -n 6
}
summary() { echo "SUMMARY: $pass passed, $fail failed, $skip skipped"; }

# --- What it was given ------------------------------------------------------
for tool in helm kubectl curl python3 setpriv; do
    command -v "$tool" >/dev/null 2>&1 || { bad setup "$tool is not in PATH"; summary; exit 1; }
done
[ "$(id -u)" = 0 ] || { bad setup "run as root, on the node"; summary; exit 1; }
for name in KUBECONFIG OPENSEAT_TEST_HUB_IMAGE OPENSEAT_TEST_AGENT_IMAGE OPENSEAT_TEST_CONTENT_IMAGE \
    OPENSEAT_TEST_NFS_SERVER OPENSEAT_TEST_NFS_EXPORT; do
    [ -n "${!name:-}" ] || { bad setup "$name is not set"; summary; exit 1; }
done
by_digest() {
    case "$1" in
    *@sha256:????????????????????????????????????????????????????????????????) return 0 ;;
    esac
    return 1
}
for name in OPENSEAT_TEST_HUB_IMAGE OPENSEAT_TEST_AGENT_IMAGE OPENSEAT_TEST_CONTENT_IMAGE; do
    by_digest "${!name}" || { bad setup "$name must be named by digest (repository@sha256:...)"; summary; exit 1; }
done
hub_image=$OPENSEAT_TEST_HUB_IMAGE
agent_image=$OPENSEAT_TEST_AGENT_IMAGE
content_image=$OPENSEAT_TEST_CONTENT_IMAGE
nfs_server=$OPENSEAT_TEST_NFS_SERVER
export_dir=$OPENSEAT_TEST_NFS_EXPORT
[ -d "$export_dir" ] || { bad setup "OPENSEAT_TEST_NFS_EXPORT ($export_dir) is not a directory of this machine"; summary; exit 1; }
read -r -a cli <<<"${OPENSEAT_TEST_CLI:-openseat}"
command -v "${cli[0]}" >/dev/null 2>&1 || { bad setup "the client \`${cli[0]}\` was not found (OPENSEAT_TEST_CLI)"; summary; exit 1; }
python_version=${OPENSEAT_TEST_PYTHON_VERSION:-3.13}
python_path=${OPENSEAT_TEST_PYTHON_PATH:-/usr/local/bin/python3.13}
uv_dir=${OPENSEAT_TEST_UV_DIR:-/opt/uv}
port=${OPENSEAT_TEST_PORT:-18480}
require=${OPENSEAT_TEST_REQUIRE:-default}
stages=${OPENSEAT_TEST_STAGES:-chart install status content runs protections restart succession hubsocket delete check files command}
first_process=${OPENSEAT_TEST_FIRST_PROCESS:-hub}
fixture=${OPENSEAT_TEST_FIXTURE:-$repo/crates/openseat-hub/tests/fixtures/fastapi}
has_stage() { case " $stages " in *" $1 "*) return 0 ;; esac; return 1; }

rand=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
name_prefix=${OPENSEAT_TEST_NAME_PREFIX:-openseat}
case "$name_prefix" in
*openseat*) ;;
*) bad setup "OPENSEAT_TEST_NAME_PREFIX must hold \"openseat\""; summary; exit 1 ;;
esac
rel="$name_prefix-h-$rand"
ns_hub="$rel-hub"
ns="$rel-content"
full="$rel" # the release's name holds "openseat": the chart's names are the release's
sts="statefulset/$full"
hub_pod="$full-0"
content_prefix="${content_image%/*}/"
volume="$export_dir/$rel"
space="h$rand"
content_domain=apps.test
hub_url="http://localhost:$port"
hub_uid=10001
group=99000
backend_name=k8s                       # the chart's default `content.backendName`
keys_dir=/var/lib/openseat-state/keys  # the chart's keys directory without a secret
aa_name=openseat-content-1
aa_label="apparmor.openseat.io/$aa_name"
work=$(mktemp -d)
export OPENSEAT_CONFIG_DIR="$work/client"
node=
loaded_by_us=no
label_by_us=no
forward_pid=

kc() { kubectl "$@"; }

# --- Cleanup, whatever happens ------------------------------------------------
cleanup() {
    status=$?
    trap - EXIT INT TERM
    [ -n "$forward_pid" ] && kill "$forward_pid" >/dev/null 2>&1
    if [ "${OPENSEAT_TEST_KEEP:-}" = 1 ]; then
        echo "INFO kept: release $rel, namespaces $ns_hub $ns, the volume $volume, the client's directory $OPENSEAT_CONFIG_DIR (the port-forward is ended)"
        exit $status
    fi
    kc delete pod --all -n "$ns" --wait=false >/dev/null 2>&1
    # The stage `hubsocket`'s control pod, if a run ended within it.
    kc -n kube-system delete pod "$rel-probe" --ignore-not-found --wait=false >/dev/null 2>&1
    helm uninstall "$rel" -n "$ns_hub" >/dev/null 2>&1
    # The chart keeps the content namespace and the claims: they are
    # removed here by name.
    kc delete namespace "$ns_hub" "$ns" --wait=true --timeout=180s >/dev/null 2>&1
    kc delete pv -l "app.kubernetes.io/instance=$rel" --wait=false >/dev/null 2>&1
    kc delete validatingadmissionpolicybinding,validatingadmissionpolicy \
        -l "app.kubernetes.io/instance=$rel" >/dev/null 2>&1
    if [ -n "$node" ] && [ "$label_by_us" = yes ]; then
        kc label node "$node" "$aa_label-" >/dev/null 2>&1
    fi
    [ "$loaded_by_us" = yes ] && "$loader" --unload "$profile_file" >/dev/null 2>&1
    untag
    case "$volume" in "$export_dir/$name_prefix"-h-*) rm -rf "$volume" ;; esac
    rm -rf "$work"
    exit $status
}
trap cleanup EXIT INT TERM

# The content image by a tag, run by a pod of another namespace (C58), and
# what removes both again.
ns_tag="$rel-tag"
tagged="${content_image%@*}:harness-$rand"
read -r -a k3s_ctr <<<"${OPENSEAT_K3S_CTR:-k3s ctr}"
read -r -a k3s_crictl <<<"${OPENSEAT_K3S_CRICTL:-k3s crictl}"
tagged_by_us=
untag() {
    [ -n "$tagged_by_us" ] || return 0
    kc delete namespace "$ns_tag" --wait=true --timeout=120s >/dev/null 2>&1
    "${k3s_ctr[@]}" --namespace k8s.io images rm "$tagged" >/dev/null 2>&1
    tagged_by_us=
}

# `run_script NAME COMMAND...`: runs one of the other scripts, passes its
# lines on after its name, and adds its counts to this script's.
run_script() {
    local name=$1 out line
    shift
    out=$("$@" 2>&1)
    while IFS= read -r line; do
        case "$line" in
        "PASS "*) pass=$((pass + 1)); printf 'PASS %s: %s\n' "$name" "${line#PASS }" ;;
        "FAIL "*) fail=$((fail + 1)); printf 'FAIL %s: %s\n' "$name" "${line#FAIL }" ;;
        "SKIP "*) skip=$((skip + 1)); printf 'SKIP %s: %s\n' "$name" "${line#SKIP }" ;;
        "SUMMARY: "*) ;;
        *) [ -n "$line" ] && printf 'INFO %s: %s\n' "$name" "$line" ;;
        esac
    done <<<"$out"
    printf '%s\n' "$out" | grep -q '^SUMMARY: ' ||
        bad "$name ran to its end" "it printed no summary: $(first_line "$(printf '%s\n' "$out" | tail -n 3)")"
}

# `wait_for SECONDS COMMAND...`: until the command succeeds.
wait_for() {
    local until=$(( $(date +%s) + $1 ))
    shift
    while ! "$@" >/dev/null 2>&1; do
        [ "$(date +%s)" -lt "$until" ] || return 1
        sleep 3
    done
}

hub_ready() {
    [ "$(kc -n "$ns_hub" get pod "$hub_pod" -o 'jsonpath={.status.containerStatuses[0].ready}' 2>/dev/null)" = true ]
}
hub_log() { first_line "$(kc -n "$ns_hub" logs "$hub_pod" --tail=5 2>&1)"; }

# The Hub answers on this machine's loopback address under its own name:
# it serves only requests that name `hub.hubHost` (the port is not
# compared), so the chart is given `localhost`, and kubectl forwards a
# local port to the pod. A forward ends with its pod: it is made again
# after every restart of the Hub.
forward() {
    [ -n "$forward_pid" ] && kill "$forward_pid" >/dev/null 2>&1
    kubectl -n "$ns_hub" port-forward "pod/$hub_pod" "$port:8080" --address 127.0.0.1 >"$work/forward.log" 2>&1 &
    forward_pid=$!
    wait_for 30 curl --silent --fail --max-time 3 --output /dev/null "$hub_url/api/v1/meta"
}

# The state of one protection of the default backend, as `admin status`
# prints it: `present`, `missing`, `PENDING: ...`, `held MISSING: ...` or
# `held PARTIAL: ...`, with `, required` after it.
state_of() {
    "${cli[@]}" admin status 2>/dev/null | awk -v p="$1" '$1 == p { $1 = ""; sub(/^ +/, ""); print; exit }'
}

# What a space answers through the Hub: the content domain does not
# resolve, so the space is named in the Host header.
token=
ask() {
    curl --silent --fail --max-time 15 -H "Host: $space.$content_domain:$port" \
        -H "Authorization: Bearer $token" "$hub_url/"
}
instance_of() { python3 -c 'import json, sys; print(json.loads(sys.argv[1])["instance"])' "$1" 2>/dev/null; }
# The pods of content (not the probes'), as `name uid` lines.
content_pods() {
    kc -n "$ns" get pods -l 'openseat.io/kind!=check' \
        -o 'jsonpath={range .items[*]}{.metadata.name} {.metadata.uid}{"\n"}{end}' 2>/dev/null
}

# --- The chart's own tests -----------------------------------------------------
if has_stage chart; then
    OPENSEAT_TEST_NFS_PATH="$export_dir" OPENSEAT_TEST_NAME_PREFIX="$name_prefix" \
        run_script chart-tests.sh "$here/chart-tests.sh"
    # The content-only install for a Hub outside the cluster, rendered and
    # refused (it needs helm only; chart-tests.sh also installs it).
    run_script chart-outside-tests.sh "$here/chart-outside-tests.sh"
fi

# --- install: the node, the chart, the first administrator, the Hub ready -----
installed=no
if has_stage install; then
    node=$(kc get nodes -o 'jsonpath={.items[*].metadata.name}' 2>/dev/null)
    case "$node" in
    "" | *" "*) bad "the cluster has one node" "its nodes: \`$node\`"; summary; exit 1 ;;
    esac

    # The volume's root: the Hub's user, the volume's group, mode 2770
    # (docs/kubernetes.md, "The volume's root").
    if install -d -o "$hub_uid" -g "$group" -m 2770 "$volume"; then
        ok "the directory of the volume is made in the export"
    else
        bad "the directory of the volume is made in the export" "$volume"
        summary
        exit 1
    fi

    # The AppArmor profile, as the operator's step loads it; one that was
    # loaded, and a label that was set, are left as they were.
    if grep -qx "$aa_name (enforce)" /sys/kernel/security/apparmor/profiles 2>/dev/null; then
        :
    elif out=$("$loader" "$profile_file" 2>&1); then
        loaded_by_us=yes
    else
        bad "the AppArmor profile is loaded" "$(first_line "$out")"
        summary
        exit 1
    fi
    if [ "$(kc get node "$node" -o "jsonpath={.metadata.labels['apparmor\.openseat\.io/$aa_name']}" 2>/dev/null)" != loaded ]; then
        kc label node "$node" "$aa_label=loaded" --overwrite >/dev/null 2>&1 && label_by_us=yes
    fi
    ok "the AppArmor profile is loaded and the node is labelled"

    # What open pods must not reach, beyond the chart's default (the
    # private ranges): the API server's own address and the node's, as a
    # range of one address each. A plug-in that applies its rules after
    # the service's address is translated (kube-router, as in k3s) lets a
    # pod with the network reach the API through its service address when
    # the API server's own address is public and not excluded; the Hub's
    # probe then finds `network_policy` missing, rightly.
    excluded=$( (
        kc get endpointslices -n default -l kubernetes.io/service-name=kubernetes \
            -o 'jsonpath={range .items[*].endpoints[*].addresses[*]}{@}{"\n"}{end}'
        kc get nodes -o 'jsonpath={range .items[*].status.addresses[*]}{.type} {.address}{"\n"}{end}' |
            awk '$1 ~ /IP$/ { print $2 }'
    ) 2>/dev/null | grep -v : | sort -u | sed 's|$|/32|' | paste -sd, -)

    extra_backend=
    if [ "$require" != default ]; then
        extra_backend="require = [$(printf '"%s", ' $require | sed 's/, $//')]"
    fi
    cat >"$work/values.yaml" <<EOF
hub:
  hubHost: localhost
  image:
    repository: "${hub_image%@*}"
    digest: "${hub_image#*@}"
  serverExtra: |
    allow_insecure_cookies = true
  extraConfig: |
    [content]
    mode = "subdomain"
    domain = "$content_domain"

    [defaults.resources]
    cpu = 1
    memory = "512MiB"
    pids = 256
    network = "allow"

    # The stage runs schedules a run every minute, which the
    # default (288 a day) refuses.
    [limits]
    schedule_firings_per_day = 1440

    [builds]
    concurrent = 2
    cpu = 2
    memory = "1GiB"
    timeout = "15m"

    [[images]]
    name = "python"
    reference = "$content_image"
    python = [{ version = "$python_version", path = "$python_path" }]
    tools = { uv = "$uv_dir" }
content:
  namespace: $ns
  agentImage: "$agent_image"
  maxInstances: 12
  maxMemory: 6GiB
  volumeGroup: $group
  allowedImagePrefixes:
    - "$content_prefix"
  extraBackendConfig: |
    $extra_backend
network:
  extraExcludedRanges: [$excluded]
storage:
  size: 10Gi
  nfs:
    server: "$nfs_server"
    path: "$volume"
  state:
    size: 1Gi
EOF
    kc create namespace "$ns_hub" >/dev/null 2>&1
    kc label namespace "$ns_hub" pod-security.kubernetes.io/enforce=restricted --overwrite >/dev/null 2>&1
    # The first administrator, by the chart's own way (`hub.initAdmin`):
    # the release is installed with the Hub held at no replica and a Job
    # that runs `openseat-hub init-admin`, which needs the database to
    # itself. The command makes no pod of content and takes seconds.
    began=$(date +%s)
    if out=$(helm install "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" \
        --set hub.firstProcess="$first_process" --set hub.initAdmin.enabled=true 2>&1); then
        ok "helm install with the Hub's workload and the Job of the first administrator"
    else
        bad "helm install with the Hub's workload and the Job of the first administrator" "$(first_line "$out")"
        summary
        exit 1
    fi
    job="job/$full-init-admin"
    kc -n "$ns_hub" wait --for=condition=complete "$job" --timeout=180s >/dev/null 2>&1
    took=$(( $(date +%s) - began ))
    # The Job's log holds both streams: the password is the line without
    # a space, the explanation the other.
    one_time=$(kc -n "$ns_hub" logs "$job" 2>/dev/null | grep -v ' ' | tail -n 1)
    if [ -n "$one_time" ]; then
        ok "the Job made the first administrator, and its log ends with the one-time password"
    else
        bad "the Job made the first administrator, and its log ends with the one-time password" \
            "after $took s: $(first_line "$(kc -n "$ns_hub" logs "$job" --tail=5 2>&1 | grep ' '; kc -n "$ns_hub" get pods 2>&1 | tail -n 3)")"
    fi
    made=$(kc -n "$ns" get pods -o name 2>&1)
    if [ -z "$made" ] && [ "$took" -le 120 ]; then
        ok "the command made no pod in the content namespace and took less than two minutes"
    else
        bad "the command made no pod in the content namespace and took less than two minutes" \
            "$took s; pods: $(first_line "$made")"
    fi
    # Without the value the Job goes, with its log, and the Hub starts.
    if out=$(helm upgrade "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" \
        --set hub.firstProcess="$first_process" 2>&1) &&
        ! kc -n "$ns_hub" get "$job" >/dev/null 2>&1; then
        ok "an upgrade without the value removes the Job and starts the Hub"
    else
        bad "an upgrade without the value removes the Job and starts the Hub" "$(first_line "$out")"
    fi

    # The Hub is ready once it has examined its images and established
    # its protections: six probe pods and one pod for each image.
    began=$(date +%s)
    if wait_for 600 hub_ready; then
        ok "the Hub's pod is ready"
        echo "INFO the Hub was ready $(( $(date +%s) - began )) s after the upgrade"
    else
        bad "the Hub's pod is ready" "after 10 minutes: $(hub_log)"
        summary
        exit 1
    fi
    admin_password=$(od -An -N18 -tx1 /dev/urandom | tr -d ' \n')
    if forward && out=$(printf '%s\n%s\n' "$one_time" "$admin_password" |
        "${cli[@]}" login --admin --server "$hub_url" --username admin --password-stdin 2>&1); then
        ok "the administrator signs in through a forwarded port"
        installed=yes
    else
        bad "the administrator signs in through a forwarded port" "$(first_line "${out:-no answer at $hub_url}" | sed "s/$one_time/<password>/g")"
    fi
fi

# --- status: the six protections, as the probes in real pods decided them -----
if has_stage status && [ "$installed" = yes ]; then
    status=$("${cli[@]}" admin status 2>&1)
    if printf '%s\n' "$status" | grep -q '(kubernetes)'; then
        ok "admin status shows the kubernetes backend"
    else
        bad "admin status shows the kubernetes backend" "$(first_line "$status")"
    fi
    for protection in fs_isolation distinct_identity peer_isolation network_policy; do
        seen=$(state_of "$protection")
        case "$seen" in
        present*) ok "$protection is present" ;;
        *) bad "$protection is present" "$(first_line "$seen")" ;;
        esac
    done
    # Partial by design: memory is tried, the bound on processes is the
    # node's own.
    seen=$(state_of resource_limits)
    case "$seen" in
    "held PARTIAL"*) ok "resource_limits is partial" ;;
    *) bad "resource_limits is partial" "$(first_line "$seen")" ;;
    esac
    # Derived in every column: the pods are the cluster's, not the Hub's
    # children.
    seen=$(state_of survives_hub_restart)
    case "$seen" in
    present*) ok "survives_hub_restart is present" ;;
    *) bad "survives_hub_restart is present" "$(first_line "$seen")" ;;
    esac
    echo "INFO admin status: $("${cli[@]}" admin status 2>&1 | grep -E '^ *(fs_isolation|distinct_identity|resource_limits|peer_isolation|network_policy|survives_hub_restart)' | cut -c1-160 | tr '\n' '|')"
    if printf '%s\n' "$("${cli[@]}" admin images 2>&1)" | awk '$1 == "python" && $2 == "current"' | grep -q ' usable '; then
        ok "the content image was examined in a pod and is usable"
    else
        bad "the content image was examined in a pod and is usable" "$(first_line "$("${cli[@]}" admin images 2>&1)")"
    fi
    # A new database and no pod of the installation: the sweep of pods
    # without a row is open at the first start already.
    if "${cli[@]}" admin backends 2>/dev/null | grep -q 'sweep of pods without a row in the database: open'; then
        ok "at the first start of a new installation the sweep of pods without a row is open"
    else
        bad "at the first start of a new installation the sweep of pods without a row is open" \
            "$(first_line "$("${cli[@]}" admin backends 2>&1 | grep sweep)")"
    fi
    left=$(kc -n "$ns" get pods -l openseat.io/kind=check -o name 2>&1)
    if [ -z "$left" ]; then
        ok "no check pod is left after the establishment"
    else
        bad "no check pod is left after the establishment" "$(first_line "$left")"
    fi
fi

# --- content: an application through the Hub's API ------------------------------
deployed=no
if has_stage content && [ "$installed" = yes ]; then
    mkdir "$work/$space" && cp -r "$fixture"/. "$work/$space/"
    if out=$(cd "$work/$space" && "${cli[@]}" init --name "$space" 2>&1 && timeout 1200 "${cli[@]}" deploy 2>&1); then
        ok "a bundle with a uv.lock is deployed: its environment is built in build pods and an instance starts"
        deployed=yes
    else
        bad "a bundle with a uv.lock is deployed: its environment is built in build pods and an instance starts" \
            "$(first_line "$(error_of "$out")")"
    fi
fi
if [ "$deployed" = yes ]; then
    token=$(cd "$work/$space" && "${cli[@]}" tokens create --label harness --scope read 2>/dev/null |
        awk '$1 == "token:" { print $2 }')
    answer=
    served() { answer=$(ask) && [ -n "$(instance_of "$answer")" ]; }
    if [ -n "$token" ] && wait_for 60 served; then
        answer=$(ask)
        ok "a page of the application is fetched through the Hub"
    else
        bad "a page of the application is fetched through the Hub" "$(first_line "${answer:-no answer}")"
    fi
    pods=$(content_pods)
    if [ "$(printf '%s\n' "$pods" | grep -c .)" = 1 ]; then
        ok "one pod of content runs, and no build pod is left"
    else
        bad "one pod of content runs, and no build pod is left" "$(first_line "$pods")"
    fi
    # The finished environment: under envs/, without the build's scratch.
    env_dir=$(find "$volume/envs" -mindepth 1 -maxdepth 1 -type d ! -name 'check-*' 2>/dev/null | head -n 1)
    if [ -n "$env_dir" ] && [ ! -e "$env_dir/.openseat-build" ]; then
        ok "the environment is on the volume, finished (no .openseat-build in it)"
    else
        bad "the environment is on the volume, finished (no .openseat-build in it)" \
            "$(first_line "$(ls -a "$volume/envs" "$env_dir" 2>&1)")"
    fi
    logs_show() { (cd "$work/$space" && "${cli[@]}" logs 2>/dev/null) | grep -q "Uvicorn running"; }
    if wait_for 60 logs_show; then
        ok "the instance's log is read from the volume"
    else
        bad "the instance's log is read from the volume" \
            "$(first_line "$(cd "$work/$space" && "${cli[@]}" logs --limit 5 2>&1)")"
    fi
fi

# --- runs: a one-off run, a scheduled one, and a run's output ---------------------
# A script of its own space (bash, no environment to build): a run asked
# for is seen as a pod of kind `run`, prints a line and exits 0; a run of
# the schedule follows within two minutes. A space of finished files
# (`static`): its deployment's run copies the page into the run's output,
# which the Hub takes and serves. No run pod and no work directory is
# left once they ended.
if has_stage runs && [ "$installed" = yes ]; then
    run_pods() { kc -n "$ns" get pods -l openseat.io/kind=run -o name 2>/dev/null; }
    # Notes every pod of a run it sees, for `$2` seconds, into `$1`, as
    # `pod/<name> <activeDeadlineSeconds>` lines.
    watch_run_pods() {
        local until=$((SECONDS + $2))
        while [ "$SECONDS" -lt "$until" ]; do
            kc -n "$ns" get pods -l openseat.io/kind=run \
                -o 'jsonpath={range .items[*]}pod/{.metadata.name} {.spec.activeDeadlineSeconds}{"\n"}{end}' \
                >>"$1" 2>/dev/null
            sleep 1
        done
    }
    # The backstop (C36): every pod of a run has `activeDeadlineSeconds`,
    # the run's time limit and `startup_timeout` and a minute, so more
    # than the start timeout and the minute alone.
    backstop_set() {
        awk '$1 ~ /^pod\// { n++; if ($2 !~ /^[0-9]+$/ || $2 <= 180) bad++ } END { exit !(n > 0 && bad == 0) }' "$1"
    }
    # The directories of the runs that ended and were removed: neither
    # `runs/<run>/` nor the agent's directory `logs/runs/<instance>` is
    # left (the run's log, `logs/runs/<run>.log`, is the Hub's and stays).
    # Both directories must be there and readable, and `find` must not
    # fail: a path that is wrong or cannot be read is no answer.
    no_run_dirs() {
        local dir left
        for dir in "$volume/runs" "$volume/logs/runs"; do
            [ -d "$dir" ] && [ -r "$dir" ] && [ -x "$dir" ] || return 1
        done
        left=$(find "$volume/runs" -mindepth 1 -maxdepth 1 2>&1) || return 1
        [ -z "$left" ] || return 1
        left=$(find "$volume/logs/runs" -mindepth 1 -maxdepth 1 -type d 2>&1) || return 1
        [ -z "$left" ]
    }
    job="${space}j"
    mkdir "$work/$job"
    # shellcheck disable=SC2016 # the script expands it, not this shell
    printf 'echo "run of $OPENSEAT_SPACE"\nsleep 5\n' >"$work/$job/main.sh"
    jobs_cli() { (cd "$work/$job" && "${cli[@]}" "$@"); }
    if out=$(jobs_cli init --name "$job" 2>&1 && cd "$work/$job" && timeout 600 "${cli[@]}" deploy 2>&1); then
        ok "a bash script is deployed on the kind"
        seen="$work/run-pods-$job"
        : >"$seen"
        watch_run_pods "$seen" 120 &
        watcher=$!
        if out=$(timeout 300 "${cli[@]}" run "$job" --follow 2>&1) && printf '%s\n' "$out" | grep -q "run of $job"; then
            ok "a one-off run prints its line and exits 0"
        else
            bad "a one-off run prints its line and exits 0" "$(first_line "$out")"
        fi
        kill "$watcher" 2>/dev/null
        wait "$watcher" 2>/dev/null
        if grep -q '^pod/' "$seen"; then
            ok "the one-off run was a pod of kind run"
            if backstop_set "$seen"; then
                ok "the run's pod has its backstop, activeDeadlineSeconds $(awk '{ print $2; exit }' "$seen") s"
            else
                bad "the run's pod has its backstop (activeDeadlineSeconds above 180 s)" "$(first_line "$(sort -u "$seen")")"
            fi
        else
            bad "the one-off run was a pod of kind run" "no pod with openseat.io/kind=run was seen"
        fi
        no_run_pod() { [ -z "$(run_pods)" ]; }
        if wait_for 120 no_run_pod; then
            ok "no pod of a run is left once it ended"
        else
            bad "no pod of a run is left once it ended" "$(first_line "$(run_pods)")"
        fi
        no_work() { [ -z "$(find "$volume/runs" -mindepth 2 -maxdepth 2 -name work 2>/dev/null)" ]; }
        if wait_for 60 no_work; then
            ok "no work directory of a run is left on the volume"
        else
            bad "no work directory of a run is left on the volume" "$(first_line "$(ls -R "$volume/runs" 2>&1)")"
        fi
        if out=$(jobs_cli schedule "* * * * *" 2>&1); then
            scheduled() { jobs_cli runs -n 10 2>/dev/null | awk '$4 == "schedule" && $2 == "succeeded"' | grep -q .; }
            if wait_for 150 scheduled; then
                ok "a run of the schedule is started as a pod and succeeds"
            else
                bad "a run of the schedule is started as a pod and succeeds" \
                    "$(first_line "$(jobs_cli runs -n 5 2>&1)")"
            fi
            jobs_cli schedule --clear >/dev/null 2>&1
        else
            bad "a run of the schedule is started as a pod and succeeds" "$(first_line "$out")"
        fi
        # Every run ended and was removed (`remove_run`): none of its
        # directories is left.
        if wait_for 120 no_run_dirs; then
            ok "the directories of the ended runs are removed (runs/<run>, logs/runs/<instance>)"
        else
            bad "the directories of the ended runs are removed (runs/<run>, logs/runs/<instance>)" \
                "$(first_line "$(ls "$volume/runs" "$volume/logs/runs" 2>&1)")"
        fi
        jobs_cli delete --yes >/dev/null 2>&1
    else
        bad "a bash script is deployed on the kind" "$(first_line "$(error_of "$out")")"
        jobs_cli delete --yes >/dev/null 2>&1
        skipped "a one-off run prints its line and exits 0" "the script is not deployed"
    fi

    # The run's output, taken: a page only the run's copy put there.
    page="${space}s"
    marker="run-output-$rand"
    mkdir "$work/$page"
    printf '<p>%s</p>\n' "$marker" >"$work/$page/index.html"
    page_cli() { (cd "$work/$page" && "${cli[@]}" "$@"); }
    seen="$work/run-pods-$page"
    : >"$seen"
    watch_run_pods "$seen" 300 &
    watcher=$!
    if out=$(page_cli init --name "$page" 2>&1 && cd "$work/$page" && timeout 600 "${cli[@]}" deploy 2>&1); then
        kill "$watcher" 2>/dev/null
        wait "$watcher" 2>/dev/null
        if grep -q '^pod/' "$seen"; then
            ok "the deployment of finished files ran a pod of kind run"
        else
            bad "the deployment of finished files ran a pod of kind run" "no pod with openseat.io/kind=run was seen"
        fi
        page_token=$(page_cli tokens create --label harness --scope read 2>/dev/null |
            awk '$1 == "token:" { print $2 }')
        page_body=
        page_served() {
            page_body=$(curl --silent --fail --max-time 15 -H "Host: $page.$content_domain:$port" \
                -H "Authorization: Bearer $page_token" "$hub_url/" 2>/dev/null) &&
                printf '%s' "$page_body" | grep -q "$marker"
        }
        if [ -n "$page_token" ] && wait_for 60 page_served; then
            ok "the run's output was taken by the Hub and is served"
        else
            bad "the run's output was taken by the Hub and is served" "$(first_line "${page_body:-no answer}")"
        fi
        if page_cli runs outputs 2>/dev/null | grep -q .; then
            ok "the space lists the output the run left"
        else
            bad "the space lists the output the run left" "$(first_line "$(page_cli runs outputs 2>&1)")"
        fi
        page_cli delete --yes >/dev/null 2>&1
    else
        kill "$watcher" 2>/dev/null
        wait "$watcher" 2>/dev/null
        bad "a space of finished files is deployed on the kind" "$(first_line "$(error_of "$out")")"
        # Made by `init` all the same: the stage `delete` finds no space
        # left on the volume.
        page_cli delete --yes >/dev/null 2>&1
    fi
fi

# --- protections-tests.sh, while a pod of content runs --------------------------
if has_stage protections && [ "$installed" = yes ]; then
    OPENSEAT_TEST_CLI="${cli[*]}" OPENSEAT_TEST_RELEASE="$full" OPENSEAT_TEST_CONTENT_NS="$ns" \
        OPENSEAT_TEST_HUB_POD="$ns_hub/$hub_pod" \
        run_script protections-tests.sh "$here/protections-tests.sh"
fi

# --- restart: the Hub's pod is replaced, the instance stays ---------------------
if has_stage restart && [ "$deployed" = yes ]; then
    # An instance nobody asked for since the stage `content` may have been
    # stopped as idle while protections-tests.sh ran: it is asked for
    # first, so that a pod runs before the Hub's is replaced.
    wait_for 120 served
    instance_before=$(instance_of "$(ask)")
    before=$(content_pods)
    # C58: another namespace's pod runs the content image by a tag, so
    # that the node names the image by it in every pod's status.
    if command -v "${k3s_ctr[0]}" >/dev/null 2>&1; then
        tagged_by_us=yes
        "${k3s_ctr[@]}" --namespace k8s.io images tag "$content_image" "$tagged" >/dev/null 2>&1
        kc create namespace "$ns_tag" >/dev/null 2>&1
        kc -n "$ns_tag" run puller --image "$tagged" --image-pull-policy=Never --restart=Never \
            --command -- sleep 1800 >/dev/null 2>&1
        puller_runs() { [ "$(kc -n "$ns_tag" get pod puller -o 'jsonpath={.status.phase}' 2>/dev/null)" = Running ]; }
        if wait_for 120 puller_runs; then
            ok "a pod of another namespace runs the content image by a tag"
        else
            bad "a pod of another namespace runs the content image by a tag" \
                "$(first_line "$(kc -n "$ns_tag" get pod puller 2>&1)")"
        fi
        app_image() {
            kc -n "$ns" get pods -l 'openseat.io/kind!=check' \
                -o 'jsonpath={range .items[*]}{range .status.containerStatuses[?(@.name=="app")]}{.image}{end}{end}' 2>/dev/null
        }
        echo "INFO the content pod's status names its image as: $(app_image | cut -c1-160)"
    fi
    kc -n "$ns_hub" delete pod "$hub_pod" --wait=true --timeout=120s >/dev/null 2>&1
    if wait_for 600 hub_ready && forward; then
        ok "the Hub's pod is replaced and is ready again"
        after=$(content_pods)
        if [ -n "$before" ] && [ "$before" = "$after" ]; then
            ok "the instance's pod is the same pod after the restart"
        else
            bad "the instance's pod is the same pod after the restart" "before \`$(first_line "$before")\`, after \`$(first_line "$after")\`"
        fi
        answer=$(ask)
        if [ -n "$instance_before" ] && [ "$(instance_of "$answer")" = "$instance_before" ]; then
            ok "the same instance answers through the new Hub"
        else
            bad "the same instance answers through the new Hub" "$(first_line "${answer:-no answer}")"
        fi
        # C35: the stop was clean and every pod has a row, so the sweep
        # of pods without a row is on.
        swept() { "${cli[@]}" admin backends 2>/dev/null | grep -q 'sweep of pods without a row in the database: open'; }
        if wait_for 120 swept; then
            ok "after a clean stop the sweep of pods without a row is open"
        else
            # A node whose default AppArmor profile refuses a signal
            # between two processes of a container: tini cannot pass TERM
            # on, and the Hub is killed, not stopped.
            why=
            if journalctl -k --since "-15min" 2>/dev/null |
                grep 'apparmor="DENIED"' | grep 'operation="signal"' | grep -q 'comm="tini"'; then
                why=" (the kernel log shows AppArmor refusing tini's signal: install with hub.firstProcess=hub, the default, here OPENSEAT_TEST_FIRST_PROCESS unset)"
            fi
            bad "after a clean stop the sweep of pods without a row is open" \
                "$(first_line "$("${cli[@]}" admin backends 2>&1 | grep sweep)")$why"
        fi
        if [ -n "$tagged_by_us" ]; then
            echo "INFO after the restart the content pod's status names its image as: $(app_image | cut -c1-160)"
            warned() { kc -n "$ns_hub" logs "$hub_pod" 2>/dev/null | grep -q 'names the image by a tag'; }
            if wait_for 120 warned; then
                ok "the instance whose image the node names by a tag survives the restart, with a warning"
                echo "INFO $(kc -n "$ns_hub" logs "$hub_pod" 2>/dev/null | grep -m1 'names the image by a tag' | cut -c1-240)"
            elif [ "$(app_image)" != "$tagged" ]; then
                skipped "the instance whose image the node names by a tag survives the restart, with a warning" \
                    "the node did not name the running pod's image by the tag ($(app_image | cut -c1-120))"
            else
                bad "the instance whose image the node names by a tag survives the restart, with a warning" \
                    "no warning in the Hub's log: $(hub_log)"
            fi
            untag
        fi
    else
        bad "the Hub's pod is replaced and is ready again" "after 10 minutes: $(hub_log)"
    fi
fi

# --- succession: a replaced Hub pod adopts at once (C33 (b), piece 6.1-G) ------
# The Hub's pod is deleted while an instance runs. Its replacement is a new
# pod of the same name with a new UID and a new runtime directory, so the
# lock of S5 C93 proves nothing; the new Hub asks the cluster for the pod
# the earlier member recorded in `member_pods`, finds it gone (the name is
# its own pod's, of another UID), says so in its log, and takes the
# earlier member's instance over at once: the same content pod answers as
# the same instance within a minute of the new Hub being ready. Then the
# same with the pod deleted by force, and the former process, where its
# container runs on, fenced.
if has_stage succession && [ "$deployed" = yes ]; then
    wait_for 120 served
    instance_before=$(instance_of "$(ask)")
    before=$(content_pods)
    old_uid=$(kc -n "$ns_hub" get pod "$hub_pod" -o 'jsonpath={.metadata.uid}' 2>/dev/null)
    kc -n "$ns_hub" delete pod "$hub_pod" --wait=true --timeout=120s >/dev/null 2>&1
    replaced() {
        local uid
        uid=$(kc -n "$ns_hub" get pod "$hub_pod" -o 'jsonpath={.metadata.uid}' 2>/dev/null)
        [ -n "$uid" ] && [ "$uid" != "$old_uid" ] && hub_ready
    }
    proof() { kc -n "$ns_hub" logs "$hub_pod" 2>/dev/null | grep 'the cluster shows gone' | grep -q "$old_uid"; }
    same_instance() { [ -n "$instance_before" ] && [ "$(instance_of "$(ask)")" = "$instance_before" ]; }
    if [ -n "$old_uid" ] && wait_for 600 replaced && forward; then
        ready_at=$(date +%s)
        new_uid=$(kc -n "$ns_hub" get pod "$hub_pod" -o 'jsonpath={.metadata.uid}' 2>/dev/null)
        ok "the Hub's pod is replaced by a pod of another UID ($old_uid, then $new_uid)"
        if wait_for 60 proof; then
            ok "the new Hub took over from the earlier member by the proof that its pod is gone"
            echo "INFO $(kc -n "$ns_hub" logs "$hub_pod" 2>/dev/null | grep -m1 'the cluster shows gone' | cut -c1-240)"
        else
            bad "the new Hub took over from the earlier member by the proof that its pod is gone" \
                "$(first_line "$(kc -n "$ns_hub" logs "$hub_pod" 2>/dev/null | grep -E 'took over|joined as|earlier member' | head -n 3)")"
        fi
        if wait_for 60 same_instance; then
            ok "the same instance answers through the new Hub within $(( $(date +%s) - ready_at )) s of its readiness"
        else
            bad "the same instance answers through the new Hub within a minute of its readiness" \
                "$(first_line "$(ask 2>&1 || echo no answer)")"
        fi
        after=$(content_pods)
        if [ -n "$before" ] && [ "$before" = "$after" ]; then
            ok "the instance's pod is the same pod after the succession"
        else
            bad "the instance's pod is the same pod after the succession" "before \`$(first_line "$before")\`, after \`$(first_line "$after")\`"
        fi
    else
        bad "the Hub's pod is replaced by a pod of another UID" "after 10 minutes: $(hub_log)"
    fi

    # The same, deleted by force (`--grace-period=0 --force`): the API
    # forgets the pod at once, while its container may still run on the
    # node. The successor takes over by the same proof; the former
    # process, if it runs on, is fenced: its member is ended, its writes
    # are refused, the agents refuse its epoch, and its rejoin is refused
    # beside the successor's pod (read from its own log on the node).
    wait_for 120 served
    instance_before=$(instance_of "$(ask)")
    old_uid=$(kc -n "$ns_hub" get pod "$hub_pod" -o 'jsonpath={.metadata.uid}' 2>/dev/null)
    old_container=$(kc -n "$ns_hub" get pod "$hub_pod" \
        -o 'jsonpath={.status.containerStatuses[?(@.name=="hub")].containerID}' 2>/dev/null)
    old_container=${old_container#*://}
    kc -n "$ns_hub" delete pod "$hub_pod" --grace-period=0 --force >/dev/null 2>&1
    if [ -n "$old_uid" ] && wait_for 600 replaced && forward; then
        ready_at=$(date +%s)
        ok "a Hub pod deleted by force is replaced by a pod of another UID"
        if wait_for 60 proof; then
            ok "after a deletion by force the new Hub took over by the proof that the former pod is gone"
        else
            bad "after a deletion by force the new Hub took over by the proof that the former pod is gone" \
                "$(first_line "$(kc -n "$ns_hub" logs "$hub_pod" 2>/dev/null | grep -E 'took over|joined as|earlier member|not checked|does not show' | head -n 3)")"
        fi
        if wait_for 60 same_instance; then
            ok "after a deletion by force the same instance answers within $(( $(date +%s) - ready_at )) s"
        else
            bad "after a deletion by force the same instance answers within a minute" \
                "$(first_line "$(ask 2>&1 || echo no answer)")"
        fi
        former_log() { "${k3s_crictl[@]}" logs "$old_container" 2>&1; }
        former_runs() {
            "${k3s_crictl[@]}" inspect -o go-template --template '{{.status.state}}' \
                "$old_container" 2>/dev/null | grep -q CONTAINER_RUNNING
        }
        fenced() {
            former_log | grep -qE 'was declared gone|is ended, or its hold was given up|agent\.epoch_lower|could not rejoin and leaves'
        }
        if [ -z "$old_container" ] || ! "${k3s_crictl[@]}" version >/dev/null 2>&1; then
            skipped "the former process of a pod deleted by force is fenced" \
                "the node's container runtime cannot be read here (${k3s_crictl[*]}; OPENSEAT_K3S_CRICTL)"
        elif ! former_runs && ! former_log >/dev/null 2>&1; then
            skipped "the former process of a pod deleted by force is fenced" \
                "its container ended with the pod and is gone from the node"
        elif wait_for 60 fenced; then
            ok "the former process of a pod deleted by force is fenced (its own log)"
            echo "INFO $(former_log | grep -m1 -E 'was declared gone|is ended|epoch_lower|could not rejoin' | cut -c1-240)"
        elif former_runs; then
            bad "the former process of a pod deleted by force is fenced" \
                "it still runs and its log says nothing of a fence: $(first_line "$(former_log | tail -n 3)")"
        else
            skipped "the former process of a pod deleted by force is fenced" \
                "its container ended before the successor came: $(first_line "$(former_log | tail -n 1)")"
        fi
    else
        bad "a Hub pod deleted by force is replaced by a pod of another UID" "after 10 minutes: $(hub_log)"
    fi
fi

# --- hubsocket: the Hub socket through the agent, and a per-user instance --------
# Piece 6.2-B. A space of the `hub-socket` fixture of the Hub's tests asks
# for its own space on OPENSEAT_HUB_SOCKET (the agent's socket in the pod's
# shared directory, carried to the Hub over the agent's link); the pod
# itself cannot open a connection to the Hub. A space of the `per-user`
# fixture with `identity = "start"` starts an instance for the one user
# who asks, and tells it whose it is. Both spaces are deleted again before
# the stage `delete`, which expects no other pod of content.
if has_stage hubsocket && [ "$installed" = yes ]; then
    wait_for 600 hub_ready
    curl --silent --fail --max-time 3 --output /dev/null "$hub_url/api/v1/meta" || forward
    # What a space answers on a path, with a token of its own.
    ask_space() {
        curl --silent --fail --max-time 15 -H "Host: $1.$content_domain:$port" \
            -H "Authorization: Bearer $2" "$hub_url$3"
    }
    field_of() {
        python3 -c 'import json, sys
v = json.loads(sys.argv[1])
for k in sys.argv[2].split("."):
    v = v.get(k) if isinstance(v, dict) else None
print("" if v is None else v)' "$1" "$2" 2>/dev/null
    }
    publish() { # space fixture extra-config: deploys, says whether it did
        mkdir "$work/$1" && cp -r "$repo/crates/openseat-hub/tests/fixtures/$2"/. "$work/$1/" &&
            (cd "$work/$1" && "${cli[@]}" init --name "$1" >/dev/null 2>&1) &&
            printf '%b' "$3" >>"$work/$1/openseat.toml" &&
            (cd "$work/$1" && timeout 1200 "${cli[@]}" deploy >"$work/$1.deploy" 2>&1)
    }
    # Sets `token` to a new read token of a space's directory. It is
    # called in this shell, not in `$(...)`, so that the token's id is kept
    # in `made_tokens`, and each is revoked again at the end of the stage.
    made_tokens=()
    token_of() {
        local pair
        token=
        pair=$( (cd "$work/$1" && "${cli[@]}" tokens create --label harness --scope read 2>/dev/null) |
            awk '$1 == "id:" { id = $2 } $1 == "token:" { value = $2 } END { if (id != "" && value != "") print id, value }')
        [ -n "$pair" ] || return 0
        made_tokens+=("${pair%% *}")
        token=${pair#* }
    }
    # Which of the addresses `host:port ...` a pod connects to, one
    # `reached host:port` line each, then `done`.
    probe_py='
import socket, sys
for target in sys.argv[1:]:
    host, port = target.rsplit(":", 1)
    try:
        socket.create_connection((host, int(port)), timeout=5).close()
        print("reached", target)
    except OSError:
        pass
print("done")'

    hs_space="s$rand"
    pods_before=$(content_pods)
    if publish "$hs_space" hub-socket "" &&
        "${cli[@]}" settings -s "$hs_space" --self-access on >/dev/null 2>&1; then
        ok "a bundle that speaks the Hub socket is deployed, with self-access on"
        token_of "$hs_space"
        hs_token=$token
        own=
        own_served() { own=$(ask_space "$hs_space" "$hs_token" /own) && [ -n "$(field_of "$own" body.name)" ]; }
        if [ -n "$hs_token" ] && wait_for 120 own_served && [ "$(field_of "$own" status)" = 200 ] &&
            [ "$(field_of "$own" body.name)" = "$hs_space" ]; then
            ok "the instance gets its own space from OPENSEAT_HUB_SOCKET, through its agent"
        else
            bad "the instance gets its own space from OPENSEAT_HUB_SOCKET, through its agent" \
                "$(first_line "${own:-no answer}")"
        fi
        place=$(field_of "$(ask_space "$hs_space" "$hs_token" /)" socket)
        case "$place" in
        */hub.sock) ok "OPENSEAT_HUB_SOCKET names hub.sock in the pod's shared directory" ;;
        *) bad "OPENSEAT_HUB_SOCKET names hub.sock in the pod's shared directory" "\`$place\`" ;;
        esac
        # Nothing in the pod opens a connection to the Hub: not to its
        # pod's address, on the port of its API or any other it declares,
        # nor to its Service. A connection that fails counts only beside a
        # control: the same probe from a pod the chart's rules let reach
        # the Hub's port (one in `hub.networkPolicy.ingressNamespace`,
        # `kube-system` by default) must reach the API port and the Service.
        hs_pod=$(comm -13 <(printf '%s\n' "$pods_before" | sort) <(content_pods | sort) | awk 'NR == 1 { print $1 }')
        hub_ip=$(kc -n "$ns_hub" get pod "$hub_pod" -o 'jsonpath={.status.podIP}' 2>/dev/null)
        hub_ports=$(kc -n "$ns_hub" get pod "$hub_pod" \
            -o 'jsonpath={range .spec.containers[*].ports[*]}{.containerPort} {end}' 2>/dev/null)
        api_port=$(kc -n "$ns_hub" get pod "$hub_pod" \
            -o 'jsonpath={.spec.containers[0].ports[?(@.name=="http")].containerPort}' 2>/dev/null)
        svc=$(kc -n "$ns_hub" get service "$full" -o 'jsonpath={.spec.clusterIP}:{.spec.ports[0].port}' 2>/dev/null)
        targets=
        for p in $hub_ports; do targets="$targets $hub_ip:$p"; done
        targets="$targets $svc"
        control_ns=kube-system
        control_pod="$rel-probe"
        control=
        control_made=
        if [ -n "$hub_ip" ] && [ -n "$api_port" ] && [ -n "${svc%:}" ] &&
            kc -n "$control_ns" run "$control_pod" --image "$content_image" --image-pull-policy=Never \
                --restart=Never --labels "app.kubernetes.io/instance=$rel" \
                --command -- sleep 600 >/dev/null 2>&1; then
            control_made=yes
            control_runs() { [ "$(kc -n "$control_ns" get pod "$control_pod" -o 'jsonpath={.status.phase}' 2>/dev/null)" = Running ]; }
            # shellcheck disable=SC2086 # the targets are words
            wait_for 120 control_runs &&
                control=$(kc -n "$control_ns" exec "$control_pod" -- python3 -c "$probe_py" $targets 2>&1)
        fi
        kc -n "$control_ns" delete pod "$control_pod" --wait=false >/dev/null 2>&1
        if printf '%s\n' "$control" | grep -qx "reached $hub_ip:$api_port" &&
            printf '%s\n' "$control" | grep -qx "reached $svc"; then
            ok "the control: a pod the rules allow reaches the Hub's API port and its Service"
            reached=
            if [ -n "$hs_pod" ]; then
                # shellcheck disable=SC2086 # the targets are words
                reached=$(kc -n "$ns" exec "$hs_pod" -c app -- python3 -c "$probe_py" $targets 2>&1)
            fi
            if [ "$reached" = "done" ]; then
                ok "the instance's pod cannot open a connection to the Hub (${targets# })"
            else
                bad "the instance's pod cannot open a connection to the Hub (${targets# })" \
                    "pod \`$hs_pod\`: $(first_line "${reached:-no answer}")"
            fi
        elif [ -n "$control_made" ]; then
            # The control ran and did not reach what the rules let it
            # reach: the chart's rules or the Hub's addresses are wrong.
            bad "the control: a pod the rules allow reaches the Hub's API port and its Service" \
                "from $control_ns: $(first_line "${control:-no probe ran}"), Hub at \`$hub_ip\` port \`$api_port\`, Service \`$svc\`"
        else
            # Only when the control cannot be made at all: the Hub's
            # addresses cannot be read, or no pod can be made from the
            # content image in that namespace.
            skipped "the instance's pod cannot open a connection to the Hub" \
                "no control pod could be made in $control_ns from \`$content_image\`, or the Hub's addresses cannot be read: Hub at \`$hub_ip\` port \`$api_port\`, Service \`$svc\`"
        fi
    else
        bad "a bundle that speaks the Hub socket is deployed, with self-access on" \
            "$(first_line "$(tail -n 6 "$work/$hs_space.deploy" 2>&1)")"
    fi

    pu_space="u$rand"
    if publish "$pu_space" per-user '\n[session]\nidentity = "start"\n\n[capacity]\nmax_instances = 2\n'; then
        ok "a per-user bundle (identity = \"start\") is deployed"
        token_of "$pu_space"
        pu_token=$token
        who=
        who_served() { who=$(ask_space "$pu_space" "$pu_token" /) && [ -n "$(field_of "$who" instance)" ]; }
        if [ -n "$pu_token" ] && wait_for 180 who_served && [ "$(field_of "$who" user)" = admin ]; then
            ok "a per-user instance starts for the user who asks and is told whose it is"
        else
            bad "a per-user instance starts for the user who asks and is told whose it is" \
                "$(first_line "${who:-no answer}")"
        fi
        again=$(ask_space "$pu_space" "$pu_token" /)
        if [ -n "$who" ] && [ "$(field_of "$again" instance)" = "$(field_of "$who" instance)" ]; then
            ok "the same user reaches the same per-user instance again"
        else
            bad "the same user reaches the same per-user instance again" "$(first_line "$again")"
        fi
    else
        bad "a per-user bundle (identity = \"start\") is deployed" \
            "$(first_line "$(tail -n 6 "$work/$pu_space.deploy" 2>&1)")"
    fi

    revoked=0
    for id in "${made_tokens[@]}"; do
        if "${cli[@]}" tokens revoke "$id" >/dev/null 2>&1; then
            revoked=$((revoked + 1))
        else
            echo "INFO the token $id was not revoked"
        fi
    done
    echo "INFO ${#made_tokens[@]} tokens made by the stage, $revoked revoked"
    for s in "$hs_space" "$pu_space"; do
        [ -d "$work/$s" ] && (cd "$work/$s" && "${cli[@]}" delete --yes >/dev/null 2>&1)
    done
    only_before() { [ "$(content_pods | awk '{ print $1 }' | sort)" = "$(printf '%s\n' "$pods_before" | awk 'NF { print $1 }' | sort)" ]; }
    if wait_for 180 only_before; then
        ok "the two spaces are deleted and their pods are gone"
    else
        bad "the two spaces are deleted and their pods are gone" "$(first_line "$(content_pods)")"
    fi
fi

# --- delete: the space, its pod, its directories, the user ids ------------------
if has_stage delete && [ "$deployed" = yes ]; then
    if out=$(cd "$work/$space" && "${cli[@]}" delete --yes 2>&1); then
        ok "the space is deleted"
    else
        bad "the space is deleted" "$(first_line "$out")"
    fi
    no_pod() { [ -z "$(content_pods)" ]; }
    if wait_for 180 no_pod; then
        ok "no pod of content is left"
    else
        bad "no pod of content is left" "$(first_line "$(content_pods)")"
    fi
    no_space() { [ -z "$(ls -A "$volume/spaces" 2>/dev/null)" ]; }
    if wait_for 180 no_space; then
        ok "the space's directory is removed from the volume"
    else
        bad "the space's directory is removed from the volume" "$(first_line "$(ls -A "$volume/spaces" 2>&1)")"
    fi
    # A claim that no note names is removed once no pod runs as its id
    # and it is two minutes old.
    no_claim() { [ -z "$(find "$volume/kubernetes-envs" -name 'uid-*' 2>/dev/null)" ]; }
    if wait_for 300 no_claim; then
        ok "no claim of a build's user id is left"
    else
        bad "no claim of a build's user id is left" "$(first_line "$(ls "$volume/kubernetes-envs" 2>&1)")"
    fi
fi

# --- check: `openseat-hub check` in the Hub's pod, and check-tests.sh ------------
if has_stage check && [ "$installed" = yes ]; then
    out=$(kc -n "$ns_hub" exec "$hub_pod" -- openseat-hub check --config /etc/openseat/hub.toml 2>&1)
    code=$?
    if [ "$code" = 0 ] && printf '%s\n' "$out" | grep -q '^result: ready'; then
        ok "openseat-hub check in the Hub's pod succeeds and says ready"
    else
        bad "openseat-hub check in the Hub's pod succeeds and says ready" \
            "exit $code: $(first_line "$(printf '%s\n' "$out" | grep -E '^ *PROBLEM|^result:|MISSING|PENDING' | sed 's/^ *//' | cut -c1-140 | head -n 6)")"
    fi
    # The two mounts of the shared volume, the Hub's and a content pod's,
    # lack `nosuid` and `nodev` though the persistent volumes name them:
    # warnings, since no_new_privs and no CAP_MKNOD were shown for both.
    carried=$(printf '%s\n' "$out" | grep -c "warning: .*did not carry them into the container's mount.*Not a problem here")
    if [ "$carried" = 2 ]; then
        ok "check gives the two mounts of the shared volume without nosuid and nodev as warnings"
    else
        bad "check gives the two mounts of the shared volume without nosuid and nodev as warnings" \
            "$carried such warnings: $(first_line "$(printf '%s\n' "$out" | grep -E 'nosuid' | cut -c1-140)")"
    fi
    printf '%s\n' "$out" | cut -c1-240 | sed 's/^/INFO check: /'
    if command -v jq >/dev/null 2>&1; then
        OPENSEAT_TEST_HUB_POD="$ns_hub/$hub_pod" OPENSEAT_TEST_RELEASE="$full" OPENSEAT_TEST_CONTENT_NS="$ns" \
            OPENSEAT_TEST_BACKEND="$backend_name" OPENSEAT_TEST_KEYS_DIR="$keys_dir" \
            run_script check-tests.sh "$here/check-tests.sh"
    else
        skipped "check-tests.sh" "jq is not in PATH"
    fi
fi

# --- files-tests.sh, on the installed release -----------------------------------
if has_stage files && [ "$installed" = yes ]; then
    OPENSEAT_TEST_NAMESPACE="$ns" OPENSEAT_TEST_VOLUME_DIR="$volume" OPENSEAT_TEST_HUB_UID="$hub_uid" \
        OPENSEAT_TEST_GROUP="$group" OPENSEAT_TEST_SPACE_UID=165000 \
        OPENSEAT_TEST_AGENT_IMAGE="$agent_image" OPENSEAT_TEST_IMAGE="$content_image" \
        run_script files-tests.sh "$here/files-tests.sh"
fi

# --- command: a command of `openseat-hub` by the chart's Job --------------------
# `hub.command.args`: the Hub is scaled to none and its pod waited for, the
# Job runs `backend sweep <backend> --list` once with the account's token,
# its log is the answer, and the upgrade without the value starts the Hub.
if has_stage command && [ "$installed" = yes ]; then
    kc -n "$ns_hub" scale "$sts" --replicas=0 >/dev/null 2>&1
    kc -n "$ns_hub" wait --for=delete "pod/$hub_pod" --timeout=180s >/dev/null 2>&1
    job="job/$full-command"
    if out=$(helm upgrade "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" \
        --set hub.firstProcess="$first_process" \
        --set-json "hub.command.args=[\"backend\",\"sweep\",\"$backend_name\",\"--list\"]" 2>&1) &&
        kc -n "$ns_hub" wait --for=condition=complete "$job" --timeout=180s >/dev/null 2>&1; then
        said=$(kc -n "$ns_hub" logs "$job" 2>&1)
        if printf '%s\n' "$said" | grep -q "pod(s) with this installation's labels" &&
            printf '%s\n' "$said" | grep -q "Nothing was changed"; then
            ok "a Job of hub.command.args runs backend sweep --list and its log answers"
        else
            bad "a Job of hub.command.args runs backend sweep --list and its log answers" "$(first_line "$said")"
        fi
        printf '%s\n' "$said" | head -n 3 | cut -c1-200 | sed 's/^/INFO sweep --list: /'
    else
        bad "a Job of hub.command.args runs backend sweep --list and its log answers" \
            "$(first_line "${out:-} $(kc -n "$ns_hub" get pods 2>&1 | tail -n 3) $(kc -n "$ns_hub" logs "$job" --tail=5 2>&1)")"
    fi
    if out=$(helm upgrade "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" \
        --set hub.firstProcess="$first_process" 2>&1) && wait_for 600 hub_ready &&
        ! kc -n "$ns_hub" get "$job" >/dev/null 2>&1; then
        ok "the upgrade without the value removes the Job and the Hub is ready again"
    else
        bad "the upgrade without the value removes the Job and the Hub is ready again" "$(first_line "${out:-} $(hub_log)")"
    fi
fi

summary
[ "$fail" -eq 0 ]
