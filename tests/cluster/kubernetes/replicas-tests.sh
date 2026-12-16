#!/bin/bash
# The Hub on PostgreSQL in a real cluster, with two replicas behind
# Traefik (stage 6, pieces 6.3-A, 6.3-B and 6.3-C): what the stand-ins of
# the Hub's tests cannot show. It installs a release of its own with the
# Hub's database on a PostgreSQL pod, a Traefik of its own in front of the
# Hub (Traefik v3, its Kubernetes Ingress provider, only for the Hub's
# namespace), and prints one line for each case:
#
#   PASS <case>
#   FAIL <case>: <what was seen>
#   SKIP <case>: <why it was not run>
#   INFO <what was observed>
#
# and a last line `SUMMARY: <n> passed, <n> failed, <n> skipped`. The exit
# status is 1 when a case failed, 0 otherwise.
#
# Stages (OPENSEAT_TEST_STAGES, default "deadline replicas ingress", in
# that order whatever the order of the words):
#   deadline  (6.3-B) one replica. Three runs go while the database is
#             frozen, so that the Hub's heartbeats fail and it confirms no
#             deadline: the agent stops each at its deadline. One dies of
#             TERM, one ignores TERM and is killed, one exits 0 on TERM.
#             Once the database answers again the Hub reads the ends: the
#             first two are lost (`run.lost`, "stopped at its deadline")
#             and tried again, the third is a success. The exit codes and the kubelet's `finishedAt` (whole
#             seconds) are compared with the agent's mark.
#   replicas  (6.3-A) a second replica, after the administrator's
#             confirmation (C98). Capacity across both (C37): runs of
#             several spaces asked of both replicas at once never pass
#             `max_instances`, and a start beyond it ends
#             `node.at_capacity` (a space runs at most `runs_per_space`
#             at once across the replicas).
#             An instance and a run that speak the Hub socket are started
#             on the second replica, which is then killed (stopped, then
#             killed with its pod deleted, never TERM): the first cleans
#             it, takes its pod and its running run, and binds their
#             sockets again. The claims' lock (`claims.lock`) on the
#             shared volume: while a lock is held from the NFS server's
#             side, a build (of the `fastapi` fixture) takes its id, and
#             its give back waits and is tried again until the lock is let
#             go.
#   ingress   (6.3-C, needs `replicas`) through Traefik: the test at
#             start passes on both replicas; Traefik sets no cookie for a
#             value that names a healthy replica and sets one for a value
#             that names none; the order of the two Set-Cookie headers of
#             a 307; new browsers move off a draining replica, and those
#             with its own value stay.
#
# The cluster it is for: as run-all.sh's (ONE node, k3s is enough, an NFS
# export that does not squash root, the AppArmor profile; run on the node
# as root), with no other release of the chart installed (each release's
# rule against NFS refuses the persistent volumes of another), and about
# 3 GiB of memory free. It also needs openssl, unshare and mount, and
# the images of PostgreSQL and of Traefik on the node or reachable. The
# PostgreSQL pod runs with the AppArmor profile `Unconfined` (its
# namespace is not restricted): under a node's default profile that
# refuses signals between the processes of a container, its I/O workers
# are never woken and a connection hangs in authentication.
#
# What it needs (environment): what run-all.sh needs (KUBECONFIG,
# OPENSEAT_TEST_HUB_IMAGE, OPENSEAT_TEST_AGENT_IMAGE,
# OPENSEAT_TEST_CONTENT_IMAGE, OPENSEAT_TEST_NFS_SERVER,
# OPENSEAT_TEST_NFS_EXPORT, OPENSEAT_TEST_CLI), and can use
#   OPENSEAT_TEST_POSTGRES_IMAGE  default docker.io/library/postgres:18-alpine
#   OPENSEAT_TEST_TRAEFIK_IMAGE   default docker.io/library/traefik:v3.8.2
#   OPENSEAT_TEST_NAME_PREFIX, OPENSEAT_TEST_PYTHON_VERSION,
#   OPENSEAT_TEST_PYTHON_PATH, OPENSEAT_TEST_UV_DIR,
#   OPENSEAT_K3S_CRICTL (default `k3s crictl`), OPENSEAT_TEST_KEEP=1
#   as run-all.sh does.
#
# How it reaches the Hub. `hub.hubHost` is the name of Traefik's Service,
# `hub.<release>-ing.svc.cluster.local`, which the cluster resolves for the
# Hub's own test through the ingress. A CA made here signs the
# certificates of Traefik and of PostgreSQL; the Hub trusts it by
# `SSL_CERT_FILE` (a bundle of the node's CAs and this one, on the shared
# volume), set on the StatefulSet by a patch, since the chart has no value
# for it. The client on this machine reaches the Hub through Traefik's
# Service, with the name resolved by a hosts file bound over /etc/hosts in
# a mount namespace of its own (nothing of the machine is changed).
# Requests to one replica go through a forwarded port of that pod.
#
# Two replicas: the chart refuses more than one (release 3). The
# StatefulSet is scaled to two and the Role of the Hub's own pod is
# patched to name the second pod, after the chart installed one. Both
# replicas read the keys from one secret, copied from the first one's
# keys before the second starts.
#
# Names: the release `<prefix>-r-<random>`, its namespaces `<release>-hub`,
# `<release>-content`, `<release>-db` and `<release>-ing`. At the end it
# removes all of them, the volumes, the admission rules, the directory in
# the export, and the node's label and the profile if it set them.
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
info() { printf 'INFO %s\n' "$*"; }
first_line() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }
summary() { echo "SUMMARY: $pass passed, $fail failed, $skip skipped"; }

# --- What it was given ------------------------------------------------------
for tool in helm kubectl curl python3 openssl unshare mount sha256sum; do
    command -v "$tool" >/dev/null 2>&1 || { bad setup "$tool is not in PATH"; summary; exit 1; }
done
[ "$(id -u)" = 0 ] || { bad setup "run as root, on the node"; summary; exit 1; }
for name in KUBECONFIG OPENSEAT_TEST_HUB_IMAGE OPENSEAT_TEST_AGENT_IMAGE OPENSEAT_TEST_CONTENT_IMAGE \
    OPENSEAT_TEST_NFS_SERVER OPENSEAT_TEST_NFS_EXPORT; do
    [ -n "${!name:-}" ] || { bad setup "$name is not set"; summary; exit 1; }
done
hub_image=$OPENSEAT_TEST_HUB_IMAGE
agent_image=$OPENSEAT_TEST_AGENT_IMAGE
content_image=$OPENSEAT_TEST_CONTENT_IMAGE
nfs_server=$OPENSEAT_TEST_NFS_SERVER
export_dir=$OPENSEAT_TEST_NFS_EXPORT
[ -d "$export_dir" ] || { bad setup "OPENSEAT_TEST_NFS_EXPORT ($export_dir) is not a directory of this machine"; summary; exit 1; }
read -r -a cli_cmd <<<"${OPENSEAT_TEST_CLI:-openseat}"
command -v "${cli_cmd[0]}" >/dev/null 2>&1 || { bad setup "the client \`${cli_cmd[0]}\` was not found (OPENSEAT_TEST_CLI)"; summary; exit 1; }
read -r -a k3s_crictl <<<"${OPENSEAT_K3S_CRICTL:-k3s crictl}"
pg_image=${OPENSEAT_TEST_POSTGRES_IMAGE:-docker.io/library/postgres:18-alpine}
traefik_image=${OPENSEAT_TEST_TRAEFIK_IMAGE:-docker.io/library/traefik:v3.8.2}
python_version=${OPENSEAT_TEST_PYTHON_VERSION:-3.13}
python_path=${OPENSEAT_TEST_PYTHON_PATH:-/usr/local/bin/python3.13}
uv_dir=${OPENSEAT_TEST_UV_DIR:-/opt/uv}
stages=${OPENSEAT_TEST_STAGES:-deadline replicas ingress}
has_stage() { case " $stages " in *" $1 "*) return 0 ;; esac; return 1; }

rand=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
name_prefix=${OPENSEAT_TEST_NAME_PREFIX:-openseat}
case "$name_prefix" in
*openseat*) ;;
*) bad setup "OPENSEAT_TEST_NAME_PREFIX must hold \"openseat\""; summary; exit 1 ;;
esac
rel="$name_prefix-r-$rand"
full="$rel"
ns_hub="$rel-hub"
ns="$rel-content"
ns_db="$rel-db"
ns_ing="$rel-ing"
sts="statefulset/$full"
pod0="$full-0"
pod1="$full-1"
hub_host="hub.$ns_ing.svc.cluster.local"
pg_host="pg.$ns_db.svc.cluster.local"
cookie=openseat_lb
content_domain=apps.test
content_prefix="${content_image%/*}/"
volume="$export_dir/$rel"
hub_uid=10001
group=99000
listen_port=8080
aa_name=openseat-content-1
aa_label="apparmor.openseat.io/$aa_name"
data_dir=/var/lib/openseat
# What the Hub reads from the shared volume beside its data: the database's
# password (the Hub's user's alone) and the CAs it trusts.
secrets_rel=h6-harness
work=$(mktemp -d)
chmod 700 "$work"
export OPENSEAT_CONFIG_DIR="$work/client"
node=
loaded_by_us=no
label_by_us=no
forwards=()

kc() { kubectl "$@"; }

cleanup() {
    status=$?
    trap - EXIT INT TERM
    for p in "${forwards[@]}"; do kill "$p" >/dev/null 2>&1; done
    # A frozen cgroup is thawed whatever happens.
    for f in "$work"/frozen-*; do
        [ -f "$f" ] && echo 0 >"$(cat "$f")" 2>/dev/null
    done
    if [ "${OPENSEAT_TEST_KEEP:-}" = 1 ]; then
        echo "INFO kept: release $rel, namespaces $ns_hub $ns $ns_db $ns_ing, the volume $volume"
        exit $status
    fi
    kc delete pod --all -n "$ns" --wait=false >/dev/null 2>&1
    helm uninstall "$rel" -n "$ns_hub" >/dev/null 2>&1
    kc delete namespace "$ns_hub" "$ns" "$ns_db" "$ns_ing" --wait=true --timeout=180s >/dev/null 2>&1
    kc delete pv -l "app.kubernetes.io/instance=$rel" --wait=false >/dev/null 2>&1
    kc delete validatingadmissionpolicybinding,validatingadmissionpolicy \
        -l "app.kubernetes.io/instance=$rel" >/dev/null 2>&1
    if [ -n "$node" ] && [ "$label_by_us" = yes ]; then
        kc label node "$node" "$aa_label-" >/dev/null 2>&1
    fi
    [ "$loaded_by_us" = yes ] && "$loader" --unload "$profile_file" >/dev/null 2>&1
    case "$volume" in "$export_dir/$name_prefix"-r-*) rm -rf "$volume" ;; esac
    rm -rf "$work"
    exit $status
}
trap cleanup EXIT INT TERM

wait_for() {
    local until=$(( $(date +%s) + $1 ))
    shift
    while ! "$@" >/dev/null 2>&1; do
        [ "$(date +%s)" -lt "$until" ] || return 1
        sleep 3
    done
}
ready_of() {
    [ "$(kc -n "$ns_hub" get pod "$1" -o 'jsonpath={.status.containerStatuses[0].ready}' 2>/dev/null)" = true ]
}
# A replica of the StatefulSet's last template that is ready: an upgrade
# and then the patch of the environment replace a pod twice, and a ready
# pod of the first template is about to go.
current_of() {
    local want
    want=$(kc -n "$ns_hub" get "$sts" -o 'jsonpath={.status.updateRevision}' 2>/dev/null)
    [ -n "$want" ] &&
        [ "$(kc -n "$ns_hub" get pod "$1" -o 'jsonpath={.metadata.labels.controller-revision-hash}' 2>/dev/null)" = "$want" ] &&
        ready_of "$1"
}
log_of() { kc -n "$ns_hub" logs "$1" 2>/dev/null; }
tail_of() { first_line "$(kc -n "$ns_hub" logs "$1" --tail=4 2>&1)"; }
ip_of() { kc -n "$ns_hub" get pod "$1" -o 'jsonpath={.status.podIP}' 2>/dev/null; }
uid_of() { kc -n "$ns_hub" get pod "$1" -o 'jsonpath={.metadata.uid}' 2>/dev/null; }
# Traefik's value for a replica, as its Ingress provider keys servers.
value_of() { printf 'http://%s:%s' "$1" "$listen_port" | sha256sum | cut -c1-16; }

# --- The client, through Traefik ----------------------------------------------
# A hosts file bound over /etc/hosts in a mount namespace of the client's
# own: the Hub's name resolves to Traefik's Service there and nowhere else.
cli() {
    unshare --mount --propagation private sh -c 'mount --bind "$0" /etc/hosts && shift && exec "$@"' \
        "$work/hosts" _ env SSL_CERT_FILE="$work/tls/bundle.pem" "${cli_cmd[@]}" "$@"
}
# The client's token, read from its file; never printed.
api_token() { sed -n 's/^token = "\(.*\)"$/\1/p' "$OPENSEAT_CONFIG_DIR/config.toml" | head -n 1; }
# A request through Traefik: `tcurl HOST PATH [curl options...]`.
tcurl() {
    local host=$1 path=$2
    shift 2
    curl --silent --max-time 20 --cacert "$work/tls/ca.pem" --resolve "$host:443:$traefik_ip" "$@" "https://$host$path"
}
# A request to one replica through its forwarded port: `rcurl PORT HOST PATH [options...]`.
rcurl() {
    local port=$1 host=$2 path=$3
    shift 3
    curl --silent --max-time 20 -H "Host: $host" -H "X-Forwarded-Proto: https" "$@" "http://127.0.0.1:$port$path"
}
declare -A forward_pid=()
forward_to() { # pod port: (re)makes a forward, waits until it answers
    [ -n "${forward_pid[$2]:-}" ] && kill "${forward_pid[$2]}" >/dev/null 2>&1
    kubectl -n "$ns_hub" port-forward "pod/$1" "$2:$listen_port" --address 127.0.0.1 >"$work/forward-$2.log" 2>&1 &
    forward_pid[$2]=$!
    forwards+=($!)
    wait_for 30 curl --silent --fail --max-time 3 --output /dev/null -H "Host: $hub_host" "http://127.0.0.1:$2/api/v1/meta"
}
port0=$((18600 + RANDOM % 200))
port1=$((port0 + 1))

# --- The cgroup of a container: frozen and thawed -----------------------------
# `freeze NAMESPACE POD CONTAINER KEY`: freezes the container's cgroup
# (cgroup v2), and notes it under KEY for `thaw` and for the clean-up.
cgroup_of() {
    local id pid
    id=$(kc -n "$1" get pod "$2" -o "jsonpath={.status.containerStatuses[?(@.name==\"$3\")].containerID}" 2>/dev/null)
    id=${id#*://}
    [ -n "$id" ] || return 1
    pid=$("${k3s_crictl[@]}" inspect -o go-template --template '{{.info.pid}}' "$id" 2>/dev/null)
    [ -n "$pid" ] && [ "$pid" -gt 0 ] 2>/dev/null || return 1
    printf '/sys/fs/cgroup%s\n' "$(awk -F: '$1 == "0" { print $3 }' "/proc/$pid/cgroup")"
}
pid_of_container() {
    local id
    id=$(kc -n "$1" get pod "$2" -o "jsonpath={.status.containerStatuses[?(@.name==\"$3\")].containerID}" 2>/dev/null)
    id=${id#*://}
    [ -n "$id" ] || return 1
    "${k3s_crictl[@]}" inspect -o go-template --template '{{.info.pid}}' "$id" 2>/dev/null
}
freeze() {
    local dir
    dir=$(cgroup_of "$1" "$2" "$3") && [ -w "$dir/cgroup.freeze" ] || return 1
    printf '%s\n' "$dir/cgroup.freeze" >"$work/frozen-$4"
    echo 1 >"$dir/cgroup.freeze"
}
thaw() {
    [ -f "$work/frozen-$1" ] || return 1
    echo 0 >"$(cat "$work/frozen-$1")"
    rm -f "$work/frozen-$1"
}

# --- The node: one, the profile loaded and labelled ------------------------------
node=$(kc get nodes -o 'jsonpath={.items[*].metadata.name}' 2>/dev/null)
case "$node" in
"" | *" "*) bad "the cluster has one node" "its nodes: \`$node\`"; summary; exit 1 ;;
esac
if kc get validatingadmissionpolicy -o name 2>/dev/null | grep -q -- '-nfs-volumes$'; then
    bad "no other release of the chart is installed" \
        "$(first_line "$(kc get validatingadmissionpolicy -o name 2>/dev/null | grep -- '-nfs-volumes$')")"
    summary
    exit 1
fi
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
pod_cidr=$(kc get node "$node" -o 'jsonpath={.spec.podCIDR}' 2>/dev/null)

# --- A CA, and the certificates of PostgreSQL and Traefik -------------------------
mkdir -m 700 "$work/tls"
tls() { (cd "$work/tls" && "$@") >/dev/null 2>&1; }
cert() { # name SANs
    tls openssl req -newkey rsa:2048 -nodes -keyout "$1.key" -out "$1.csr" -subj "/CN=$1" &&
        printf 'subjectAltName=%s\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n' "$2" >"$work/tls/$1.ext" &&
        tls openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 -out "$1.pem" -extfile "$1.ext"
}
if tls openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 2 \
    -subj "/CN=openseat harness CA $rand" \
    -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" &&
    cert pg "DNS:$pg_host" &&
    cert hub "DNS:$hub_host,DNS:*.$content_domain" &&
    cat /etc/ssl/certs/ca-certificates.crt "$work/tls/ca.pem" >"$work/tls/bundle.pem" 2>/dev/null; then
    :
else
    bad "a CA and two certificates are made" "openssl failed"
    summary
    exit 1
fi
od -An -N24 -tx1 /dev/urandom | tr -d ' \n' >"$work/tls/super.pw"
od -An -N24 -tx1 /dev/urandom | tr -d ' \n' >"$work/tls/hub.pw"

# --- The volume, with the password and the CAs the Hub reads ----------------------
install -d -o "$hub_uid" -g "$group" -m 2770 "$volume" &&
    install -d -o "$hub_uid" -g "$hub_uid" -m 0700 "$volume/$secrets_rel" &&
    install -o "$hub_uid" -g "$hub_uid" -m 0600 "$work/tls/hub.pw" "$volume/$secrets_rel/password" &&
    install -o "$hub_uid" -g "$hub_uid" -m 0644 "$work/tls/ca.pem" "$volume/$secrets_rel/ca.pem" &&
    install -o "$hub_uid" -g "$hub_uid" -m 0644 "$work/tls/bundle.pem" "$volume/$secrets_rel/bundle.pem" || {
    bad "the directory of the volume is made in the export" "$volume"
    summary
    exit 1
}

# --- PostgreSQL --------------------------------------------------------------------
kc create namespace "$ns_db" >/dev/null 2>&1
kc -n "$ns_db" create secret tls pg-tls --cert="$work/tls/pg.pem" --key="$work/tls/pg.key" >/dev/null 2>&1
kc -n "$ns_db" create secret generic pg-super --from-file=password="$work/tls/super.pw" >/dev/null 2>&1
cat <<EOF | kc apply -f - >/dev/null 2>&1
apiVersion: v1
kind: Pod
metadata:
  name: pg
  namespace: $ns_db
  labels: {app: pg, app.kubernetes.io/instance: $rel}
spec:
  automountServiceAccountToken: false
  # Unconfined: the runtime's default AppArmor profile on some nodes
  # refuses a signal between two processes of a container, and the
  # server's processes signal each other (its I/O workers hang).
  securityContext: {runAsUser: 70, runAsGroup: 70, fsGroup: 70, runAsNonRoot: true, seccompProfile: {type: RuntimeDefault}, appArmorProfile: {type: Unconfined}}
  containers:
  - name: pg
    image: $pg_image
    imagePullPolicy: IfNotPresent
    args: ["-c", "ssl=on", "-c", "ssl_cert_file=/tls/tls.crt", "-c", "ssl_key_file=/tls/tls.key", "-c", "max_connections=200"]
    env:
    - {name: POSTGRES_PASSWORD_FILE, value: /super/password}
    - {name: PGDATA, value: /var/lib/postgresql/data/pgdata}
    ports: [{containerPort: 5432}]
    readinessProbe:
      exec: {command: ["pg_isready", "-U", "postgres", "-h", "127.0.0.1"]}
      periodSeconds: 3
    securityContext: {allowPrivilegeEscalation: false, capabilities: {drop: ["ALL"]}}
    resources: {requests: {cpu: 100m, memory: 128Mi}, limits: {memory: 512Mi}}
    volumeMounts:
    - {name: data, mountPath: /var/lib/postgresql/data}
    - {name: run, mountPath: /var/run/postgresql}
    - {name: tls, mountPath: /tls, readOnly: true}
    - {name: super, mountPath: /super, readOnly: true}
  volumes:
  - {name: data, emptyDir: {}}
  - {name: run, emptyDir: {}}
  - {name: tls, secret: {secretName: pg-tls, defaultMode: 0640}}
  - {name: super, secret: {secretName: pg-super, defaultMode: 0440}}
---
apiVersion: v1
kind: Service
metadata: {name: pg, namespace: $ns_db}
spec:
  selector: {app: pg}
  ports: [{port: 5432, targetPort: 5432}]
EOF
pg_ready() { [ "$(kc -n "$ns_db" get pod pg -o 'jsonpath={.status.containerStatuses[0].ready}' 2>/dev/null)" = true ]; }
psql_in() { kc -n "$ns_db" exec -i pg -- psql -v ON_ERROR_STOP=1 -q -U postgres "$@"; }
if wait_for 300 pg_ready &&
    { printf "CREATE ROLE openseat_hub LOGIN PASSWORD '%s';\n" "$(cat "$work/tls/hub.pw")"
        printf "CREATE DATABASE openseat ENCODING 'UTF8';\n"; } | psql_in -d postgres >/dev/null 2>&1 &&
    printf '%s\n' "REVOKE CREATE ON SCHEMA public FROM PUBLIC;" \
        "CREATE SCHEMA openseat AUTHORIZATION openseat_hub;" \
        "ALTER ROLE openseat_hub IN DATABASE openseat SET search_path = openseat;" \
        "GRANT CONNECT ON DATABASE openseat TO openseat_hub;" | psql_in -d openseat >/dev/null 2>&1; then
    ok "a PostgreSQL pod with TLS answers, with the Hub's role, database and schema"
else
    bad "a PostgreSQL pod with TLS answers, with the Hub's role, database and schema" \
        "$(first_line "$(kc -n "$ns_db" get pod pg 2>&1 | tail -n 1; kc -n "$ns_db" logs pg --tail=3 2>&1)")"
    summary
    exit 1
fi

# --- Traefik, for the Hub's namespace only -------------------------------------------
kc create namespace "$ns_ing" >/dev/null 2>&1
kc create namespace "$ns_hub" >/dev/null 2>&1
kc label namespace "$ns_hub" pod-security.kubernetes.io/enforce=restricted --overwrite >/dev/null 2>&1
kc -n "$ns_hub" create secret tls hub-tls --cert="$work/tls/hub.pem" --key="$work/tls/hub.key" >/dev/null 2>&1
cat <<EOF | kc apply -f - >"$work/traefik.out" 2>&1
apiVersion: v1
kind: ServiceAccount
metadata: {name: traefik, namespace: $ns_ing}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata: {name: traefik, namespace: $ns_hub}
rules:
- apiGroups: [""]
  resources: ["services", "endpoints", "secrets"]
  verbs: ["get", "list", "watch"]
- apiGroups: ["discovery.k8s.io"]
  resources: ["endpointslices"]
  verbs: ["get", "list", "watch"]
- apiGroups: ["networking.k8s.io"]
  resources: ["ingresses"]
  verbs: ["get", "list", "watch"]
- apiGroups: ["networking.k8s.io"]
  resources: ["ingresses/status"]
  verbs: ["update"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata: {name: traefik, namespace: $ns_hub}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: Role, name: traefik}
subjects: [{kind: ServiceAccount, name: traefik, namespace: $ns_ing}]
---
apiVersion: v1
kind: Pod
metadata:
  name: traefik
  namespace: $ns_ing
  labels: {app: traefik}
spec:
  serviceAccountName: traefik
  securityContext: {runAsUser: 65532, runAsGroup: 65532, runAsNonRoot: true, seccompProfile: {type: RuntimeDefault}}
  containers:
  - name: traefik
    image: $traefik_image
    imagePullPolicy: IfNotPresent
    args:
    - --entryPoints.websecure.address=:8443
    - --entryPoints.websecure.http.tls=true
    - --providers.kubernetesingress=true
    - --providers.kubernetesingress.namespaces=$ns_hub
    - --providers.kubernetesingress.disableClusterScopeResources=true
    - --ping=true
    - --ping.entryPoint=websecure
    - --log.level=INFO
    - --accesslog=true
    ports: [{containerPort: 8443}]
    securityContext: {allowPrivilegeEscalation: false, readOnlyRootFilesystem: true, capabilities: {drop: ["ALL"]}}
    resources: {requests: {cpu: 50m, memory: 64Mi}, limits: {memory: 256Mi}}
---
apiVersion: v1
kind: Service
metadata: {name: hub, namespace: $ns_ing}
spec:
  selector: {app: traefik}
  ports: [{name: websecure, port: 443, targetPort: 8443}]
EOF
traefik_ready() { [ "$(kc -n "$ns_ing" get pod traefik -o 'jsonpath={.status.phase}' 2>/dev/null)" = Running ]; }
traefik_ip=$(kc -n "$ns_ing" get service hub -o 'jsonpath={.spec.clusterIP}' 2>/dev/null)
if [ -n "$traefik_ip" ] && wait_for 180 traefik_ready; then
    ok "a Traefik of its own runs, for the Hub's namespace ($(kc -n "$ns_ing" get pod traefik -o 'jsonpath={.spec.containers[0].image}' 2>/dev/null))"
else
    bad "a Traefik of its own runs, for the Hub's namespace" \
        "$(first_line "$(cat "$work/traefik.out"; kc -n "$ns_ing" get pod traefik 2>&1 | tail -n 1; kc -n "$ns_ing" logs traefik --tail=3 2>&1)")"
    summary
    exit 1
fi
printf '127.0.0.1 localhost\n%s %s\n' "$traefik_ip" "$hub_host" >"$work/hosts"

# --- The chart, on PostgreSQL, behind Traefik -----------------------------------------
excluded=$( (
    kc get endpointslices -n default -l kubernetes.io/service-name=kubernetes \
        -o 'jsonpath={range .items[*].endpoints[*].addresses[*]}{@}{"\n"}{end}'
    kc get nodes -o 'jsonpath={range .items[*].status.addresses[*]}{.type} {.address}{"\n"}{end}' |
        awk '$1 ~ /IP$/ { print $2 }'
) 2>/dev/null | grep -v : | sort -u | sed 's|$|/32|' | paste -sd, -)
max_instances=${OPENSEAT_TEST_MAX_INSTANCES:-5}
cat >"$work/values.yaml" <<EOF
hub:
  hubHost: "$hub_host"
  image:
    repository: "${hub_image%@*}"
    digest: "${hub_image#*@}"
  trustedProxies: ["$pod_cidr"]
  networkPolicy:
    ingressNamespace: "$ns_ing"
  extraConfig: |
    [database]
    kind = "postgres"
    host = "$pg_host"
    password_file = "$data_dir/$secrets_rel/password"
    tls_ca_file = "$data_dir/$secrets_rel/ca.pem"

    [cluster]
    node_timeout = "25s"
    run_grace = "2m"
    balancer_cookie = "$cookie"
    balancer_cookie_value = "traefik"

    [content]
    mode = "subdomain"
    domain = "$content_domain"

    [defaults.resources]
    cpu = 1
    memory = "256MiB"
    pids = 256
    network = "allow"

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
  maxInstances: $max_instances
  maxMemory: 6GiB
  volumeGroup: $group
  allowedImagePrefixes:
    - "$content_prefix"
network:
  extraExcludedRanges: [$excluded]
storage:
  size: 10Gi
  nfs:
    server: "$nfs_server"
    path: "$volume"
  state:
    size: 1Gi
service:
  traefikStickyCookie: "$cookie"
ingress:
  enabled: true
  hosts: ["$hub_host", "*.$content_domain"]
  tls:
    - hosts: ["$hub_host", "*.$content_domain"]
      secretName: hub-tls
EOF
helm_upgrade() { helm upgrade "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" "$@" 2>&1; }
# The patch the chart has no value for: the Hub trusts the CA of this
# harness by SSL_CERT_FILE (the node's CAs and this one).
patch_env() {
    if [ "$(kc -n "$ns_hub" get "$sts" -o 'jsonpath={.spec.template.spec.containers[0].env[?(@.name=="SSL_CERT_FILE")].value}' 2>/dev/null)" != "$data_dir/$secrets_rel/bundle.pem" ]; then
        kc -n "$ns_hub" patch "$sts" --type=json -p "[{\"op\":\"add\",\"path\":\"/spec/template/spec/containers/0/env/-\",\"value\":{\"name\":\"SSL_CERT_FILE\",\"value\":\"$data_dir/$secrets_rel/bundle.pem\"}}]" >/dev/null 2>&1
    fi
}

installed=no
if out=$(helm install "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" --set hub.initAdmin.enabled=true 2>&1) &&
    kc -n "$ns_hub" wait --for=condition=complete "job/$full-init-admin" --timeout=240s >/dev/null 2>&1; then
    kc -n "$ns_hub" logs "job/$full-init-admin" 2>/dev/null | grep -v ' ' | tail -n 1 >"$work/one-time"
    chmod 600 "$work/one-time"
    ok "helm install on PostgreSQL, and the Job of the first administrator ran"
else
    bad "helm install on PostgreSQL, and the Job of the first administrator ran" \
        "$(first_line "$out $(kc -n "$ns_hub" logs "job/$full-init-admin" --tail=4 2>&1 | grep ' ')")"
    summary
    exit 1
fi
if out=$(helm_upgrade) && patch_env && wait_for 600 current_of "$pod0"; then
    ok "the first replica is ready on PostgreSQL"
else
    bad "the first replica is ready on PostgreSQL" "$(first_line "$out") $(tail_of "$pod0")"
    summary
    exit 1
fi
# The keys, as one secret for both replicas.
mkdir -m 700 "$work/keys"
if kc -n "$ns_hub" exec "$pod0" -- tar -C /var/lib/openseat-state/keys -cf - . 2>/dev/null | tar -C "$work/keys" -xf - 2>/dev/null &&
    [ -z "$(find "$work/keys" -mindepth 1 -type d)" ] &&
    kc -n "$ns_hub" create secret generic "$rel-keys" --from-file="$work/keys" >/dev/null 2>&1; then
    rm -rf "$work/keys"
    old_uid=$(uid_of "$pod0")
    replaced0() { [ "$(uid_of "$pod0")" != "$old_uid" ] && current_of "$pod0"; }
    if out=$(helm_upgrade --set hub.keys.existingSecret="$rel-keys") && patch_env && wait_for 600 replaced0; then
        ok "the first replica reads its keys from a secret, as the second will"
    else
        bad "the first replica reads its keys from a secret, as the second will" "$(first_line "$out") $(tail_of "$pod0")"
        summary
        exit 1
    fi
else
    found=$(find "$work/keys" -mindepth 1 2>&1 | head -n 3 | tr '\n' ' ')
    rm -rf "$work/keys"
    bad "the first replica's keys are copied into a secret" "found: ${found:-nothing}"
    summary
    exit 1
fi
admin_password=$(od -An -N18 -tx1 /dev/urandom | tr -d ' \n')
if out=$(printf '%s\n%s\n' "$(cat "$work/one-time")" "$admin_password" |
    cli login --admin --server "https://$hub_host" --username admin --password-stdin 2>&1); then
    ok "the administrator signs in through Traefik, over TLS"
    installed=yes
else
    bad "the administrator signs in through Traefik, over TLS" "$(first_line "$out" | sed "s/$(cat "$work/one-time")/<password>/g")"
fi
rm -f "$work/one-time"
[ "$installed" = yes ] || { summary; exit 1; }
forward_to "$pod0" "$port0" || info "the forward to $pod0 did not answer"
info "admin nodes: $(first_line "$(cli admin nodes 2>&1)")"

# A space of its own directory: `space_cli DIR ARGS...`.
space_cli() { local d=$1; shift; (cd "$work/$d" && cli "$@"); }
# A job of bash: `make_job NAME SCRIPT EXTRA-TOML` deploys it.
make_job() {
    mkdir -p "$work/$1" && printf '%b' "$2" >"$work/$1/main.sh" &&
        space_cli "$1" init --name "$1" >"$work/$1.init" 2>&1 &&
        printf '%b' "$3" >>"$work/$1/openseat.toml" &&
        space_cli "$1" deploy >"$work/$1.deploy" 2>&1
}
# The runs of a space as JSON lines: id state attempt exit reason retry_of.
runs_of() {
    curl --silent --max-time 20 --cacert "$work/tls/ca.pem" --resolve "$hub_host:443:$traefik_ip" \
        -H "Authorization: Bearer $(api_token)" "https://$hub_host/api/v1/spaces/$1/runs?limit=20" |
        python3 -c 'import json, sys
for r in json.load(sys.stdin).get("items", []):
    print(r.get("id"), r.get("state"), r.get("attempt"), r.get("exit_code"), r.get("reason"), r.get("retry_of"), r.get("message") or "")' 2>/dev/null
}
space_id_of() {
    tcurl "$hub_host" "/api/v1/spaces/$1" -H "Authorization: Bearer $(api_token)" |
        python3 -c 'import json, sys; print(json.load(sys.stdin).get("id", ""))' 2>/dev/null
}
start_run() { # space [port]: asks for a run, prints its id
    local answer
    if [ -n "${2:-}" ]; then
        answer=$(rcurl "$2" "$hub_host" "/api/v1/spaces/$1/runs" -X POST -H "Authorization: Bearer $(api_token)")
    else
        answer=$(tcurl "$hub_host" "/api/v1/spaces/$1/runs" -X POST -H "Authorization: Bearer $(api_token)")
    fi
    python3 -c 'import json, sys; print(json.loads(sys.argv[1]).get("id", ""))' "$answer" 2>/dev/null
}

# --- deadline (6.3-B) ------------------------------------------------------------
if has_stage deadline; then
    tag=$rand
    jt="t$tag" # dies of TERM: 143
    jk="k$tag" # ignores TERM: killed, 137
    jz="z$tag" # exits 0 on TERM: a success
    extra='\n[job]\nretries = 1\nrun_timeout = "20m"\nconcurrency = "allow"\n'
    made=yes
    make_job "$jt" 'echo "start $OPENSEAT_SPACE"\nsleep 1200\n' "$extra" || made=no
    make_job "$jk" 'trap "" TERM\necho "start $OPENSEAT_SPACE"\nwhile :; do sleep 1; done\n' "$extra" || made=no
    make_job "$jz" 'trap "echo stopped-by-term; exit 0" TERM\necho "start $OPENSEAT_SPACE"\nwhile :; do sleep 1; done\n' "$extra" || made=no
    if [ "$made" = yes ]; then
        ok "three bash jobs with retries = 1 are deployed on PostgreSQL"
    else
        bad "three bash jobs with retries = 1 are deployed on PostgreSQL" \
            "$(first_line "$(cat "$work/$jt.init" "$work/$jt.deploy" "$work/$jk.deploy" "$work/$jz.deploy" 2>&1 | grep -m3 -i 'error')")"
    fi
    if [ "$made" = yes ]; then
        declare -A first_run=()
        for j in "$jt" "$jk" "$jz"; do first_run[$j]=$(start_run "$j"); done
        running_all() {
            local j
            for j in "$jt" "$jk" "$jz"; do runs_of "$j" | awk -v id="${first_run[$j]}" '$1 == id && $2 == "running"' | grep -q . || return 1; done
        }
        # The run's record says it has a deadline once an agent
        # acknowledged one: the Hub's log shows the confirmation at most
        # every 20 s (a sixth of run_grace).
        if wait_for 240 running_all; then
            ok "the three runs are running as pods"
        else
            bad "the three runs are running as pods" "$(first_line "$(for j in "$jt" "$jk" "$jz"; do runs_of "$j"; done)")"
        fi
        # The pods are looked up while the Hub can still answer: its API
        # needs the database.
        declare -A pod_of=() ended=()
        for j in "$jt" "$jk" "$jz"; do
            pod_of[$j]=$(kc -n "$ns" get pods -l "openseat.io/kind=run,openseat.io/space=$(space_id_of "$j")" \
                -o 'jsonpath={.items[0].metadata.name}' 2>/dev/null)
        done
        info "the run pods: $(for j in "$jt" "$jk" "$jz"; do printf '%s=%s ' "$j" "${pod_of[$j]}"; done)"
        sleep 45
        frozen_at=$(date +%s)
        if freeze "$ns_db" pg pg db; then
            ok "the database is frozen (its container's cgroup), so the Hub's heartbeats fail"
            info "frozen at $(date -u +%T)"
            # Every run's app container ends within run_grace (2 min) and
            # the stop's 5 s, plus the last confirmation's age (at most
            # 20 s) and some slack for the agent's look every 250 ms.
            app_state() { # pod: exitCode finishedAt
                kc -n "$ns" get pod "$1" -o 'jsonpath={range .status.containerStatuses[?(@.name=="app")]}{.state.terminated.exitCode} {.state.terminated.finishedAt} {.state.terminated.reason}{end}' 2>/dev/null
            }
            all_ended() {
                local j s
                for j in "$jt" "$jk" "$jz"; do
                    s=$(app_state "${pod_of[$j]}")
                    [ -n "${s%% *}" ] || return 1
                done
            }
            if wait_for 260 all_ended; then
                took=$(( $(date +%s) - frozen_at ))
                ok "the agents stopped the three runs with the Hub out of contact, $took s after the freeze"
            else
                bad "the agents stopped the three runs with the Hub out of contact" \
                    "$(for j in "$jt" "$jk" "$jz"; do printf '%s: %s; ' "$j" "$(app_state "${pod_of[$j]}")"; done)"
            fi
            for j in "$jt" "$jk" "$jz"; do ended[$j]=$(app_state "${pod_of[$j]}"); done
            # The marks, on the volume: logs/runs/<instance>/deadline.
            for j in "$jt" "$jk" "$jz"; do
                inst=$(kc -n "$ns" get pod "${pod_of[$j]}" -o 'jsonpath={.metadata.annotations.openseat\.io/instance}' 2>/dev/null)
                mark=$(cat "$volume/logs/runs/$inst/deadline" 2>/dev/null)
                fin=$(printf '%s' "${ended[$j]}" | awk '{ print $2 }')
                fin_s=$(date -d "$fin" +%s 2>/dev/null)
                wall_ms=$(python3 -c 'import json, sys; print(json.loads(sys.argv[1])["wall_ms"])' "$mark" 2>/dev/null)
                if [ -n "$wall_ms" ] && [ -n "$fin_s" ]; then
                    info "$j: exit ${ended[$j]}; mark $mark; finishedAt - mark = $(( fin_s * 1000 - wall_ms )) ms (whole seconds against milliseconds)"
                else
                    info "$j: exit ${ended[$j]}; mark \`$mark\` (instance $inst)"
                fi
                printf '%s %s\n' "$fin_s" "$wall_ms" >"$work/mark-$j"
            done
            code_of() { printf '%s' "${ended[$1]}" | awk '{ print $1 }'; }
            if [ "$(code_of "$jt")" = 143 ]; then
                ok "a run that dies of TERM ends with the real exit code 143"
            else
                bad "a run that dies of TERM ends with the real exit code 143" "${ended[$jt]}"
            fi
            if [ "$(code_of "$jk")" = 137 ]; then
                ok "a run that ignores TERM is killed: the real exit code 137"
            else
                bad "a run that ignores TERM is killed: the real exit code 137" "${ended[$jk]}"
            fi
            if [ "$(code_of "$jz")" = 0 ]; then
                ok "a run that exits 0 on TERM ends with exit code 0"
            else
                bad "a run that exits 0 on TERM ends with exit code 0" "${ended[$jz]}"
            fi
            # Truncation: the kubelet's finishedAt is in whole seconds, the
            # mark in milliseconds; the Hub accepts an end no earlier than
            # the mark less 1 s.
            within=yes
            for j in "$jt" "$jk"; do
                read -r fs wm <"$work/mark-$j"
                { [ -n "$fs" ] && [ -n "$wm" ] && [ $(( fs * 1000 - wm )) -ge -1000 ]; } || within=no
            done
            if [ "$within" = yes ]; then
                ok "the kubelet's finishedAt (whole seconds) is within 1 s before the agent's mark for both stopped runs"
            else
                bad "the kubelet's finishedAt (whole seconds) is within 1 s before the agent's mark for both stopped runs" \
                    "$(cat "$work/mark-$jt" "$work/mark-$jk" | tr '\n' ' ')"
            fi
            thaw db
            info "thawed at $(date -u +%T), $(( $(date +%s) - frozen_at )) s after the freeze"
        else
            bad "the database is frozen (its container's cgroup), so the Hub's heartbeats fail" \
                "the cgroup of the container was not found or is not writable: $(cgroup_of "$ns_db" pg pg)"
        fi
        # What the Hub concludes once the database answers again.
        result_of() { runs_of "$1" | awk -v id="${first_run[$1]}" '$1 == id'; }
        retried() { runs_of "$1" | awk -v id="${first_run[$1]}" '$6 == id' | grep -q .; }
        ended_rec() { result_of "$1" | awk '$2 != "running" && $2 != "queued" && $2 != "starting"' | grep -q .; }
        decided() { ended_rec "$jt" && ended_rec "$jk" && ended_rec "$jz" && retried "$jt" && retried "$jk"; }
        wait_for 600 decided
        for j in "$jt" "$jk" "$jz"; do info "runs of $j: $(first_line "$(runs_of "$j")")"; done
        for j in "$jt" "$jk"; do
            r=$(result_of "$j")
            case "$r" in
            *" deadline"* | *"deadline "*) ok "$j: the run stopped at its deadline is recorded so ($(first_line "$r"))" ;;
            *) bad "$j: the run stopped at its deadline is recorded so" "$(first_line "$r")" ;;
            esac
            if retried "$j"; then
                ok "$j: the run stopped at its deadline is tried again"
            else
                bad "$j: the run stopped at its deadline is tried again" "$(first_line "$(runs_of "$j")")"
            fi
        done
        r=$(result_of "$jz")
        case "$r" in
        *" succeeded "*) ok "a run that exits 0 at its deadline counts as a success" ;;
        *) bad "a run that exits 0 at its deadline counts as a success" "$(first_line "$r")" ;;
        esac
        if retried "$jz"; then
            bad "the successful run is not tried again" "$(first_line "$(runs_of "$jz")")"
        else
            ok "the successful run is not tried again"
        fi
        info "the Hub's log on deadlines: $(first_line "$(log_of "$pod0" | grep -iE 'deadline|heartbeat|database' | tail -n 6 | cut -c1-200)")"
        for j in "$jt" "$jk" "$jz"; do
            for id in $(runs_of "$j" | awk '$2 == "running" || $2 == "queued" { print $1 }'); do
                tcurl "$hub_host" "/api/v1/runs/$id/cancel" -X POST -H "Authorization: Bearer $(api_token)" >/dev/null
            done
            space_cli "$j" delete --yes >/dev/null 2>&1
        done
    fi
fi

# --- replicas (6.3-A) ------------------------------------------------------------
scaled=no
if has_stage replicas; then
    # A second node stays `joining` until an administrator confirms, once
    # for the installation, that its spaces may run on several nodes (C98).
    if out=$(cli admin nodes confirm --yes 2>&1); then
        ok "the administrator confirms that the spaces may run on several nodes"
    else
        bad "the administrator confirms that the spaces may run on several nodes" "$(first_line "$out")"
    fi
    if kc -n "$ns_hub" patch role "$full-own-pod" --type=json \
        -p "[{\"op\":\"add\",\"path\":\"/rules/0/resourceNames/-\",\"value\":\"$pod1\"}]" >/dev/null 2>&1 &&
        kc -n "$ns_hub" scale "$sts" --replicas=2 >/dev/null 2>&1 && wait_for 600 ready_of "$pod1"; then
        scaled=yes
        ok "a second replica joins on the same database (the chart's Role patched to name its pod)"
        forward_to "$pod1" "$port1" || info "the forward to $pod1 did not answer"
    else
        bad "a second replica joins on the same database" "$(tail_of "$pod1")"
    fi
    nodes_out=$(cli admin nodes 2>&1)
    info "admin nodes: $(first_line "$nodes_out")"
    if [ "$(printf '%s\n' "$nodes_out" | grep -cE "^($pod0|$pod1) .*active")" = 2 ]; then
        ok "both replicas are active members"
    else
        bad "both replicas are active members" "$(first_line "$nodes_out")"
    fi
fi

if [ "$scaled" = yes ]; then
    # Capacity across replicas (C37): runs of jobs that sleep, asked of
    # both replicas at once, more than `max_instances`; the pods of
    # content never pass it, and the starts beyond it are refused with
    # node.at_capacity. A space runs at most `runs_per_space` (2) at once
    # across the replicas, so the runs are of several spaces: each is
    # asked three times, of both replicas, and two of each may start.
    cap_jobs=()
    cap_made=yes
    for i in $(seq 1 $(( (max_instances + 3) / 2 + 1 ))); do
        cap_jobs+=("c$i$rand")
        make_job "c$i$rand" 'echo "start $OPENSEAT_SPACE"\nsleep 60\n' '\n[job]\nconcurrency = "allow"\nrun_timeout = "10m"\n' || cap_made=no
    done
    if [ "$cap_made" = yes ]; then
        ok "${#cap_jobs[@]} jobs for the capacity case are deployed"
        : >"$work/counts"
        : >"$work/cap-ids"
        (
            end=$((SECONDS + 150))
            while [ "$SECONDS" -lt "$end" ]; do
                kc -n "$ns" get pods -l 'openseat.io/kind!=check' --no-headers 2>/dev/null |
                    awk '$3 != "Succeeded" && $3 != "Failed" && $3 != "Completed"' | wc -l >>"$work/counts"
                sleep 1
            done
        ) &
        counter=$!
        for jc in "${cap_jobs[@]}"; do
            start_run "$jc" "$port0" >>"$work/cap-ids" &
            start_run "$jc" "$port1" >>"$work/cap-ids" &
            start_run "$jc" "$port1" >>"$work/cap-ids" &
        done
        asked=$((3 * ${#cap_jobs[@]}))
        wait_starts() { [ "$(grep -c . "$work/cap-ids")" -ge "$asked" ]; }
        wait_for 60 wait_starts
        wait "$counter" 2>/dev/null
        most=$(sort -n "$work/counts" | tail -n 1)
        info "pods of content seen at once, at most: $most (max_instances $max_instances); runs asked: $(grep -c . "$work/cap-ids") of $asked, of which two of each space may run at once"
        if [ -n "$most" ] && [ "$most" -le "$max_instances" ] && [ "$most" -ge $((max_instances - 1)) ]; then
            ok "runs asked of both replicas at once never pass max_instances ($most of $max_instances)"
        else
            bad "runs asked of both replicas at once never pass max_instances, and come near it" "$most pods at once, limit $max_instances"
        fi
        : >"$work/cap-runs"
        for jc in "${cap_jobs[@]}"; do runs_of "$jc" >>"$work/cap-runs"; done
        refused=$( (log_of "$pod0"; log_of "$pod1"; cat "$work/cap-runs") | grep -c 'at_capacity')
        info "lines with at_capacity in the replicas' logs and the runs: $refused; run states: $(awk '{ print $2 }' "$work/cap-runs" | sort | uniq -c | tr '\n' ' ')"
        info "a run's line with at_capacity: $(first_line "$( (log_of "$pod0"; log_of "$pod1"; cat "$work/cap-runs") | grep -m1 'at_capacity')")"
        if [ "$refused" -gt 0 ]; then
            ok "a start without room is refused with node.at_capacity"
        else
            bad "a start without room is refused with node.at_capacity" "no line in either replica's log or the runs"
        fi
        for jc in "${cap_jobs[@]}"; do
            for id in $(runs_of "$jc" | awk '$2 == "running" || $2 == "queued" { print $1 }'); do
                tcurl "$hub_host" "/api/v1/runs/$id/cancel" -X POST -H "Authorization: Bearer $(api_token)" >/dev/null
            done
            space_cli "$jc" delete --yes >/dev/null 2>&1
        done
    else
        bad "jobs for the capacity case are deployed" "$(first_line "$(cat "$work"/c*"$rand".deploy 2>/dev/null | grep -i -m3 error)")"
    fi

    # The claims' lock on the shared volume (C71 (2)).
    lock_file="$volume/kubernetes-envs/claims.lock"
    if [ -f "$lock_file" ]; then
        ok "claims.lock is on the shared volume ($(stat -c '%U:%G %a' "$lock_file" 2>/dev/null))"
    else
        info "kubernetes-envs: $(ls -la "$volume/kubernetes-envs" 2>&1 | tail -n +2 | awk '{ print $1, $3, $NF }' | tr '\n' ';')"
        skipped "claims.lock is on the shared volume" "no give back has made it yet"
    fi
fi

# An instance and a run that speak the Hub socket, both started on the
# second replica, which is then killed.
if [ "$scaled" = yes ]; then
    hs="s$rand"
    mkdir "$work/$hs" && cp -r "$repo/crates/openseat-hub/tests/fixtures/hub-socket"/. "$work/$hs/"
    if space_cli "$hs" init --name "$hs" >/dev/null 2>&1 && space_cli "$hs" deploy >"$work/$hs.deploy" 2>&1 &&
        cli settings -s "$hs" --self-access on >/dev/null 2>&1; then
        ok "a space that speaks the Hub socket is deployed, with self-access on"
    else
        bad "a space that speaks the Hub socket is deployed, with self-access on" \
            "$(first_line "$(grep -i error "$work/$hs.deploy" 2>&1 | head -n 3)")"
        info "its deploy: $(first_line "$(grep -E 'environment |Creating|built|launcher|starting' "$work/$hs.deploy" | head -n 8)")"
        info "the environments' directory now: $(find "$volume/envs" -mindepth 1 -maxdepth 2 2>/dev/null | sed "s#^$volume/##" | head -n 12 | tr '\n' ' ')"
        info "pods of content: $(kc -n "$ns" get pods --no-headers -L openseat.io/kind 2>/dev/null | awk '{ print $1 ":" $3 ":" $NF }' | tr '\n' ' ')"
    fi
    hs_token=$(space_cli "$hs" tokens create --label harness --scope read 2>/dev/null | awk '$1 == "token:" { print $2 }')
    own_on() { # port: what /own answers through that replica
        rcurl "$1" "$hs.$content_domain" /own -H "Authorization: Bearer $hs_token"
    }
    field() { python3 -c 'import json, sys
v = json.loads(sys.argv[1])
for k in sys.argv[2].split("."):
    v = v.get(k) if isinstance(v, dict) else None
print("" if v is None else v)' "$1" "$2" 2>/dev/null; }
    own1=
    own_served1() { own1=$(own_on "$port1") && [ "$(field "$own1" body.name)" = "$hs" ]; }
    if [ -n "$hs_token" ] && wait_for 180 own_served1; then
        ok "the instance, asked for at the second replica, gets its space on the Hub socket"
    else
        bad "the instance, asked for at the second replica, gets its space on the Hub socket" "$(first_line "${own1:-no answer}")"
    fi
    hs_pod=$(kc -n "$ns" get pods -l "openseat.io/space=$(space_id_of "$hs")" -o 'jsonpath={.items[0].metadata.name}' 2>/dev/null)
    info "the instance's pod: $hs_pod"
    instance_before=$(rcurl "$port1" "$hs.$content_domain" / -H "Authorization: Bearer $hs_token")
    # The run: bash that asks for its space on its socket every 3 s, and
    # ends by itself after 4 minutes.
    jr="r$rand"
    # shellcheck disable=SC2016 # the run's shell expands it
    ask_py='import http.client, json, os, socket, sys
class C(http.client.HTTPConnection):
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(10); s.connect(os.environ["OPENSEAT_HUB_SOCKET"]); self.sock = s
try:
    c = C("hub", timeout=10); c.request("GET", "/v1/space"); a = c.getresponse(); print("SOCKET", a.status, json.loads(a.read() or b"null").get("name"), flush=True)
except Exception as e:
    print("SOCKET error", type(e).__name__, flush=True)'
    printf '%s\n' "$ask_py" >"$work/ask.py"
    mkdir -p "$work/$jr"
    cp "$work/ask.py" "$work/$jr/ask.py"
    if make_job "$jr" "for i in \$(seq 1 80); do date -u +%T; $python_path ask.py; sleep 3; done\n" '\n[job]\nrun_timeout = "15m"\n' &&
        cli settings -s "$jr" --self-access on >/dev/null 2>&1; then
        ok "a job that asks for its space on the Hub socket every 3 s is deployed"
    else
        bad "a job that asks for its space on the Hub socket every 3 s is deployed" \
            "$(first_line "$(grep -i error "$work/$jr.deploy" 2>&1 | head -n 3)")"
    fi
    run_id=$(start_run "$jr" "$port1")
    run_going() { runs_of "$jr" | awk -v id="$run_id" '$1 == id && $2 == "running"' | grep -q .; }
    # The run's output, a line each: the log is a stream of events whose
    # `data:` carries each line's text.
    run_log() {
        tcurl "$hub_host" "/api/v1/runs/$run_id/log" -H "Authorization: Bearer $(api_token)" |
            python3 -c 'import json, sys
for line in sys.stdin:
    if line.startswith("data:"):
        try:
            text = json.loads(line[5:]).get("text")
        except ValueError:
            continue
        if text is not None:
            print(text.rstrip("\n"))' 2>/dev/null
    }
    if [ -n "$run_id" ] && wait_for 180 run_going; then
        ok "a run asked for at the second replica runs ($run_id)"
    else
        bad "a run asked for at the second replica runs" "$(first_line "$(runs_of "$jr")")"
    fi
    sleep 20
    holder_of() { # what the two replicas' logs say of a run or a space, as counts
        printf '%s=%s %s=%s' "$pod0" "$(log_of "$pod0" | grep -c "$1")" "$pod1" "$(log_of "$pod1" | grep -c "$1")"
    }
    info "lines naming the run before the kill: $(holder_of "$run_id"); naming the space: $(holder_of "$hs")"
    pods_before=$(kc -n "$ns" get pods -l 'openseat.io/kind!=check' -o 'jsonpath={range .items[*]}{.metadata.name} {.metadata.uid}{"\n"}{end}' 2>/dev/null)

    # The kill: the Hub's process is stopped (it handles no TERM), the
    # StatefulSet is scaled to one, so that the pod is deleted and not
    # made again, and the process is killed.
    killed_at=
    hub1_pid=$(pid_of_container "$ns_hub" "$pod1" hub)
    if [ -n "$hub1_pid" ] && kill -STOP "$hub1_pid" 2>/dev/null; then
        kc -n "$ns_hub" scale "$sts" --replicas=1 >/dev/null 2>&1
        sleep 1
        kill -KILL "$hub1_pid" 2>/dev/null
        killed_at=$(date +%s)
        ok "the second replica's Hub is stopped and killed, with no TERM handled, and its pod goes"
        info "killed at $(date -u +%T)"
    else
        bad "the second replica's Hub is stopped and killed, with no TERM handled, and its pod goes" "no process found for $pod1"
    fi
    if [ -n "$killed_at" ]; then
        gone1() { ! kc -n "$ns_hub" get pod "$pod1" >/dev/null 2>&1; }
        wait_for 120 gone1
        cleaned() { log_of "$pod0" | grep -qiE 'clean-up done|instances adopted|took over|moved'; }
        if wait_for 240 cleaned; then
            ok "the first replica cleaned the gone member, $(( $(date +%s) - killed_at )) s after the kill"
        else
            bad "the first replica cleaned the gone member" "$(tail_of "$pod0")"
        fi
        info "the first replica's log after the kill: $(first_line "$(log_of "$pod0" | grep -iE 'gone|clean|adopt|took over|moved|run' | tail -n 8 | cut -c1-220)")"
        own0=
        own_served0() { own0=$(own_on "$port0") && [ "$(field "$own0" body.name)" = "$hs" ]; }
        if wait_for 240 own_served0; then
            ok "the instance's Hub socket answers again, served by the first replica, $(( $(date +%s) - killed_at )) s after the kill"
        else
            bad "the instance's Hub socket answers again, served by the first replica" "$(first_line "${own0:-no answer}")"
        fi
        instance_after=$(rcurl "$port0" "$hs.$content_domain" / -H "Authorization: Bearer $hs_token")
        pods_after=$(kc -n "$ns" get pods -l 'openseat.io/kind!=check' -o 'jsonpath={range .items[*]}{.metadata.name} {.metadata.uid}{"\n"}{end}' 2>/dev/null)
        if [ -n "$hs_pod" ] && printf '%s\n' "$pods_after" | grep -q "^$hs_pod "; then
            ok "the instance's pod is the same pod, taken by the first replica"
        else
            bad "the instance's pod is the same pod, taken by the first replica" "before \`$(first_line "$pods_before")\`, after \`$(first_line "$pods_after")\`"
        fi
        info "the instance before: $(first_line "$instance_before" | cut -c1-120); after: $(first_line "$instance_after" | cut -c1-120)"
        run_done() { runs_of "$jr" | awk -v id="$run_id" '$1 == id && $2 != "running"' | grep -q .; }
        wait_for 420 run_done
        rec=$(runs_of "$jr" | awk -v id="$run_id" '$1 == id')
        case "$rec" in
        *" succeeded "*) ok "the running run was taken over and ended as a success ($(first_line "$rec"))" ;;
        *) bad "the running run was taken over and ended as a success" "$(first_line "$rec")" ;;
        esac
        # The run's log: answers on its socket after the kill, so served
        # by the first replica.
        log=$(run_log)
        after_kill=$(printf '%s\n' "$log" | awk -v k="$(date -u -d "@$((killed_at + 5))" +%T)" '
            /^[0-9][0-9]:[0-9][0-9]:[0-9][0-9]$/ { t = $0; next }
            /^SOCKET/ { if (t > k) { n++; if ($2 == 200) good++ } }
            END { printf "%d %d", n, good }')
        info "the run's log: $(printf '%s\n' "$log" | grep -c '^SOCKET 200') answers 200, $(printf '%s\n' "$log" | grep -c '^SOCKET error') errors; after the kill: ${after_kill% *} asks, ${after_kill#* } answered 200"
        if [ "${after_kill#* }" -gt 0 ] 2>/dev/null; then
            ok "the run's Hub socket is bound again after the take-over (answers after the kill)"
        else
            bad "the run's Hub socket is bound again after the take-over" "$(first_line "$(printf '%s\n' "$log" | tail -n 6)")"
        fi
    fi
fi

# The claims' lock held from the NFS server's side while a give back is
# due: a build (of the `fastapi` fixture, whose environment no other
# space of this script has) takes a build's id while the lock is held,
# since a take needs no lock; its give back at the end waits for the
# lock and is tried again later.
if [ "$scaled" = yes ]; then
    lock_file="$volume/kubernetes-envs/claims.lock"
    claims() { find "$volume/kubernetes-envs" -maxdepth 1 -name 'uid-*' 2>/dev/null; }
    info "claims before the lock case: $(claims | wc -l); lock file: $(stat -c '%U %a' "$lock_file" 2>&1)"
    if [ -f "$lock_file" ]; then
        # A POSIX lock on the server's file system, which the NFS
        # server's locks (an NFS client's flock) meet.
        python3 -c 'import fcntl, sys, time
f = open(sys.argv[1], "r+"); fcntl.lockf(f, fcntl.LOCK_EX); open(sys.argv[2], "w").close(); time.sleep(int(sys.argv[3]))' \
            "$lock_file" "$work/locked" 300 &
        holder=$!
        wait_for 20 test -f "$work/locked"
        held_at=$(date +%s)
        jl="l$rand"
        mkdir "$work/$jl" && cp -r "$repo/crates/openseat-hub/tests/fixtures/fastapi"/. "$work/$jl/"
        (space_cli "$jl" init --name "$jl" >/dev/null 2>&1 &&
            space_cli "$jl" deploy >"$work/$jl.deploy" 2>&1
            echo "$?" >"$work/$jl.status") &
        deployer=$!
        busy() { (log_of "$pod0"; log_of "$pod1") | grep -q "stayed another Hub process's"; }
        most_claims=0
        busy_or_count() {
            local n
            n=$(claims | wc -l)
            [ "$n" -le "$most_claims" ] || most_claims=$n
            busy
        }
        if wait_for 280 busy_or_count; then
            ok "a give back while the lock is held elsewhere waits for it and is tried again later ($(( $(date +%s) - held_at )) s)"
            info "$( (log_of "$pod0"; log_of "$pod1") | grep -m1 "stayed another Hub process's" | cut -c1-240)"
        else
            bad "a give back while the lock is held elsewhere waits for it" \
                "no give back was tried while it was held: claims at most $most_claims, deploy: $(first_line "$(tail -n 3 "$work/$jl.deploy" 2>&1)")"
        fi
        kill "$holder" 2>/dev/null
        wait "$holder" 2>/dev/null
        wait "$deployer" 2>/dev/null
        info "the build's deploy ended with $(cat "$work/$jl.status" 2>/dev/null): $(first_line "$(tail -n 2 "$work/$jl.deploy" 2>&1)")"
        no_claims() { [ -z "$(claims)" ]; }
        if wait_for 300 no_claims; then
            ok "once the lock is let go, the claims are given back"
        else
            bad "once the lock is let go, the claims are given back" "claims left: $(claims | xargs -r -n1 basename | tr '\n' ' ')"
        fi
        space_cli "$jl" delete --yes >/dev/null 2>&1
    else
        skipped "a give back while the lock is held elsewhere waits for it" "no lock file on the shared volume"
    fi
fi

# --- ingress (6.3-C) ---------------------------------------------------------------
if has_stage ingress && [ "$scaled" = yes ]; then
    # Two replicas again, the second a new pod of the same name.
    kc -n "$ns_hub" scale "$sts" --replicas=2 >/dev/null 2>&1
    if wait_for 600 ready_of "$pod1"; then
        forward_to "$pod1" "$port1" || info "the forward to $pod1 did not answer"
        ok "the second replica is back"
    else
        bad "the second replica is back" "$(tail_of "$pod1")"
    fi
    passed_test() { log_of "$1" | grep -q 'reached it: the Hub now sets that cookie'; }
    for p in "$pod0" "$pod1"; do
        if wait_for 120 passed_test "$p"; then
            ok "$p: the test through the ingress at start passes"
        else
            bad "$p: the test through the ingress at start passes" \
                "$(first_line "$(log_of "$p" | grep -iE 'ingress|traefik' | tail -n 2 | cut -c1-300)")"
        fi
    done
    out=$(kc -n "$ns_hub" exec "$pod0" -- openseat-hub check --config /etc/openseat/hub.toml 2>&1)
    info "check, its ingress lines: $(first_line "$(printf '%s\n' "$out" | grep -iE 'ingress' | cut -c1-200)")"
    ip0=$(ip_of "$pod0")
    ip1=$(ip_of "$pod1")
    v0=$(value_of "$ip0")
    v1=$(value_of "$ip1")
    # One request: prints `<node> <the Set-Cookie lines of the cookie>`.
    node_with() {
        tcurl "$hub_host" /.openseat-hub/node -D "$work/h" -o "$work/b" ${1:+-H "Cookie: $cookie=$1"}
        printf '%s %s\n' "$(tr -d '\r\n' <"$work/b")" "$(grep -i "^set-cookie: $cookie=" "$work/h" | tr -d '\r' | sed 's/;.*//' | tr '\n' ' ')"
    }
    first=$(node_with "")
    info "no cookie: $first"
    case "$first" in
    *"$cookie="*) ok "a request with no cookie gets Traefik's cookie" ;;
    *) bad "a request with no cookie gets Traefik's cookie" "$first" ;;
    esac
    none=$(node_with "openseat-no-replica")
    case "$none" in
    *"$cookie="*) ok "a value that names no replica gets a new cookie" ;;
    *) bad "a value that names no replica gets a new cookie" "$none" ;;
    esac
    for pair in "$pod0 $v0" "$pod1 $v1"; do
        set -- $pair
        seen=
        for _ in 1 2 3 4 5; do seen="$seen$(node_with "$2");"; done
        if [ "$(printf '%s' "$seen" | tr ';' '\n' | grep -c "^$1 $")" = 5 ]; then
            ok "the value computed for $1 reaches it 5 times in 5, and Traefik sets no cookie"
        else
            bad "the value computed for $1 reaches it 5 times in 5, and Traefik sets no cookie" "$(first_line "$seen")"
        fi
    done

    # Draining: new browsers move off the draining replica; its own stay.
    # A page request (GET, Accept: text/html) of the Hub-socket space.
    page_with() { # cookie-value: status, location's host, Set-Cookie values in order, then node by the final cookie
        tcurl "$hs.$content_domain" / -D "$work/h" -o /dev/null -H "Accept: text/html" \
            -H "Authorization: Bearer $hs_token" ${1:+-H "Cookie: $cookie=$1"}
        printf '%s|%s\n' "$(head -n 1 "$work/h" | awk '{ print $2 }')" \
            "$(grep -i "^set-cookie:" "$work/h" | tr -d '\r' | sed 's/^[Ss]et-[Cc]ookie: //; s/;.*//' | tr '\n' ' ')"
    }
    if out=$(cli admin nodes drain "$pod1" --deadline 10m --yes 2>&1); then
        ok "the second replica drains ($(first_line "$out" | cut -c1-120))"
        sleep 6
        # The space's instance may be moving off the draining replica (it
        # took the space again when it came back): the requests below are
        # made once the active replica serves it.
        settled() { case "$(page_with "$v0")" in 200*) return 0 ;; *) return 1 ;; esac; }
        if ! wait_for 120 settled; then
            info "the active replica did not serve the space within 120 s: $(page_with "$v0")"
        fi
        moved=0
        kept=0
        orders=()
        statuses=()
        for _ in $(seq 1 12); do
            a=$(page_with "")
            statuses+=("${a%%|*}")
            case "$a" in
            307*)
                moved=$((moved + 1))
                orders+=("$a")
                ;;
            esac
        done
        info "12 page requests with no cookie: $moved answered 307 (statuses: $(printf '%s ' "${statuses[@]}")); their Set-Cookie headers in order: $(printf '%s; ' "${orders[@]}" | cut -c1-600)"
        own_statuses=()
        for _ in 1 2 3 4 5; do
            a=$(page_with "$v1")
            own_statuses+=("${a%%|*}")
            case "$a" in 307*) ;; *) kept=$((kept + 1)) ;; esac
        done
        # A draining replica that holds no instance of the space answers
        # its own browsers 503 (space.at_capacity): kept, not moved.
        info "5 page requests with the draining replica's own value: statuses $(printf '%s ' "${own_statuses[@]}")"
        if [ "$kept" = 5 ]; then
            ok "a browser with the draining replica's own value stays there (5 in 5 not moved)"
        else
            bad "a browser with the draining replica's own value stays there" "$kept in 5 not moved"
        fi
        moved_v1=0
        for _ in 1 2 3 4 5; do
            a=$(page_with "openseat-no-replica")
            case "$a" in 307*) moved_v1=$((moved_v1 + 1)); orders+=("$a") ;; esac
        done
        if [ "$moved" -gt 0 ]; then
            ok "new browsers that Traefik sends to the draining replica are moved by a 307 ($moved of 12)"
            # The order of the two Set-Cookie of Traefik's cookie on a 307:
            # the last one is what the browser keeps.
            last=$(printf '%s\n' "${orders[0]}" | awk -F'|' '{ print $2 }' | tr ' ' '\n' | grep "^$cookie=" | tail -n 1)
            count=$(printf '%s\n' "${orders[0]}" | awk -F'|' '{ print $2 }' | tr ' ' '\n' | grep -c "^$cookie=")
            info "the first 307: $count Set-Cookie of $cookie, the last is \`$last\` (the active replica's value is $v0, the draining one's $v1)"
            if [ "$last" = "$cookie=$v0" ]; then
                ok "on a 307 the browser keeps the active replica's value (the Hub's Set-Cookie comes last or alone)"
            else
                bad "on a 307 the browser keeps the active replica's value" "the last Set-Cookie is \`$last\`, of $count"
            fi
            followed=$(node_with "${last#*=}")
            case "$followed" in
            "$pod0 "*) ok "the moved browser lands on the active replica" ;;
            *) bad "the moved browser lands on the active replica" "$followed" ;;
            esac
        else
            bad "new browsers that Traefik sends to the draining replica are moved by a 307" "none of 12 was answered 307"
        fi
    else
        bad "the second replica drains" "$(first_line "$out")"
    fi
fi

summary
[ "$fail" -eq 0 ]
