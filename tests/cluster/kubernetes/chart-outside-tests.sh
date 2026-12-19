#!/bin/bash
# The chart's content-only install for a Hub outside the cluster (stage 6,
# piece 6.4-F, C92, C93): what `outside.enabled` renders and what it
# refuses to render, one line each:
#
#   PASS <case>
#   FAIL <case>: <what was seen>
#
# and a last line `SUMMARY: <n> passed, <n> failed, <n> skipped`. The exit
# status is 1 when a case failed, 0 otherwise.
#
# It needs `helm` 3.14 or later and nothing else: no cluster, no
# `KUBECONFIG`. `chart-tests.sh` installs the same values on a cluster.
set -u

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
chart="$repo/packaging/kubernetes/openseat-hub"

pass=0
fail=0
ok() { printf 'PASS %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL %s: %s\n' "$1" "$2"; fail=$((fail + 1)); }
first_line() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }

command -v helm >/dev/null 2>&1 || { echo "FAIL setup: helm is not in PATH"; echo "SUMMARY: 0 passed, 1 failed, 0 skipped"; exit 1; }

rel=openseat-outside
ns_hub=openseat
ns_content=openseat-content
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
digest64=$(printf 'b%.0s' $(seq 64))

# The values of a content-only install with the Hub's workload off, as
# chart-tests.sh makes them, and the Hub's addresses.
cat >"$work/values.yaml" <<EOF
hub:
  enabled: false
content:
  agentImage: "registry.example.com/openseat/agent@sha256:$digest64"
  maxInstances: 10
  maxMemory: 64GiB
storage:
  mode: nfs
  nfs:
    server: "192.0.2.10"
    path: /export/openseat
outside:
  enabled: true
  route: direct
  hubAddresses: ["192.0.2.20", "198.51.100.0/28"]
EOF

render() { helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" "$@" 2>&1; }
# The documents of a render that are of a kind, `---` between them.
of_kind() { awk -v want="$1" 'function out() { if (hit) printf "%s---\n", doc; doc = ""; hit = 0 }
    /^---/ { out(); next } { doc = doc $0 "\n" } $0 == "kind: " want { hit = 1 } END { out() }'; }
# The document of a kind with a name.
named() { of_kind "$1" | awk -v want="  name: $2" 'function out() { if (hit) printf "%s---\n", doc; doc = ""; hit = 0 }
    /^---/ { out(); next } { doc = doc $0 "\n" } $0 == want { hit = 1 } END { out() }'; }
kinds() { grep -h '^kind: ' | sort | uniq -c | awk '{ printf "%s*%s ", $3, $1 }'; }

base=$(render)
if [ $? -ne 0 ]; then
    bad "the content-only values render" "$(first_line "$base")"
    echo "SUMMARY: $pass passed, $fail failed, 0 skipped"
    exit 1
fi

# --- What it refuses to render -----------------------------------------------
refused() { # CASE WANT [helm args...]
    local name=$1 want=$2 out
    shift 2
    out=$(render "$@")
    if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F -- "$want"; then
        ok "$name"
    else
        bad "$name" "$(first_line "$out")"
    fi
}
refused "outside.enabled with hub.enabled true is refused" 'outside.enabled needs hub.enabled: false' \
    --set hub.enabled=true --set hub.hubHost=hub.example.com --set hub.image.repository=registry.example.com/openseat/hub \
    --set hub.image.tag=1
refused "outside.enabled without outside.hubAddresses is refused" 'outside.hubAddresses is required' \
    --set 'outside.hubAddresses=null'
refused "outside.enabled with an empty outside.hubAddresses is refused" 'outside.hubAddresses is required' \
    --set-json 'outside.hubAddresses=[]'
# The default route is the relay (6.4-E): with outside.route left unset a render
# asks for the relay's values, and the chart's own default says `relay`.
sed '/^  route: direct$/d' "$work/values.yaml" >"$work/no-route.yaml"
out=$(helm template "$rel" "$chart" -n "$ns_hub" -f "$work/no-route.yaml" 2>&1)
if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F 'outside.installation is required with outside.route: relay'; then
    ok "outside.enabled with no outside.route is the relay and asks for its installation id"
else
    bad "outside.enabled with no outside.route is the relay and asks for its installation id" "$(first_line "$out")"
fi
if [ "$(helm show values "$chart" 2>/dev/null | awk '/^outside:/ { in_o = 1; next } in_o && /^  route:/ { print $2; exit }')" = relay ]; then
    ok "the chart's default outside.route is relay"
else
    bad "the chart's default outside.route is relay" "$(helm show values "$chart" 2>&1 | grep -n '^  route:')"
fi
refused "an unknown outside.route is refused" 'it is direct or relay' --set outside.route=tunnel
# Every address of hub-address-cases.txt, which the CLI's unit test reads too
# (crates/openseat-hub, `kubernetes outside-values`): the same verdict, and
# the same words for the refusal.
cases="$here/hub-address-cases.txt"
if [ ! -r "$cases" ]; then
    bad "the address cases are read" "$cases is missing"
else
    n_cases=0
    while IFS='|' read -r class a; do
        case "$class" in '' | '#'*) continue ;; esac
        n_cases=$((n_cases + 1))
        label="outside.hubAddresses $class: '$a'"
        case "$class" in
        ok)
            if out=$(render --set-json "outside.hubAddresses=[\"$a\"]"); then
                ok "$label"
            else
                bad "$label" "$(first_line "$out")"
            fi
            continue
            ;;
        bad) want='is not an IPv4 or IPv6 address or CIDR' ;;
        whole) want='is the whole address space' ;;
        mapped) want='IPv4-mapped' ;;
        hostbits) want='host bits set' ;;
        *) bad "$label" "unknown class"; continue ;;
        esac
        refused "$label" "$want" --set-json "outside.hubAddresses=[\"$a\"]"
    done <"$cases"
    [ "$n_cases" -gt 30 ] || bad "the address cases are read" "only $n_cases cases"
    # The refusal of a network names its network form.
    refused "outside.hubAddresses with host bits names the network form" 'write the network form 192.0.2.0/24' \
        --set-json 'outside.hubAddresses=["192.0.2.20/24"]'
fi
# Addresses beside the mode off are a mistake, not a silent no-op.
refused "outside.hubAddresses without outside.enabled is refused" 'outside.hubAddresses is set without outside.enabled' \
    --set outside.enabled=false
# Off by default: the same values without it render as before, and the
# other keys of outside mean nothing.
off=$(render --set outside.enabled=false --set-json 'outside.hubAddresses=[]')
inside=$(helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" --set outside.enabled=false --set-json 'outside.hubAddresses=[]' 2>&1)
if [ "$off" = "$inside" ] && ! printf '%s' "$off" | grep -q -F 'hub-outside'; then
    ok "without outside.enabled nothing of the mode is rendered (control)"
else
    bad "without outside.enabled nothing of the mode is rendered (control)" "$(first_line "$off")"
fi

# --- No Hub; its account with the content Role only ------------------------------
got=$(printf '%s' "$base" | kinds)
for hubthing in StatefulSet Job Service Ingress; do
    case " $got" in *" $hubthing*"*) bad "no Hub workload is rendered" "a $hubthing is: $got" ;; esac
done
if ! printf '%s' "$base" | grep -q -E "^  name: $rel-(pods|init-admin|command|config|hub)$" &&
    ! printf '%s' "$base" | grep -q -F 'hub.toml' &&
    [ -z "$(printf '%s' "$base" | named NetworkPolicy "$rel-hub")" ]; then
    ok "no Hub workload, configuration, Job or network rule is rendered"
else
    bad "no Hub workload, configuration, Job or network rule is rendered" "$got"
fi

sa=$(printf '%s' "$base" | of_kind ServiceAccount)
if [ "$(printf '%s' "$sa" | grep -c '^kind: ServiceAccount')" = 1 ] &&
    printf '%s' "$sa" | grep -q -F "  name: $rel-hub-outside" &&
    printf '%s' "$sa" | grep -q -F 'automountServiceAccountToken: false'; then
    ok "one service account, <release>-hub-outside, with no token mounted"
else
    bad "one service account, <release>-hub-outside, with no token mounted" "$(first_line "$sa")"
fi

roles=$(printf '%s' "$base" | of_kind Role | grep '^  name: ' | tr '\n' ' ')
bindings=$(printf '%s' "$base" | of_kind RoleBinding)
if [ "$roles" = "  name: $rel-content " ] &&
    [ "$(printf '%s' "$bindings" | grep -c '^kind: RoleBinding')" = 1 ] &&
    printf '%s' "$bindings" | grep -q -F "name: $rel-hub-outside" &&
    ! printf '%s' "$base" | grep -q -F 'own-pod'; then
    ok "the account has the content Role and no Role on a Hub pod of its own"
else
    bad "the account has the content Role and no Role on a Hub pod of its own" "roles: $roles; $(first_line "$bindings")"
fi

# The content Role is the one of a Hub inside, unchanged: the same render
# with the mode off (and the Hub's workload off) has the same rules.
rules_of() { named Role "$rel-content" | sed -n '/^rules:/,/^---/p'; }
if [ -n "$(printf '%s' "$base" | rules_of)" ] && [ "$(printf '%s' "$base" | rules_of)" = "$(printf '%s' "$inside" | rules_of)" ]; then
    ok "the content Role's rules are the same as a Hub inside has"
else
    bad "the content Role's rules are the same as a Hub inside has" "they differ"
fi
if printf '%s' "$base" | named Namespace openseat-content | grep -q -F "openseat.io/hub-account: \"system:serviceaccount:$ns_hub:$rel-hub-outside\"" &&
    ! printf '%s' "$inside" | grep -q -F 'openseat.io/hub-account'; then
    ok "the content namespace names the Hub's account, as check reads it"
else
    bad "the content namespace names the Hub's account, as check reads it" "$(first_line "$(printf '%s' "$base" | named Namespace openseat-content)")"
fi

# --- The base rule: the agent's port from the Hub's addresses and nothing else ---
bp=$(printf '%s' "$base" | named NetworkPolicy "$rel-base" | sed -n '/^spec:/,$p')
sources=$(printf '%s' "$bp" | grep -E '^ +cidr: ' | sed 's/^ *cidr: //' | tr -d '"' | tr '\n' ' ')
if [ "$sources" = "192.0.2.20/32 198.51.100.0/28 " ] &&
    [ "$(printf '%s' "$bp" | grep -c -E '^    - from:')" = 1 ] &&
    [ "$(printf '%s' "$bp" | grep -c -E 'port: ')" = 1 ] &&
    printf '%s' "$bp" | grep -q -E '^          port: 7443$' &&
    ! printf '%s' "$bp" | grep -q -E 'podSelector: [^{]|namespaceSelector|matchLabels' &&
    printf '%s' "$bp" | grep -q -F 'egress: []' &&
    printf '%s' "$bp" | grep -q -F 'policyTypes: ["Ingress", "Egress"]'; then
    ok "the base rule admits the Hub's addresses on the agent's port by ipBlock, and nothing else"
else
    bad "the base rule admits the Hub's addresses on the agent's port by ipBlock, and nothing else" "sources: $sources; $(first_line "$bp")"
fi
bp_v6=$(render --set-json 'outside.hubAddresses=["192.0.2.20","2001:db8::20"]' | named NetworkPolicy "$rel-base" |
    grep -E '^ +cidr: ' | sed 's/^ *cidr: //' | tr -d '"' | tr '\n' ' ')
if [ "$bp_v6" = "192.0.2.20/32 2001:db8::20/128 " ]; then
    ok "an address without a prefix is a /32 or a /128 in the base rule"
else
    bad "an address without a prefix is a /32 or a /128 in the base rule" "$bp_v6"
fi
bp_port=$(render --set network.agentPort=7555 | named NetworkPolicy "$rel-base" | grep -c -E '^          port: 7555$')
if [ "$bp_port" = 1 ]; then
    ok "the base rule's port follows network.agentPort"
else
    bad "the base rule's port follows network.agentPort" "$bp_port"
fi
# The control: a Hub inside is admitted by its pods' labels, no address.
ip=$(printf '%s' "$inside" | named NetworkPolicy "$rel-base")
if printf '%s' "$ip" | grep -q 'namespaceSelector' && ! printf '%s' "$ip" | grep -q 'ipBlock'; then
    ok "without outside.enabled the base rule admits the Hub's pods and no address (control)"
else
    bad "without outside.enabled the base rule admits the Hub's pods and no address (control)" "$(first_line "$ip")"
fi

# --- The Hub's addresses are out of reach of open pods (C92) -----------------------
open=$(printf '%s' "$base" | named NetworkPolicy "$rel-open")
except4=$(printf '%s' "$open" | grep -F 'except: ' | head -n 1)
if printf '%s' "$except4" | grep -q -F '"192.0.2.20/32"' && printf '%s' "$except4" | grep -q -F '"198.51.100.0/28"' &&
    printf '%s' "$except4" | grep -q -F '"169.254.0.0/16"' && printf '%s' "$except4" | grep -q -F '"192.0.2.10/32"'; then
    ok "open pods may not reach the Hub's addresses, besides the ranges already excluded"
else
    bad "open pods may not reach the Hub's addresses, besides the ranges already excluded" "$(first_line "$except4")"
fi
six=$(render --set network.ipv6=true --set-json 'network.clusterRangesV6=["fd00::/64"]' \
    --set-json 'outside.hubAddresses=["192.0.2.20","2001:db8::20","2001:db8:1::/48"]' | named NetworkPolicy "$rel-open")
v4=$(printf '%s' "$six" | grep -F 'except: ' | sed -n 1p)
v6=$(printf '%s' "$six" | grep -F 'except: ' | sed -n 2p)
if printf '%s' "$v4" | grep -q -F '"192.0.2.20/32"' && ! printf '%s' "$v4" | grep -q -F '2001:db8' &&
    printf '%s' "$v6" | grep -q -F '"2001:db8::20/128"' && printf '%s' "$v6" | grep -q -F '"2001:db8:1::/48"' &&
    ! printf '%s' "$v6" | grep -q -F '192.0.2.20' && printf '%s' "$v6" | grep -q -F '"fd00::/64"'; then
    ok "IPv6 addresses of the Hub are excluded from the IPv6 range of open pods, IPv4 from the IPv4 range"
else
    bad "IPv6 addresses of the Hub are excluded from the IPv6 range of open pods, IPv4 from the IPv4 range" "$(first_line "$v4") | $(first_line "$v6")"
fi
if ! printf '%s' "$inside" | named NetworkPolicy "$rel-open" | grep -q -F '"192.0.2.20/32"'; then
    ok "without outside.enabled the open rule excludes no Hub address (control)"
else
    bad "without outside.enabled the open rule excludes no Hub address (control)" "excluded"
fi

# --- The content volume only --------------------------------------------------------
pv=$(printf '%s' "$base" | of_kind PersistentVolume | grep '^  name: ' | tr '\n' ' ')
pvc=$(printf '%s' "$base" | of_kind PersistentVolumeClaim | grep '^  name: ' | tr '\n' ' ')
cr=$(printf '%s' "$base" | named ClusterRole "$rel-$ns_hub-volumes" | grep -E '^      - "' | tr -d ' \n')
guard=$(printf '%s' "$base" | named ValidatingAdmissionPolicy "$rel-nfs-volumes")
guard_inside=$(printf '%s' "$inside" | named ValidatingAdmissionPolicy "$rel-nfs-volumes")
if [ "$pv" = "  name: $rel-content " ] && [ "$pvc" = "  name: openseat-data " ] && [ "$cr" = "-\"$rel-content\"" ]; then
    ok "the content volume only: one volume and claim are made, and one is granted to the Hub's account"
else
    bad "the content volume only: one volume and claim are made, and one is granted to the Hub's account" "pv:$pv pvc:$pvc cr:$cr"
fi
# A move between the modes (docs/kubernetes.md): the NFS rule admits the
# chart's Hub volume and claim in this mode too, so that the volume made
# on the way inside and the one left terminating on the way outside are
# not refused. It is the same rule as inside, word for word.
if printf '%s' "$guard" | grep -q -F "\"$rel-hub\"" &&
    printf '%s' "$guard" | grep -q -F "claimRef.namespace == '$ns_hub'" &&
    printf '%s' "$guard" | grep -q -F "claimRef.name == '$rel-shared'" &&
    [ -n "$guard_inside" ] && [ "$guard" = "$guard_inside" ]; then
    ok "the NFS rule admits the Hub's volume and claim in this mode too, as inside (a move either way)"
else
    bad "the NFS rule admits the Hub's volume and claim in this mode too, as inside (a move either way)" "$(first_line "$guard")"
fi
inside_pv=$(helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" --set outside.enabled=false --set-json 'outside.hubAddresses=[]' |
    of_kind PersistentVolume | grep -c '^kind: PersistentVolume')
if [ "$inside_pv" = 2 ]; then
    ok "without outside.enabled both volumes are made (control)"
else
    bad "without outside.enabled both volumes are made (control)" "$inside_pv"
fi
ex=$(render --set storage.mode=existing | kinds)
case "$ex " in
*PersistentVolume*) bad "storage.mode existing makes no volume or claim" "$ex" ;;
*) ok "storage.mode existing makes no volume or claim" ;;
esac

# The release's whole render: the kinds, as a record of what a content-only
# install is made of.
want_kinds="ClusterRole*1 ClusterRoleBinding*1 ConfigMap*1 Namespace*1 NetworkPolicy*2 PersistentVolume*1 PersistentVolumeClaim*1 Role*1 RoleBinding*1 ServiceAccount*1 ValidatingAdmissionPolicy*4 ValidatingAdmissionPolicyBinding*4 "
got_kinds=$(printf '%s' "$base" | kinds)
if [ "$got_kinds" = "$want_kinds" ]; then
    ok "a content-only install is made of the content namespace's parts and the Hub's account, no more"
else
    bad "a content-only install is made of the content namespace's parts and the Hub's account, no more" "$got_kinds"
fi

# --- The relay (C87, piece 6.4-E) -------------------------------------------------------
cat >"$work/relay.yaml" <<EOF
outside:
  route: relay
  installation: "inst-0001"
  podRanges: ["10.42.0.0/16"]
  serviceRanges: ["10.43.0.0/16"]
  nodeRanges: ["192.0.2.0/24"]
  relay:
    hubAuthorities: |
      -----BEGIN CERTIFICATE-----
      MIIBexample
      -----END CERTIFICATE-----
EOF
rrender() { helm template "$rel" "$chart" -n "$ns_hub" -f "$work/values.yaml" -f "$work/relay.yaml" "$@" 2>&1; }
rrefused() { # CASE WANT [helm args...]
    local name=$1 want=$2 out
    shift 2
    out=$(rrender "$@")
    if [ $? -ne 0 ] && printf '%s' "$out" | grep -q -F -- "$want"; then
        ok "$name"
    else
        bad "$name" "$(first_line "$out")"
    fi
}
# The words of the relay container's args, in order, one per line.
relay_args_lines() { printf '%s' "$1" | awk '/^          args:/ { on = 1; next } on && /^            - / { sub(/^            - /, ""); gsub(/"/, ""); print; next } on { exit }'; }
relay_args() { relay_args_lines "$1" | tr '\n' ' ' | sed 's/ $//'; }
relay=$(rrender)
if [ $? -ne 0 ]; then
    bad "the relay values render" "$(first_line "$relay")"
else
    ok "the relay values render"
    rrefused "the relay without outside.installation is refused" 'outside.installation is required' --set outside.installation=
    rrefused "the relay without the Hub's authorities is refused" 'outside.relay.hubAuthorities is required' --set outside.relay.hubAuthorities=
    for k in podRanges serviceRanges nodeRanges; do
        rrefused "the relay without outside.$k is refused" "outside.$k is required" --set-json "outside.$k=[]"
        rrefused "the relay with a bad address in outside.$k is refused" "outside.$k: " --set-json "outside.$k=[\"10.0.0.1/8\"]"
    done
    rrefused "the relay with a range of the whole address space says the cluster's range" "name the cluster's own range" --set-json 'outside.podRanges=["0.0.0.0/0"]'
    ! rrender --set-json 'outside.podRanges=["0.0.0.0/0"]' | grep -q -F "Hub's own addresses" && ok "a range error does not speak of the Hub's own addresses"
    five=$(for i in 1 2 3 4 5; do printf -- '-----BEGIN CERTIFICATE-----\\nAA%s\\n-----END CERTIFICATE-----\\n' "$i"; done)
    four=$(for i in 1 2 3 4; do printf -- '-----BEGIN CERTIFICATE-----\\nAA%s\\n-----END CERTIFICATE-----\\n' "$i"; done)
    rrefused "the relay with five authorities is refused" 'more than four certificates' --set-string "outside.relay.hubAuthorities=$five"
    if rrender --set-string "outside.relay.hubAuthorities=$four" >/dev/null; then ok "the relay with four authorities renders"; else bad "the relay with four authorities renders" "refused"; fi
    rrefused "a relay pull secret that is no name is refused" 'outside.relay.imagePullSecrets' --set-json 'outside.relay.imagePullSecrets=["Bad_Name"]'
    ips=$(rrender --set-json 'outside.relay.imagePullSecrets=["regcred","other"]' | of_kind Deployment)
    if printf '%s' "$ips" | grep -q -F 'imagePullSecrets:' && printf '%s' "$ips" | grep -q -F -- '- name: regcred' &&
        printf '%s' "$ips" | grep -q -F -- '- name: other'; then
        ok "the relay's pull secrets reach its pods"
    else
        bad "the relay's pull secrets reach its pods" "$(first_line "$ips")"
    fi
    if ! printf '%s' "$relay" | of_kind Deployment | grep -q -E 'imagePullSecrets|nodeSelector|affinity:'; then
        ok "without pull secrets, selector or affinity the relay's pods carry none"
    else
        bad "without pull secrets, selector or affinity the relay's pods carry none" "present"
    fi
    pin=$(rrender --set 'outside.relay.nodeSelector.kubernetes\.io/hostname=node-1' | of_kind Deployment)
    if printf '%s' "$pin" | grep -q -F 'nodeSelector:' && printf '%s' "$pin" | grep -q -F 'kubernetes.io/hostname: node-1'; then
        ok "the relay's pods can be kept on the node the Hub targets"
    else
        bad "the relay's pods can be kept on the node the Hub targets" "$(first_line "$pin")"
    fi
    aff=$(rrender --set-json 'outside.relay.affinity={"podAntiAffinity":{"preferredDuringSchedulingIgnoredDuringExecution":[]}}' | of_kind Deployment)
    if printf '%s' "$aff" | grep -q -F 'affinity:'; then ok "the relay takes an affinity"; else bad "the relay takes an affinity" "$(first_line "$aff")"; fi
    rrefused "the relay with replicas 0 is refused" 'outside.relay.replicas must be at least 1' --set outside.relay.replicas=0
    rrefused "the relay with a ClusterIP service is refused" 'it is NodePort or LoadBalancer' --set outside.relay.service.type=ClusterIP
    rrefused "the relay on the agent's port is refused" 'network.relayPort is the agent' --set network.relayPort=7443
    refused "relay values with outside.route direct are refused" 'they mean nothing then' --set outside.installation=inst-0001
    refused "relay authorities with outside.route direct are refused" 'they mean nothing then' \
        --set-string 'outside.relay.hubAuthorities=-----BEGIN CERTIFICATE-----'

    want_relay_kinds="ClusterRole*1 ClusterRoleBinding*1 ConfigMap*2 Deployment*1 Namespace*1 NetworkPolicy*3 PersistentVolume*1 PersistentVolumeClaim*1 PodDisruptionBudget*1 Role*1 RoleBinding*1 Service*1 ServiceAccount*2 ValidatingAdmissionPolicy*4 ValidatingAdmissionPolicyBinding*4 "
    got=$(printf '%s' "$relay" | kinds)
    if [ "$got" = "$want_relay_kinds" ]; then
        ok "the relay adds a Deployment, a Service, a budget, a rule, an account and a ConfigMap, nothing of the Hub"
    else
        bad "the relay adds a Deployment, a Service, a budget, a rule, an account and a ConfigMap, nothing of the Hub" "$got"
    fi

    # The base rule admits the relay's pods by label, and no address.
    bp=$(printf '%s' "$relay" | named NetworkPolicy "$rel-base" | sed -n '/^spec:/,$p')
    if printf '%s' "$bp" | grep -q -F 'kubernetes.io/metadata.name: openseat' &&
        printf '%s' "$bp" | grep -q -F 'app.kubernetes.io/component: relay' &&
        ! printf '%s' "$bp" | grep -q -F 'ipBlock' &&
        [ "$(printf '%s' "$bp" | grep -c -E 'port: ')" = 1 ] &&
        printf '%s' "$bp" | grep -q -E '^          port: 7443$' &&
        printf '%s' "$bp" | grep -q -F 'egress: []'; then
        ok "with the relay the base rule admits the relay's pods on the agent's port, not the Hub's addresses"
    else
        bad "with the relay the base rule admits the relay's pods on the agent's port, not the Hub's addresses" "$(first_line "$bp")"
    fi
    # The Hub's addresses stay out of reach of open pods (C92).
    if printf '%s' "$relay" | named NetworkPolicy "$rel-open" | grep -F 'except: ' | head -n 1 | grep -q -F '"192.0.2.20/32"'; then
        ok "with the relay the Hub's addresses are still out of reach of open pods"
    else
        bad "with the relay the Hub's addresses are still out of reach of open pods" "not excluded"
    fi

    rp=$(printf '%s' "$relay" | named NetworkPolicy "$rel-relay" | sed -n '/^spec:/,$p')
    rsources=$(printf '%s' "$rp" | grep -E '^ +cidr: ' | sed 's/^ *cidr: //' | tr -d '"' | tr '\n' ' ')
    if [ "$rsources" = "192.0.2.20/32 198.51.100.0/28 " ] &&
        printf '%s' "$rp" | grep -q -E '^          port: 7444$' &&
        printf '%s' "$rp" | grep -q -E '^          port: 7443$' &&
        printf '%s' "$rp" | grep -q -F 'kubernetes.io/metadata.name: openseat-content' &&
        printf '%s' "$rp" | grep -q -F 'policyTypes: ["Ingress", "Egress"]' &&
        [ "$(printf '%s' "$rp" | grep -c -E '^    - (from|to):')" = 2 ]; then
        ok "the relay's rule: in from the Hub's addresses on the relay's port, out to the content namespace on the agent's port only"
    else
        bad "the relay's rule: in from the Hub's addresses on the relay's port, out to the content namespace on the agent's port only" "$rsources; $(first_line "$rp")"
    fi

    rsa=$(printf '%s' "$relay" | named ServiceAccount "$rel-relay")
    if printf '%s' "$rsa" | grep -q -F 'automountServiceAccountToken: false' &&
        ! printf '%s' "$relay" | of_kind RoleBinding | grep -q -F "$rel-relay" &&
        ! printf '%s' "$relay" | of_kind ClusterRoleBinding | grep -q -F "$rel-relay"; then
        ok "the relay's account has no token and no right"
    else
        bad "the relay's account has no token and no right" "$(first_line "$rsa")"
    fi

    dep=$(printf '%s' "$relay" | of_kind Deployment)
    if printf '%s' "$dep" | grep -q -E '^  replicas: 2$' &&
        printf '%s' "$dep" | grep -q -F 'maxUnavailable: 1' &&
        printf '%s' "$dep" | grep -q -F 'maxSurge: 0' &&
        printf '%s' "$dep" | grep -q -F "image: \"registry.example.com/openseat/agent@sha256:$digest64\"" &&
        printf '%s' "$dep" | grep -q -F -- '- relay' &&
        [ "$(relay_args "$dep")" = 'relay --config-dir /etc/openseat-relay --listen 0.0.0.0:7444 --agent-port 7443' ] &&
        printf '%s' "$dep" | grep -q -F 'readOnlyRootFilesystem: true' &&
        printf '%s' "$dep" | grep -q -F 'allowPrivilegeEscalation: false' &&
        printf '%s' "$dep" | grep -q -F 'runAsNonRoot: true' &&
        printf '%s' "$dep" | grep -q -F 'type: RuntimeDefault' &&
        printf '%s' "$dep" | grep -q -F 'cpu: 100m' && printf '%s' "$dep" | grep -q -F 'memory: 64Mi' &&
        printf '%s' "$dep" | grep -q -F 'automountServiceAccountToken: false' &&
        printf '%s' "$dep" | grep -q -F 'checksum/config:'; then
        ok "the relay runs the agent's image as relay: two replicas, one at a time, restricted, read-only, no token"
    else
        bad "the relay runs the agent's image as relay: two replicas, one at a time, restricted, read-only, no token" "$(first_line "$dep")"
    fi
    # The args the chart renders are the ones the process reads: with the
    # built binary at hand, run it with them (the directory missing, so that
    # it ends at its configuration and not at a listener) and see that it
    # got past its command line: exit 1 (cannot start), never 2 (usage).
    bin=${OPENSEAT_AGENT_BIN:-}
    if [ -z "$bin" ] && [ -n "${CARGO_TARGET_DIR:-}" ] && [ -x "$CARGO_TARGET_DIR/debug/openseat-agent" ]; then
        bin="$CARGO_TARGET_DIR/debug/openseat-agent"
    fi
    if [ -n "$bin" ] && [ -x "$bin" ]; then
        words=()
        while IFS= read -r w; do
            [ "$w" = /etc/openseat-relay ] && w="$work/no-such-relay-config"
            words+=("$w")
        done < <(relay_args_lines "$dep")
        out=$("$bin" "${words[@]}" 2>&1)
        rc=$?
        if [ "$rc" = 1 ] && printf '%s' "$out" | grep -q -F 'cannot start'; then
            ok "the binary reads the args the chart renders"
        else
            bad "the binary reads the args the chart renders" "exit $rc: $(first_line "$out")"
        fi
    else
        echo "SKIP the binary reads the args the chart renders: no OPENSEAT_AGENT_BIN"
    fi
    sum1=$(printf '%s' "$dep" | grep 'checksum/config')
    sum2=$(rrender --set-json 'outside.podRanges=["10.44.0.0/16"]' | of_kind Deployment | grep 'checksum/config')
    if [ -n "$sum1" ] && [ "$sum1" != "$sum2" ]; then
        ok "a change of the relay's ranges starts new relay pods"
    else
        bad "a change of the relay's ranges starts new relay pods" "$sum1 | $sum2"
    fi

    svc=$(printf '%s' "$relay" | of_kind Service)
    if printf '%s' "$svc" | grep -q -F 'type: NodePort' &&
        printf '%s' "$svc" | grep -q -F 'externalTrafficPolicy: Local' &&
        printf '%s' "$svc" | grep -q -E '^      port: 7444$' &&
        printf '%s' "$svc" | grep -q -F 'app.kubernetes.io/component: relay' &&
        ! printf '%s' "$svc" | grep -q -F 'nodePort:'; then
        ok "the relay's Service is a NodePort with externalTrafficPolicy Local"
    else
        bad "the relay's Service is a NodePort with externalTrafficPolicy Local" "$(first_line "$svc")"
    fi
    lb=$(rrender --set outside.relay.service.type=LoadBalancer --set outside.relay.service.nodePort=30444 \
        --set 'outside.relay.service.annotations.example\.com/pool=hub' | of_kind Service)
    if printf '%s' "$lb" | grep -q -F 'type: LoadBalancer' && printf '%s' "$lb" | grep -q -F 'externalTrafficPolicy: Local' &&
        printf '%s' "$lb" | grep -q -F 'example.com/pool: hub' && ! printf '%s' "$lb" | grep -q -F 'nodePort:'; then
        ok "a LoadBalancer relay Service keeps externalTrafficPolicy Local and takes annotations"
    else
        bad "a LoadBalancer relay Service keeps externalTrafficPolicy Local and takes annotations" "$(first_line "$lb")"
    fi
    np=$(rrender --set outside.relay.service.nodePort=30444 | of_kind Service)
    if printf '%s' "$np" | grep -q -E '^      nodePort: 30444$'; then
        ok "a NodePort can be chosen"
    else
        bad "a NodePort can be chosen" "$(first_line "$np")"
    fi

    pdb=$(printf '%s' "$relay" | of_kind PodDisruptionBudget)
    if printf '%s' "$pdb" | grep -q -F 'maxUnavailable: 1' && printf '%s' "$pdb" | grep -q -F 'app.kubernetes.io/component: relay'; then
        ok "the relay's disruption budget lets one replica go"
    else
        bad "the relay's disruption budget lets one replica go" "$(first_line "$pdb")"
    fi

    cm=$(printf '%s' "$relay" | named ConfigMap "$rel-relay")
    if printf '%s' "$cm" | grep -q -F 'installation: "inst-0001"' &&
        printf '%s' "$cm" | grep -q -F 'BEGIN CERTIFICATE' &&
        printf '%s' "$cm" | grep -q -F '10.42.0.0/16' &&
        printf '%s' "$cm" | grep -q -F '10.43.0.0/16' &&
        printf '%s' "$cm" | grep -q -F '192.0.2.0/24'; then
        ok "the relay's ConfigMap holds the installation, the authorities and the three ranges"
    else
        bad "the relay's ConfigMap holds the installation, the authorities and the three ranges" "$(first_line "$cm")"
    fi

    # The Hub's own parts are still absent.
    if [ -z "$(printf '%s' "$relay" | named NetworkPolicy "$rel-hub")" ] && ! printf '%s' "$relay" | grep -q -E '^kind: (StatefulSet|Job|Ingress)$'; then
        ok "the relay install makes no Hub workload"
    else
        bad "the relay install makes no Hub workload" "$(printf '%s' "$relay" | kinds)"
    fi
fi

# --- The fence at the API (6.4-J, C96 (3)) ------------------------------------------
# Off by default: no policy, no floor, no right to patch a pod.
if ! printf '%s' "$base" | grep -q -F 'epoch' && ! printf '%s' "$base" | grep -q -E '"patch"'; then
    ok "without epochFence.enabled no fence object, patch right or epoch name is rendered"
else
    bad "without epochFence.enabled no fence object, patch right or epoch name is rendered" "$(printf '%s' "$base" | grep -c epoch)"
fi
fk=(--kube-version 1.33.0)
fence=$(render "${fk[@]}" --set epochFence.enabled=true)
if [ $? -ne 0 ]; then
    bad "epochFence.enabled renders" "$(first_line "$fence")"
else
    ok "epochFence.enabled renders"
    cmf=$(printf '%s' "$fence" | named ConfigMap "$rel-epoch-floor")
    if printf '%s' "$cmf" | grep -q -F "namespace: $ns_content" &&
        printf '%s' "$cmf" | grep -q -F 'floor: "0"' &&
        printf '%s' "$cmf" | grep -q -F 'helm.sh/resource-policy: keep'; then
        ok "the floor is a ConfigMap of the content namespace, 0 at first, kept when the chart goes"
    else
        bad "the floor is a ConfigMap of the content namespace, 0 at first, kept when the chart goes" "$(first_line "$cmf")"
    fi
    pol=$(printf '%s' "$fence" | named ValidatingAdmissionPolicy "$rel-epoch-fence")
    if printf '%s' "$pol" | grep -q -F "request.userInfo.username == 'system:serviceaccount:$ns_hub:$rel-hub-outside'" &&
        printf '%s' "$pol" | grep -q -F 'failurePolicy: Fail' &&
        printf '%s' "$pol" | grep -q -F 'below the openseat epoch floor' &&
        printf '%s' "$pol" | grep -q -F 'carries no valid openseat epoch annotation' &&
        printf '%s' "$pol" | grep -q -F 'holds no floor the policy can read' &&
        ! printf '%s' "$pol" | grep -q -F 'oldEpoch' &&
        ! printf '%s' "$pol" | grep -q -F 'epoch the pod carries' &&
        printf '%s' "$pol" | grep -q -F 'finalizers' &&
        printf '%s' "$pol" | grep -q -F 'ownerReferences' &&
        printf '%s' "$pol" | grep -q -F 'kind: ConfigMap'; then
        ok "the policy judges the Hub's account only, fails closed, has no rule on the epoch a pod carries, and says the words the Hub reads"
    else
        bad "the policy judges the Hub's account only, fails closed, has no rule on the epoch a pod carries, and says the words the Hub reads" "$(first_line "$pol")"
    fi
    bnd=$(printf '%s' "$fence" | named ValidatingAdmissionPolicyBinding "$rel-epoch-fence")
    if printf '%s' "$bnd" | grep -q -F 'parameterNotFoundAction: Deny' &&
        printf '%s' "$bnd" | grep -q -F "name: $rel-epoch-floor" &&
        printf '%s' "$bnd" | grep -q -F "kubernetes.io/metadata.name: $ns_content" &&
        printf '%s' "$bnd" | grep -q -F 'validationActions: ["Deny"]'; then
        ok "the binding denies, binds the content namespace, and denies while the floor is missing"
    else
        bad "the binding denies, binds the content namespace, and denies while the floor is missing" "$(first_line "$bnd")"
    fi
    gd=$(printf '%s' "$fence" | named ValidatingAdmissionPolicy "$rel-epoch-floor-guard")
    gb=$(printf '%s' "$fence" | named ValidatingAdmissionPolicyBinding "$rel-epoch-floor-guard")
    if printf '%s' "$gd" | grep -q -F "request.name == '$rel-epoch-floor'" &&
        printf '%s' "$gd" | grep -q -F "request.userInfo.username == 'system:serviceaccount:$ns_hub:$rel-hub-outside'" &&
        printf '%s' "$gd" | grep -q -F '>=' && [ -n "$gb" ] &&
        ! printf '%s' "$gd" | grep -q -F 'openseat epoch floor'; then
        ok "the floor's guard lets only the Hub's account change it, and only upward"
    else
        bad "the floor's guard lets only the Hub's account change it, and only upward" "$(first_line "$gd")"
    fi
    role=$(printf '%s' "$fence" | named Role "$rel-content")
    if printf '%s' "$role" | grep -q -E '"patch"' &&
        printf '%s' "$role" | grep -q -F "resourceNames: [\"$rel-epoch-floor\"]" &&
        [ "$(printf '%s' "$role" | grep -c 'configmaps')" = 1 ]; then
        ok "the Role adds patch on pods and get and patch on the one ConfigMap, by its name"
    else
        bad "the Role adds patch on pods and get and patch on the one ConfigMap, by its name" "$(first_line "$role")"
    fi
    fcr=$(printf '%s' "$fence" | named ClusterRole "$rel-$ns_hub-fence")
    if printf '%s' "$fcr" | grep -q -F "$rel-epoch-fence" && printf '%s' "$fcr" | grep -q -E 'verbs: \["get"\]'; then
        ok "a ClusterRole lets the account read the two policies and their bindings, by name"
    else
        bad "a ClusterRole lets the account read the two policies and their bindings, by name" "$(first_line "$fcr")"
    fi
    # The same render with the fence off has the same Role, less the
    # fence's rights: the content Role's other rules did not change.
    if [ "$(printf '%s' "$fence" | named Role "$rel-content" | grep -c 'resources:')" -gt "$(printf '%s' "$base" | named Role "$rel-content" | grep -c 'resources:')" ]; then
        ok "the fence adds rules to the content Role and takes none away"
    else
        bad "the fence adds rules to the content Role and takes none away" "no more rules"
    fi
fi
# Where the objects are rendered without a cluster to ask (GitOps), the
# chart does not make the floor's ConfigMap: it would send 0.
nocm=$(render "${fk[@]}" --set epochFence.enabled=true --set epochFence.createConfigMap=false)
if [ -z "$(printf '%s' "$nocm" | named ConfigMap "$rel-epoch-floor")" ] &&
    [ -n "$(printf '%s' "$nocm" | named ValidatingAdmissionPolicy "$rel-epoch-fence")" ]; then
    ok "epochFence.createConfigMap false renders the policies and not the ConfigMap"
else
    bad "epochFence.createConfigMap false renders the policies and not the ConfigMap" "$(first_line "$nocm")"
fi
named_map=$(render "${fk[@]}" --set epochFence.enabled=true --set epochFence.configMapName=my-floor)
if printf '%s' "$named_map" | named ConfigMap my-floor | grep -q -F 'floor: "0"' &&
    printf '%s' "$named_map" | grep -q -F 'resourceNames: ["my-floor"]'; then
    ok "epochFence.configMapName names the floor's ConfigMap, in the objects and the rights"
else
    bad "epochFence.configMapName names the floor's ConfigMap, in the objects and the rights" "$(first_line "$named_map")"
fi
refused "epochFence.configMapName without epochFence.enabled is refused" 'epochFence.configMapName is set without epochFence.enabled' \
    --set epochFence.configMapName=my-floor
# The chart as a whole needs 1.30 (Chart.yaml), which is what the policy's
# parameter needs too: the refusal is the chart's own.
refused "epochFence.enabled on Kubernetes before 1.30 is refused" 'requires kubeVersion' \
    --kube-version 1.29.0 --set epochFence.enabled=true
refused "an epochFence.configMapName that is no name is refused" 'epochFence.configMapName is not a name' \
    "${fk[@]}" --set epochFence.enabled=true --set 'epochFence.configMapName=Bad_Name'

echo "SUMMARY: $pass passed, $fail failed, 0 skipped"
[ "$fail" -eq 0 ]
