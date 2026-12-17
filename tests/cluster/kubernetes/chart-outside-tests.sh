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
refused "outside.route relay is refused until the relay is built" 'outside.route relay is not built yet' \
    --set outside.route=relay
refused "an unknown outside.route is refused" 'only direct is built' --set outside.route=tunnel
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

echo "SUMMARY: $pass passed, $fail failed, 0 skipped"
[ "$fail" -eq 0 ]
