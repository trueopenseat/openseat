{{/* The names and labels of the chart. */}}

{{- define "openseat.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 40 | trimSuffix "-" -}}
{{- end -}}

{{- define "openseat.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 40 | trimSuffix "-" -}}
{{- else -}}
{{- if contains "openseat" .Release.Name -}}
{{- .Release.Name | trunc 40 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-openseat" .Release.Name | trunc 40 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "openseat.selectorLabels" -}}
app.kubernetes.io/name: {{ include "openseat.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: hub
{{- end -}}

{{/* The relay's pods (C87): the base rule of the content namespace admits them. */}}
{{- define "openseat.relayLabels" -}}
app.kubernetes.io/name: {{ include "openseat.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: relay
{{- end -}}

{{- define "openseat.relayMeta" -}}
{{ include "openseat.baseLabels" . }}
app.kubernetes.io/component: relay
{{- end -}}

{{- define "openseat.baseLabels" -}}
app.kubernetes.io/name: {{ include "openseat.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end -}}

{{- define "openseat.labels" -}}
{{ include "openseat.selectorLabels" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end -}}

{{/* The claim of the shared volume in the Hub's namespace. */}}
{{- define "openseat.hubClaim" -}}
{{- default (printf "%s-shared" (include "openseat.fullname" .)) .Values.storage.hubClaim -}}
{{- end -}}

{{/* The persistent volumes the chart makes on the NFS export. */}}
{{- define "openseat.pvContent" -}}{{ printf "%s-content" (include "openseat.fullname" .) }}{{- end -}}
{{- define "openseat.pvHub" -}}{{ printf "%s-hub" (include "openseat.fullname" .) }}{{- end -}}

{{/* The Hub's image: a digest wins over a tag. */}}
{{- define "openseat.hubImage" -}}
{{- if .Values.hub.image.digest -}}
{{- printf "%s@%s" .Values.hub.image.repository .Values.hub.image.digest -}}
{{- else -}}
{{- printf "%s:%s" .Values.hub.image.repository .Values.hub.image.tag -}}
{{- end -}}
{{- end -}}

{{/* The name of the node label of the AppArmor profile (C49). */}}
{{- define "openseat.apparmorLabel" -}}
apparmor.openseat.io/{{ .Values.content.apparmorProfile }}
{{- end -}}

{{/* Refuse a configuration the chart cannot make sense of, naming it. */}}
{{- define "openseat.validate" -}}
{{- $v := .Values -}}
{{- include "openseat.validateEpochFence" . -}}
{{- if eq .Release.Namespace $v.content.namespace -}}
{{- fail "content.namespace must not be the release's namespace: content pods run in a namespace of their own (C28)" -}}
{{- end -}}
{{- if or (lt (int $v.hub.replicas) 1) (gt (int $v.hub.replicas) 1) -}}
{{- fail "hub.replicas must be 1: several replicas come with release 3 (design §7)" -}}
{{- end -}}
{{- if not (regexMatch "^[a-z0-9]([-a-z0-9]*[a-z0-9])?$" $v.content.namespace) -}}
{{- fail "content.namespace is not a name a namespace can have" -}}
{{- end -}}
{{- range $n := list $v.content.volumeClaim (include "openseat.hubClaim" .) -}}
{{- if not (regexMatch "^[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*$" $n) -}}
{{- fail (printf "%q is not a name the cluster accepts for a claim (DNS-1123)" $n) -}}
{{- end -}}
{{- end -}}
{{- if not (regexMatch "^[a-z0-9]([-a-z0-9]*[a-z0-9])?$" $v.content.backendName) -}}
{{- fail "content.backendName is not a DNS-1123 label" -}}
{{- end -}}
{{- range $n := concat $v.content.imagePullSecrets $v.content.allowedRuntimeClasses $v.nfsGuard.allowedVolumes $v.nfsGuard.sharedVolumes -}}
{{- if not (regexMatch "^[a-z0-9]([-a-z0-9.]*[a-z0-9])?$" $n) -}}
{{- fail (printf "%q is not a name the cluster accepts (DNS-1123)" $n) -}}
{{- end -}}
{{- end -}}
{{- range $n := $v.nfsGuard.sharedVolumes -}}
{{- if has $n $v.nfsGuard.allowedVolumes -}}
{{- fail (printf "nfsGuard.sharedVolumes: %q is in nfsGuard.allowedVolumes too, which would admit it by its name alone, whatever claim it is bound to. A volume of the shared volume goes in sharedVolumes only" $n) -}}
{{- end -}}
{{- end -}}
{{- range $n := $v.nfsGuard.allowedOtherServers -}}
{{- if not (regexMatch "^[A-Za-z0-9][A-Za-z0-9.:_-]*$" $n) -}}
{{- fail (printf "nfsGuard.allowedOtherServers: %q is not a server name or address" $n) -}}
{{- end -}}
{{- end -}}
{{- if not (regexMatch "^[a-z0-9][a-z0-9._/:-]*@sha256:[0-9a-f]{64}$" ($v.content.agentImage | toString)) -}}
{{- fail "content.agentImage is required, by digest: <repository>@sha256:<64 hexadecimal digits>, lower-case letters, digits and . _ / : - only (C26)" -}}
{{- end -}}
{{- if not (has $v.content.architecture (list "amd64" "arm64")) -}}
{{- fail "content.architecture must be amd64 or arm64" -}}
{{- end -}}
{{- if lt (int $v.content.maxInstances) 1 -}}
{{- fail "content.maxInstances is required (at least 1): the most instances, builds and runs this backend may have at once (C25)" -}}
{{- end -}}
{{- if not $v.content.maxMemory -}}
{{- fail "content.maxMemory is required, for example \"512GiB\": the most memory, as the sum of the pods' limits (C25)" -}}
{{- end -}}
{{- range $r := list $v.content.spaceUids $v.content.buildUids -}}
{{- if or (ne (len $r) 2) (gt (int (index $r 0)) (int (index $r 1))) (lt (int (index $r 0)) 1000) -}}
{{- fail "content.spaceUids and content.buildUids are each two numbers, first and last, first not above last and at least 1000" -}}
{{- end -}}
{{- end -}}
{{- if not (or (lt (int (index $v.content.spaceUids 1)) (int (index $v.content.buildUids 0))) (lt (int (index $v.content.buildUids 1)) (int (index $v.content.spaceUids 0)))) -}}
{{- fail "content.spaceUids and content.buildUids must not overlap" -}}
{{- end -}}
{{- if lt (int $v.content.volumeGroup) 1 -}}
{{- fail "content.volumeGroup is the group the volume is set up for, at least 1" -}}
{{- end -}}
{{- if $v.content.agentCpuLimit -}}
{{- if not (regexMatch "^([1-9][0-9]*(\\.[0-9]{1,3})?|[1-9][0-9]{3,}m)$" (toString $v.content.agentCpuLimit)) -}}
{{- fail "content.agentCpuLimit must be a Kubernetes quantity of at least one CPU: \"1\", \"2\", \"1.5\" or \"1500m\" (C50)" -}}
{{- end -}}
{{- end -}}
{{- if not (regexMatch "^(runtime-default|[A-Za-z0-9][A-Za-z0-9._-]*)$" $v.content.apparmorProfile) -}}
{{- fail "content.apparmorProfile is runtime-default or the name of a Localhost profile (C49)" -}}
{{- end -}}
{{- range $p := $v.content.allowedImagePrefixes -}}
{{- if not (regexMatch "^[a-z0-9][a-z0-9._/:-]*/$" $p) -}}
{{- fail (printf "content.allowedImagePrefixes: %q must end with / (so that a prefix cannot admit a neighbour) and hold only lower-case letters, digits and . _ / : - (C48)" $p) -}}
{{- end -}}
{{- end -}}
{{- range $e := $v.content.exactImages -}}
{{- if not (regexMatch "^[a-z0-9][a-z0-9._/:-]*@sha256:[0-9a-f]{64}$" $e) -}}
{{- fail (printf "content.exactImages: %q is not <repository>@sha256:<64 hexadecimal digits>" $e) -}}
{{- end -}}
{{- end -}}
{{- if contains "'" $v.content.subPathPattern -}}
{{- fail "content.subPathPattern must hold no single quote" -}}
{{- end -}}
{{- if not (contains "{name}" $v.content.subPathPattern) -}}
{{- fail "content.subPathPattern must hold {name}, which stands for one path component (it was N in an earlier chart)" -}}
{{- end -}}
{{- if not $v.network.excludedRanges -}}
{{- fail "network.excludedRanges must list the ranges open pods must not reach: the cluster's pod, service and node ranges, 169.254.0.0/16, the storage and the database (C14)" -}}
{{- end -}}
{{- if and $v.network.ipv6 (not $v.network.clusterRangesV6) -}}
{{- fail "network.clusterRangesV6 is required with network.ipv6: list the cluster's IPv6 pod, service and node ranges, so that open pods cannot reach them" -}}
{{- end -}}
{{- range $r := concat $v.network.excludedRanges $v.network.extraExcludedRanges -}}
{{- if not (regexMatch "^[0-9]{1,3}(\\.[0-9]{1,3}){3}/[0-9]{1,2}$" $r) -}}
{{- fail (printf "network.excludedRanges: %q is not an IPv4 range in CIDR form (IPv6 ranges go in network.excludedRangesV6)" $r) -}}
{{- end -}}
{{- end -}}
{{- if not (has $v.storage.mode (list "nfs" "existing")) -}}
{{- fail "storage.mode must be nfs or existing" -}}
{{- end -}}
{{- if eq $v.storage.mode "nfs" -}}
{{- if or (not $v.storage.nfs.server) (not $v.storage.nfs.path) -}}
{{- fail "storage.nfs.server and storage.nfs.path are required with storage.mode nfs" -}}
{{- end -}}
{{- end -}}
{{- include "openseat.validateOutside" . -}}
{{- if $v.hub.enabled -}}
{{- if not $v.hub.hubHost -}}
{{- fail "hub.hubHost is required (server.hub_host)" -}}
{{- end -}}
{{- if not $v.hub.image.repository -}}
{{- fail "hub.image.repository is required" -}}
{{- end -}}
{{- if not (or $v.hub.image.digest $v.hub.image.tag) -}}
{{- fail "hub.image.digest or hub.image.tag is required" -}}
{{- end -}}
{{- /* The access of the Hub's own claim (C33 (e), C81): `ReadWriteOncePod`
lets the cluster keep a second Hub pod off the SQLite file, on the same node
too. `ReadWriteOnce` keeps it off only on another node, and the Hub on
SQLite then starts only with `kubernetes.accept_shared_volume_risk = true`:
the chart refuses to render without it, as the Hub would refuse to start. */ -}}
{{- $mode := $v.storage.state.accessMode -}}
{{- if not (has $mode (list "ReadWriteOncePod" "ReadWriteOnce")) -}}
{{- fail "storage.state.accessMode is ReadWriteOncePod (the default) or ReadWriteOnce" -}}
{{- end -}}
{{- /* A StatefulSet's claim template cannot change: an installation made
with another access is told so, by name, rather than by the API's refusal
of the update. `lookup` finds nothing without a cluster. */ -}}
{{- $set := lookup "apps/v1" "StatefulSet" .Release.Namespace (include "openseat.fullname" .) -}}
{{- if $set -}}
{{- range $t := $set.spec.volumeClaimTemplates | default list -}}
{{- if and (eq $t.metadata.name "state") (not (has $mode ($t.spec.accessModes | default list))) -}}
{{- fail (printf "storage.state.accessMode is %s, but the Hub's StatefulSet was made with the access %s, and a StatefulSet's claims cannot change: set storage.state.accessMode to %s (with ReadWriteOnce on SQLite, also `accept_shared_volume_risk = true` in a `[kubernetes]` table of hub.extraConfig), or move the database to a new claim (docs/kubernetes.md, \"The Hub's own volume\")" $mode (join ", " $t.spec.accessModes) (first $t.spec.accessModes)) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- if and (eq $mode "ReadWriteOnce") (not (include "openseat.onPostgres" .)) (not (include "openseat.acceptsSharedVolumeRisk" .)) -}}
{{- fail "storage.state.accessMode ReadWriteOnce lets a second pod on the same node mount the Hub's SQLite file: set `accept_shared_volume_risk = true` in a `[kubernetes]` table of hub.extraConfig to take that risk (docs/kubernetes.md, \"The Hub's own volume\"), or keep ReadWriteOncePod" -}}
{{- end -}}
{{- /* The Hub's namespace must carry the Pod Security level `restricted`,
which a chart cannot set on the namespace it is installed into. `lookup`
returns nothing without a cluster (`helm template`, a client-side dry run)
and for a namespace that does not exist yet (`--create-namespace`): the
check is then passed over. */ -}}
{{- if $v.hub.requireRestrictedNamespace -}}
{{- $ns := lookup "v1" "Namespace" "" .Release.Namespace -}}
{{- if $ns -}}
{{- $level := "" -}}
{{- if $ns.metadata.labels -}}
{{- $level = index $ns.metadata.labels "pod-security.kubernetes.io/enforce" | default "" -}}
{{- end -}}
{{- if ne $level "restricted" -}}
{{- fail (printf "the Hub's namespace %s does not carry the label pod-security.kubernetes.io/enforce=restricted. A chart cannot label the namespace it is installed into: run `kubectl label namespace %s pod-security.kubernetes.io/enforce=restricted`, or set hub.requireRestrictedNamespace to false if the cluster enforces the level by other means" .Release.Namespace .Release.Namespace) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* The body of one table of hub.extraConfig, by its name: the text from
its header to the next table's, or the end. Empty without the table. */}}
{{- define "openseat.extraTable" -}}
{{- $header := printf "(?ms)^[ \\t]*\\[%s\\][ \\t]*(#[^\\n]*)?$.*?(^[ \\t]*\\[|\\z)" (index . 1) -}}
{{- regexFind $header ((index . 0).Values.hub.extraConfig | default "") -}}
{{- end -}}

{{/* "true" where hub.extraConfig accepts the risk of a shared volume. */}}
{{- define "openseat.acceptsSharedVolumeRisk" -}}
{{- if regexMatch "(?m)^[ \\t]*accept_shared_volume_risk[ \\t]*=[ \\t]*true[ \\t]*(#.*)?$" (include "openseat.extraTable" (list . "kubernetes")) -}}true{{- end -}}
{{- end -}}

{{/* "true" where hub.extraConfig puts the database on PostgreSQL: no
SQLite file is on the Hub's own volume then. */}}
{{- define "openseat.onPostgres" -}}
{{- if regexMatch "(?m)^[ \\t]*kind[ \\t]*=[ \\t]*\"postgres\"" (include "openseat.extraTable" (list . "database")) -}}true{{- end -}}
{{- end -}}

{{/* `server.keys_dir`: the copy of a secret's keys, or a directory of the Hub's own volume. */}}
{{- define "openseat.keysDir" -}}
{{- if .Values.hub.keys.existingSecret -}}
/etc/openseat/keys/copy
{{- else -}}
{{- printf "%s/keys" .Values.hub.stateDir -}}
{{- end -}}
{{- end -}}

{{/* The Hub's addresses of a Hub outside the cluster, as CIDRs of one
family: an address without a prefix is a /32 or a /128 (C93). Nothing
without `outside.enabled`. */}}
{{- define "openseat.hubAddressesV4" -}}
{{- $l := list -}}
{{- if .Values.outside.enabled -}}
{{- range $a := .Values.outside.hubAddresses -}}
{{- if not (contains ":" $a) -}}
{{- $l = append $l (ternary $a (printf "%s/32" $a) (contains "/" $a)) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- toJson (uniq $l) -}}
{{- end -}}

{{- define "openseat.hubAddressesV6" -}}
{{- $l := list -}}
{{- if .Values.outside.enabled -}}
{{- range $a := .Values.outside.hubAddresses -}}
{{- if contains ":" $a -}}
{{- $l = append $l (ternary $a (printf "%s/128" $a) (contains "/" $a)) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- toJson (uniq $l) -}}
{{- end -}}

{{/* The Hub's service account: the chart's own for a Hub in the cluster, and
`<fullname>-hub-outside` for a Hub outside it (C93). */}}
{{- define "openseat.hubAccount" -}}
{{- if .Values.outside.enabled -}}
{{- printf "%s-hub-outside" (include "openseat.fullname" .) | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- include "openseat.fullname" . -}}
{{- end -}}
{{- end -}}

{{/* What open pods must not reach (IPv4): the operator's list, the extra
list, the Hub's addresses of a Hub outside, and the NFS server's own address
when it is an address. */}}
{{- define "openseat.excludedV4" -}}
{{- $l := concat .Values.network.excludedRanges .Values.network.extraExcludedRanges (include "openseat.hubAddressesV4" . | fromJsonArray) -}}
{{- if and (eq .Values.storage.mode "nfs") (regexMatch "^[0-9]{1,3}(\\.[0-9]{1,3}){3}$" (toString .Values.storage.nfs.server)) -}}
{{- $l = append $l (printf "%s/32" .Values.storage.nfs.server) -}}
{{- end -}}
{{- toJson (uniq $l) -}}
{{- end -}}

{{/*
Keys from a secret (`hub.keys.existingSecret`). The kubelet mounts a secret
as a directory of mode 3777 under `fsGroup`, whose files are symbolic links
of mode 0440: the Hub trusts no key there (a keys directory that others can
write to, a key file that is a link or that its group can read). An init
container, as the Hub's user, copies the keys into `copy` on an emptyDir in
memory, a directory of mode 0700 with files of mode 0400, which is
`server.keys_dir`. The Hub's container mounts the copy read-only and never
the secret: `rotate-keys` is refused there as it was on the secret's mount,
since keys written into the copy would be lost with the pod.
*/}}
{{- define "openseat.keysInitContainer" -}}
{{- if .Values.hub.keys.existingSecret }}
initContainers:
  - name: keys
    image: {{ include "openseat.hubImage" . | quote }}
    imagePullPolicy: {{ .Values.hub.image.pullPolicy }}
    command:
      - /bin/sh
      - -c
      - |
        set -eu
        umask 077
        # Again after a restart of the pod's sandbox, which keeps the emptyDir.
        rm -rf /etc/openseat/keys/copy
        mkdir /etc/openseat/keys/copy
        for f in /etc/openseat/keys-secret/*; do
          [ -f "$f" ] || continue
          cp "$f" "/etc/openseat/keys/copy/${f##*/}"
          chmod 0400 "/etc/openseat/keys/copy/${f##*/}"
        done
        chmod 0700 /etc/openseat/keys/copy
    resources:
      requests: {cpu: 10m, memory: 16Mi}
      limits: {cpu: 100m, memory: 32Mi}
    securityContext:
      allowPrivilegeEscalation: false
      readOnlyRootFilesystem: true
      capabilities:
        drop: ["ALL"]
    volumeMounts:
      - name: keys-secret
        mountPath: /etc/openseat/keys-secret
        readOnly: true
      - name: keys
        mountPath: /etc/openseat/keys
{{- end }}
{{- end -}}

{{- define "openseat.keysVolumes" -}}
{{- if .Values.hub.keys.existingSecret }}
- name: keys-secret
  secret:
    secretName: {{ .Values.hub.keys.existingSecret }}
    defaultMode: 0440
- name: keys
  emptyDir:
    medium: Memory
    sizeLimit: 1Mi
{{- end }}
{{- end -}}

{{/* What open pods must not reach (IPv6). */}}
{{- define "openseat.excludedV6" -}}
{{- toJson (uniq (concat .Values.network.excludedRangesV6 .Values.network.clusterRangesV6 (include "openseat.hubAddressesV6" . | fromJsonArray))) -}}
{{- end -}}

{{/* The content-only install for a Hub outside the cluster (C93). */}}
{{- define "openseat.validateOutside" -}}
{{- $v := .Values -}}
{{- if $v.outside.enabled -}}
{{- if $v.hub.enabled -}}
{{- fail "outside.enabled needs hub.enabled: false: a Hub outside the cluster has no workload in it, and the chart would otherwise install a second Hub" -}}
{{- end -}}
{{- if not (has (toString $v.outside.route) (list "direct" "relay")) -}}
{{- fail (printf "outside.route is %q: it is direct or relay" (toString $v.outside.route)) -}}
{{- end -}}
{{- if eq (toString $v.outside.route) "relay" -}}
{{- include "openseat.validateRelay" . -}}
{{- else -}}
{{- if or $v.outside.installation $v.outside.podRanges $v.outside.serviceRanges $v.outside.nodeRanges $v.outside.relay.hubAuthorities -}}
{{- fail "outside.installation, outside.podRanges, outside.serviceRanges, outside.nodeRanges and outside.relay.hubAuthorities are set with outside.route: direct: they mean nothing then (there is no relay). Set outside.route: relay, or remove them" -}}
{{- end -}}
{{- end -}}
{{- if not $v.outside.hubAddresses -}}
{{- fail "outside.hubAddresses is required with outside.enabled: the addresses the Hub connects from, as the pods' network sees them (each an address or a CIDR). The agent's port admits them and nothing else, and open pods may not reach them" -}}
{{- end -}}
{{- range $a := $v.outside.hubAddresses -}}
{{- $e := include "openseat.hubAddressError" $a -}}
{{- if $e -}}{{- fail (printf "outside.hubAddresses: %s" $e) -}}{{- end -}}
{{- end -}}
{{- else if $v.outside.hubAddresses -}}
{{- fail "outside.hubAddresses is set without outside.enabled: it means nothing then (the Hub's pods are admitted by their labels). Set outside.enabled: true, or remove it" -}}
{{- end -}}
{{- end -}}

{{/* The sum of what the relay reads, to restart it when it changes. */}}
{{- define "openseat.relayConfigSum" -}}
{{- toJson (list .Values.outside.installation .Values.outside.relay.hubAuthorities .Values.outside.podRanges .Values.outside.serviceRanges .Values.outside.nodeRanges) | sha256sum -}}
{{- end -}}

{{/* What the relay needs (C87): refused here, not by a relay that cannot start. */}}
{{- define "openseat.validateRelay" -}}
{{- $v := .Values -}}
{{- $o := $v.outside -}}
{{- if not (regexMatch "^[A-Za-z0-9._-]{1,64}$" (toString $o.installation)) -}}
{{- fail "outside.installation is required with outside.route: relay, which is the chart's default since piece 6.4-E (outside.route: direct keeps the earlier way): the Hub's installation id (openseat-hub kubernetes outside-values prints it)" -}}
{{- end -}}
{{- if not (contains "-----BEGIN CERTIFICATE-----" (toString $o.relay.hubAuthorities)) -}}
{{- fail "outside.relay.hubAuthorities is required with outside.route: relay: the certificates of the Hub's authorities, in PEM (openseat-hub kubernetes outside-values prints them)" -}}
{{- end -}}
{{- if gt (len (regexFindAll "-----BEGIN CERTIFICATE-----" (toString $o.relay.hubAuthorities) -1)) 4 -}}
{{- fail "outside.relay.hubAuthorities holds more than four certificates: the Hub keeps at most four authorities, and the relay refuses to start with more" -}}
{{- end -}}
{{- range $n := $o.relay.imagePullSecrets -}}
{{- if not (regexMatch "^[a-z0-9]([-a-z0-9.]*[a-z0-9])?$" (toString $n)) -}}
{{- fail (printf "outside.relay.imagePullSecrets: %q is not a name the cluster accepts (DNS-1123)" (toString $n)) -}}
{{- end -}}
{{- end -}}
{{- if lt (int $o.relay.replicas) 1 -}}
{{- fail "outside.relay.replicas must be at least 1 (2 is the default: one may be replaced while the other serves)" -}}
{{- end -}}
{{- if not (has (toString $o.relay.service.type) (list "NodePort" "LoadBalancer")) -}}
{{- fail (printf "outside.relay.service.type is %q: it is NodePort or LoadBalancer" (toString $o.relay.service.type)) -}}
{{- end -}}
{{- if eq (int $v.network.relayPort) (int $v.network.agentPort) -}}
{{- fail "network.relayPort is the agent's port: they must differ" -}}
{{- end -}}
{{- range $k, $l := dict "podRanges" $o.podRanges "serviceRanges" $o.serviceRanges "nodeRanges" $o.nodeRanges -}}
{{- if not $l -}}
{{- fail (printf "outside.%s is required with outside.route: relay: the cluster's ranges (each an address or a CIDR); the relay refuses what it does not know" $k) -}}
{{- end -}}
{{- range $a := $l -}}
{{- $e := include "openseat.hubAddressError" $a | replace "name the Hub's own addresses" "name the cluster's own range" -}}
{{- if $e -}}{{- fail (printf "outside.%s: %s" $k $e) -}}{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* The value of a hexadecimal group of an IPv6 address. */}}
{{- define "openseat.hexval" -}}
{{- $v := 0 -}}
{{- range $c := splitList "" (lower .) -}}
{{- $v = add (mul $v 16) (len (first (splitList $c "0123456789abcdef"))) -}}
{{- end -}}
{{- $v -}}
{{- end -}}

{{/* The eight 16-bit groups of an IPv6 address as a JSON list, or nothing when it is not a valid address (the same forms as the CLI accepts: compressed, and a dotted IPv4 tail). */}}
{{- define "openseat.v6groups" -}}
{{- $addr := . -}}
{{- $ok := regexMatch "^[0-9A-Fa-f:.]+$" $addr -}}
{{- $tail := list -}}
{{- $text := $addr -}}
{{- if and $ok (contains "." $addr) -}}
{{- $last := last (splitList ":" $addr) -}}
{{- if regexMatch "^(0|[1-9][0-9]{0,2})(\\.(0|[1-9][0-9]{0,2})){3}$" $last -}}
{{- $o := splitList "." $last -}}
{{- range $x := $o -}}{{- if gt (int $x) 255 -}}{{- $ok = false -}}{{- end -}}{{- end -}}
{{- $tail = list (add (mul (int (index $o 0)) 256) (int (index $o 1))) (add (mul (int (index $o 2)) 256) (int (index $o 3))) -}}
{{- $text = trimSuffix $last $addr -}}
{{- if and (hasSuffix ":" $text) (not (hasSuffix "::" $text)) -}}{{- $text = trimSuffix ":" $text -}}{{- end -}}
{{- else -}}
{{- $ok = false -}}
{{- end -}}
{{- end -}}
{{- $need := sub 8 (len $tail) -}}
{{- $left := list -}}
{{- $right := list -}}
{{- $gap := false -}}
{{- if $ok -}}
{{- if or (contains ":::" $text) (gt (len (splitList "::" $text)) 2) -}}
{{- $ok = false -}}
{{- else if contains "::" $text -}}
{{- $gap = true -}}
{{- $h := splitList "::" $text -}}
{{- if first $h -}}{{- $left = splitList ":" (first $h) -}}{{- end -}}
{{- if last $h -}}{{- $right = splitList ":" (last $h) -}}{{- end -}}
{{- else -}}
{{- $left = splitList ":" $text -}}
{{- end -}}
{{- end -}}
{{- if $ok -}}
{{- range $g := concat $left $right -}}{{- if not (regexMatch "^[0-9A-Fa-f]{1,4}$" $g) -}}{{- $ok = false -}}{{- end -}}{{- end -}}
{{- if $gap -}}
{{- if ge (add (len $left) (len $right)) $need -}}{{- $ok = false -}}{{- end -}}
{{- else if ne (len $left) $need -}}
{{- $ok = false -}}
{{- end -}}
{{- end -}}
{{- if $ok -}}
{{- $all := list -}}
{{- range $g := $left -}}{{- $all = append $all (int (include "openseat.hexval" $g)) -}}{{- end -}}
{{- if $gap -}}{{- range $i := until (int (sub $need (add (len $left) (len $right)))) -}}{{- $all = append $all 0 -}}{{- end -}}{{- end -}}
{{- range $g := $right -}}{{- $all = append $all (int (include "openseat.hexval" $g)) -}}{{- end -}}
{{- range $t := $tail -}}{{- $all = append $all $t -}}{{- end -}}
{{- toJson $all -}}
{{- end -}}
{{- end -}}

{{/*
One address or CIDR of outside.hubAddresses: nothing when it is good, else
what is wrong with it. The same rules as the CLI's (`kubernetes
outside-values`), which tests/cluster/kubernetes/hub-address-cases.txt holds
both to: no leading zeros; IPv6 in any compressed form but not an
IPv4-mapped address; never the whole address space; no host bits set.
*/}}
{{- define "openseat.hubAddressError" -}}
{{- $a := toString . -}}
{{- $parts := splitList "/" $a -}}
{{- $addr := first $parts -}}
{{- $bad := printf "%q is not an IPv4 or IPv6 address or CIDR (for example 192.0.2.20, 198.51.100.0/28 or 2001:db8::20)" $a -}}
{{- $err := "" -}}
{{- $bits := -1 -}}
{{- if gt (len $parts) 2 -}}
{{- $err = $bad -}}
{{- else if eq (len $parts) 2 -}}
{{- if regexMatch "^(0|[1-9][0-9]{0,2})$" (last $parts) -}}{{- $bits = int (last $parts) -}}{{- else -}}{{- $err = $bad -}}{{- end -}}
{{- end -}}
{{- $v6 := contains ":" $addr -}}
{{- $groups := list -}}
{{- if not $err -}}
{{- if $v6 -}}
{{- $j := include "openseat.v6groups" $addr -}}
{{- if $j -}}{{- $groups = fromJsonArray $j -}}{{- else -}}{{- $err = $bad -}}{{- end -}}
{{- else if regexMatch "^(0|[1-9][0-9]{0,2})(\\.(0|[1-9][0-9]{0,2})){3}$" $addr -}}
{{- $o := splitList "." $addr -}}
{{- range $x := $o -}}{{- if gt (int $x) 255 -}}{{- $err = $bad -}}{{- end -}}{{- end -}}
{{- if not $err -}}
{{- $groups = list (add (mul (int (index $o 0)) 256) (int (index $o 1))) (add (mul (int (index $o 2)) 256) (int (index $o 3))) -}}
{{- end -}}
{{- else -}}
{{- $err = $bad -}}
{{- end -}}
{{- end -}}
{{- $width := 32 -}}
{{- if $v6 -}}{{- $width = 128 -}}{{- end -}}
{{- if and (not $err) (gt $bits $width) -}}{{- $err = $bad -}}{{- end -}}
{{- if and (not $err) $v6 -}}
{{- $zeros := true -}}
{{- range $i := until 5 -}}{{- if ne (int (index $groups $i)) 0 -}}{{- $zeros = false -}}{{- end -}}{{- end -}}
{{- if and $zeros (eq (int (index $groups 5)) 65535) -}}
{{- $err = printf "%q is an IPv4-mapped IPv6 address: name the IPv4 address instead" $a -}}
{{- else if contains "." $addr -}}
{{- $err = $bad -}}
{{- end -}}
{{- end -}}
{{- if and (not $err) (eq $bits 0) -}}
{{- $err = printf "%q is the whole address space: name the Hub's own addresses" $a -}}
{{- end -}}
{{- if and (not $err) (gt $bits 0) -}}
{{- $set := false -}}
{{- $net := list -}}
{{- range $i, $g := $groups -}}
{{- $covered := sub $bits (mul 16 $i) -}}
{{- if lt $covered 0 -}}{{- $covered = 0 -}}{{- end -}}
{{- if gt $covered 16 -}}{{- $covered = 16 -}}{{- end -}}
{{- $block := 1 -}}
{{- range $k := until (int (sub 16 $covered)) -}}{{- $block = mul $block 2 -}}{{- end -}}
{{- if ne (int (mod (int $g) $block)) 0 -}}{{- $set = true -}}{{- end -}}
{{- $net = append $net (sub (int $g) (mod (int $g) $block)) -}}
{{- end -}}
{{- if $set -}}
{{- if $v6 -}}
{{- $err = printf "%q has host bits set: name the network itself, with every bit after the first %d zero" $a $bits -}}
{{- else -}}
{{- $err = printf "%q has host bits set: write the network form %d.%d.%d.%d/%d" $a (div (int (index $net 0)) 256) (mod (int (index $net 0)) 256) (div (int (index $net 1)) 256) (mod (int (index $net 1)) 256) $bits -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- $err -}}
{{- end -}}

{{/* The epoch floor's ConfigMap (stage 6, piece 6.4-J, C96 (3)). */}}
{{- define "openseat.epochFloorName" -}}
{{- default (printf "%s-epoch-floor" (include "openseat.fullname" .)) .Values.epochFence.configMapName -}}
{{- end -}}

{{/* Refuses an epoch fence the chart cannot make. */}}
{{- define "openseat.validateEpochFence" -}}
{{- $f := .Values.epochFence -}}
{{- if $f.enabled -}}
{{- if not (regexMatch "^[a-z0-9]([-a-z0-9.]*[a-z0-9])?$" (include "openseat.epochFloorName" .)) -}}
{{- fail "epochFence.configMapName is not a name a ConfigMap can have (DNS-1123)" -}}
{{- end -}}
{{- if not (semverCompare ">=1.30.0-0" .Capabilities.KubeVersion.Version) -}}
{{- fail "epochFence.enabled needs Kubernetes 1.30 or later: the policy takes the floor as a parameter, which is stable from then" -}}
{{- end -}}
{{- else if $f.configMapName -}}
{{- fail "epochFence.configMapName is set without epochFence.enabled: it means nothing then" -}}
{{- end -}}
{{- end -}}
