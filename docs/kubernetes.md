# The Helm chart for Kubernetes

The chart `openseat-hub` (in `packaging/kubernetes/openseat-hub`) installs
the Hub, and everything the cluster must enforce for the `kubernetes` kind
of backend (stage 6): the content namespace, the admission rules, the
network rules, the Hub's rights, the claims, and the AppArmor profile of
content pods.

**Status.** This is the chart of piece 6.1-E. It was tried on a Kubernetes
1.37 API server and controller manager (the rules, the rights, the policies,
the volumes, the Hub's workload as the API server sees it), and its test
(below) has run on a single-node k3s 1.37.3 cluster with AppArmor: the
admission rules, the profile loaded and the node labelled, a pod under the
profile, no pod on an unlabelled node, and the NFS mount. The `kubernetes`
kind itself starts with its services (below, "What the kind does so
far"); the rest comes in the other pieces of stage 6. Only Kubernetes 1.37 has
been tried; the oldest minor release the chart should serve (1.30, where
`ValidatingAdmissionPolicy` became generally available) has not, and a
second network plug-in has not.

## What the chart installs

| Object | Where | For |
| --- | --- | --- |
| A `StatefulSet` for the Hub, one replica; a headless and an ordinary `Service`; an optional `Ingress` | Hub's namespace (the release's) | The Hub. It runs as a non-root user, with no added rights and a read-only root file system. Its readiness probe reads `/.openseat-hub/serving`. |
| A `ConfigMap` with `hub.toml` | Hub's namespace | The `[server]` and `[node]` tables and the `kubernetes` backend entry, from the chart's values; `hub.extraConfig` goes between them. |
| The Hub's service account, and two `Role`s with their bindings | Both namespaces | The Hub's rights (below). |
| The namespace `content.namespace` | cluster | Content pods. The Pod Security level `restricted` (enforce, audit and warn) and labels against mesh injection (`istio-injection`, `istio.io/dataplane-mode`, `kuma.io/sidecar-injection`, and the annotation `linkerd.io/inject`). |
| Two `ValidatingAdmissionPolicy` objects with their bindings (the rules of content pods; no ephemeral container) | cluster, bound to the content namespace | What a pod in the content namespace may be. |
| Two `ValidatingAdmissionPolicy` objects with their bindings (the rule against NFS) | cluster, bound to every namespace | Precondition 2 of NFS without root squashing: an allow-list over every NFS volume. |
| Two `NetworkPolicy` objects | content namespace | The network rules. |
| A `NetworkPolicy` for the Hub's pods | Hub's namespace | In only from the Hub's replicas and the ingress controller's namespace. |
| Two persistent volumes and two claims on one NFS export (with `storage.mode: nfs`) | cluster, both namespaces | The shared volume. |
| A claim `state` for the Hub's own small block volume (the StatefulSet's `volumeClaimTemplates`) | Hub's namespace | What is not shared. |
| A `ConfigMap` holding the AppArmor profile's text | Hub's namespace | The loading step (below). |

The content namespace and the claims carry `helm.sh/resource-policy: keep`:
`helm uninstall` leaves them (and so the data) in place. It runs no
privileged pod, makes no `ClusterRole` and loads nothing on the nodes. The Hub's keys are not made by the chart: the Hub makes them at its
first start on its own volume, or reads a secret you name
(`hub.keys.existingSecret`).

## Installing

Needs Helm 3.14 or later and a cluster with Kubernetes 1.30 or later, an
enforcing network plug-in, a volume that many pods can mount (NFS 4.2 is
the one that has been tried) and nodes that have loaded the AppArmor
profile (below). Write the values you cannot leave out:

```yaml
hub:
  hubHost: hub.example.com
  image:
    repository: registry.example.com/openseat/hub
    digest: sha256:0000000000000000000000000000000000000000000000000000000000000000
content:
  namespace: openseat-content
  agentImage: registry.example.com/openseat/agent@sha256:0000000000000000000000000000000000000000000000000000000000000000
  maxInstances: 200
  maxMemory: 512GiB
  allowedImagePrefixes:
    - registry.example.com/openseat-content/
network:
  # Add the ranges of your storage and database if they are outside these.
  excludedRanges: [10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16, 127.0.0.0/8]
storage:
  nfs:
    server: 192.0.2.10
    path: /export/openseat
```

```bash
kubectl create namespace openseat
kubectl label namespace openseat pod-security.kubernetes.io/enforce=restricted
helm install openseat ./packaging/kubernetes/openseat-hub \
    --namespace openseat -f values.yaml
```

The release's namespace is the Hub's; the chart makes the content
namespace, with its labels.

**Labelling the Hub's namespace is your step.** A chart cannot label the
namespace it is installed into, so nothing but the two `kubectl` lines above
puts the cluster's `restricted` Pod Security level on the Hub's namespace
(the Hub's pod meets it). To check it, this must print `restricted`:

```bash
kubectl get namespace openseat \
    -o jsonpath='{.metadata.labels.pod-security\.kubernetes\.io/enforce}'
```

The chart checks it too (`hub.requireRestrictedNamespace`, on by default):
`helm install` and `helm upgrade` stop when the Hub's namespace exists
without the label. The check reads the namespace from the cluster, so it is
passed over where there is nothing to read: `helm template`, a client-side
dry run, and a first install with `--create-namespace` (the namespace does
not exist yet when the chart is rendered; the first upgrade then stops
until you label it). Set the value to `false` only where the cluster
enforces the level by other means.

`helm install` stops, and says which value, when one of these
is missing or cannot be right: the agent's image by digest, the capacity
(`content.maxInstances`, `content.maxMemory`), `hub.hubHost` and the Hub's
image, the NFS server and path (or `storage.mode: existing`), more than
one replica (not before release 3), the content namespace being the
release's own.

The values the chart keeps for the Hub's configuration are the design's
own: `content.spaceUids` and `content.buildUids` are the backend entry's
`space_uids` and `build_uids` and the bounds of the admission rule at once,
so they cannot differ. `content.volumeGroup` is the one supplementary group
content pods have. `values.yaml` lists every value with its meaning.

Upgrades go with `helm upgrade`. A changed profile gets a new name
(`openseat-content-2`), and so a new label on the nodes: load it and label
the nodes first, change `content.apparmorProfile` after.

## The images

A cluster needs two images of Open Seat, and the images content runs in,
which are yours.

| Image | The chart's value | What it is |
| --- | --- | --- |
| The Hub | `hub.image` | `packaging/kubernetes/hub/Containerfile`: the Hub, `tini` and the certificate authorities on Ubuntu 24.04, as user 10001. No interpreter |
| The agent | `content.agentImage`, by digest | `packaging/kubernetes/agent/Containerfile`: two static programs on nothing, `/usr/local/bin/openseat-agent` and `/usr/local/bin/openseat-launcher` |
| An application's | A version's image, by digest, under `content.allowedImagePrefixes` | Any image that has what the content needs to run. Nothing of Open Seat |

**What `agentImage` must contain.** The Hub's pod builder starts
`/usr/local/bin/openseat-agent` in two containers of every content pod:
once as `openseat-agent --copy-launcher <shared directory>/openseat-launcher`,
which copies the launcher of the image (`/usr/local/bin/openseat-launcher`)
into the pod's shared, memory-backed directory and ends, and then as the
agent. Both run as the pod's user, which is not root and has no entry in
any account file, with a read-only root file system and no capability; the
image needs no shell and has none. The launcher must be a static program.

**The application's image needs nothing from Open Seat.** Its first process
is the launcher, but the launcher is not in it: it is copied into the pod,
and the application's container starts the copy from the shared directory.
Because the launcher is static it runs in an image of any C library
(Debian, Alpine) and in one with none ("distroless", or built from
nothing).

**One backend, one architecture.** `content.architecture` (`amd64` or
`arm64`) is a node selector on every pod of the backend, and `agentImage`
and every application image must be of that architecture: the launcher of
the agent's image is what the application's container executes first, and
the agent reports the architecture it runs on. An application image of
another architecture is pulled all the same; its command cannot be
executed, and the Hub refuses the image as `backend.image_wrong_platform`.
Name images by the digest of one platform's manifest where you can. The
digest of an index of several platforms is accepted: the Hub records the
image a node reports for the version's first pod and stops any later pod
that reports another (`backend.image_changed`). A cluster with nodes of
both architectures needs a backend entry, and so an agent image, for each.

**What has been tried.** Both images were built with docker for `amd64`.
The agent's image was run as the pod's first container runs it (a user
with no account, no capability, a read-only root file system, a shared
directory writable by the group), and the launcher it copied was started
in an Alpine image, an Ubuntu image and an image with nothing in it. The
Hub's image served its health addresses as user 10001 with a read-only
root file system and no capability. The import was tried against a
containerd without a cluster. Not yet tried: a build with podman, a build
for `arm64`, and the images in a cluster, which is piece 6.1-H's harness.
The checks of the architecture, the Hub's start in its finished image and
the build context from git came after those builds and have not yet been
through one.

### Building them

`packaging/kubernetes/build-images.sh` builds both images with podman, or
with docker where podman is not installed. Everything is compiled inside
the build, so the machine needs neither Rust nor a C compiler. The build
downloads the base images (pinned by digest), the crates `Cargo.lock`
names, and for the Hub's image the packages `tini` and `ca-certificates`.

```bash
packaging/kubernetes/build-images.sh
```

It builds `localhost/openseat-agent:<version>` and
`localhost/openseat-hub:<version>` for this machine's architecture and
prints each image's name and its id on this machine. An image id is not a
digest: it is the digest of the image's configuration, and an image is
pulled by the digest of its manifest. Never write an id after `@`: a pod
that names an image so never finds it. The digest for the chart is the one
your registry answers at a push, or the one `--import-k3s` prints.

What is compiled is what git tracks of `Cargo.toml`, `Cargo.lock`, `crates`
and `xtask`, as those files are in the working tree: a change not yet
committed is built, and a file git does not track is in no layer of the
build. Where git does not answer (an unpacked archive), the two directories
are taken as they are on disk, and the script says so. The options:

*   `--tag <tag>`: another tag than the version of `Cargo.toml`.
*   `--arch amd64` or `--arch arm64`: the other architecture is compiled
    under emulation, which the machine must have set up, and takes long;
    building on a machine of that architecture is the plain way. Not with
    `--import-k3s`, which is for this machine's own k3s.
*   `--prefix registry.example.com/openseat/`: the images' names for a
    registry. The script pushes nothing: push with your tool, and give the
    chart the digest the registry answers.
*   `--only agent` or `--only hub`.
*   `--jobs <n>`: how many compilations run at once.
*   `--ca-file <pem>`: where the network inspects TLS, the certificates the
    compiling stage must trust to download crates. They are in no image.
*   `--import-k3s`: below.

The build checks what it made: it fails if the agent or the launcher is not
static, if the launcher does not run, if the copy the first container
makes differs from the launcher, or if the Hub does not start in its
finished image. It also fails if a program it compiled is not of the
architecture asked for, and the script fails if the finished image is not:
a builder that holds a base image of another architecture under the same
name would otherwise make an image that says one architecture and holds
programs of the other.

### A one-node k3s without a registry

On the node itself, `--import-k3s` also imports both images into the
cluster's containerd (`k3s ctr images import`) and names each there by its
digest, since a pod that names an image by digest finds it only under that
name. It needs root, or `sudo`.

```bash
packaging/kubernetes/build-images.sh --import-k3s
```

Its last lines hold the references for the chart, for instance:

```text
agent: localhost/openseat-agent:0.1.0 (image id sha256:..., not a digest)
agent, in k3s: localhost/openseat-agent@sha256:<digest>
hub: localhost/openseat-hub:0.1.0 (image id sha256:..., not a digest)
hub, in k3s: localhost/openseat-hub@sha256:<digest>
```

The lines `in k3s` are the ones to use:

```yaml
hub:
  image:
    repository: localhost/openseat-hub
    digest: sha256:<digest>
content:
  agentImage: localhost/openseat-agent@sha256:<digest>
```

Both use the pull policy `IfNotPresent`, so the node asks no registry for
an image it has. The digests are the ones the node's containerd holds the
images under, read back from it after the import, and have nothing to do
with the image ids. An
application's image for such a cluster is imported the same way, or pulled
from a registry the node reaches.

## What the cluster enforces in the content namespace

A pod there is refused unless the cluster's `restricted` Pod Security
level admits it (not root, no added capabilities, no gain of privilege, the
default system-call filter, no host namespaces or paths, no `Unconfined`
AppArmor) **and** the chart's policy admits it. The policy has one rule
each, and a refusal names it:

| Rule | Against |
| --- | --- |
| Every container has a user id in `content.spaceUids` or `content.buildUids`; the only supplementary group is `content.volumeGroup` | Running as the Hub's user, or as 0, or in another group |
| Every image is `content.agentImage`, or `<allowed prefix><name>@sha256:<64 hex digits>`, or (with `content.exactImages`) is on the exact list. Each prefix ends with `/` | Any image the cluster can pull |
| The pod sets `automountServiceAccountToken: false` | A service account token |
| Only `emptyDir` volumes and the claim `content.volumeClaim` | Secrets, host paths, config maps, projected tokens |
| Every mount of the claim is one `subPath` matching `content.subPathPattern`, never `subPathExpr` | Mounting the whole volume or a directory beneath one content can write |
| No secret in the environment | Reading secrets by `secretKeyRef` or `secretRef` |
| The AppArmor profile, at pod level, is the configured one; at container level absent or the same; no AppArmor annotation | A workload confined otherwise or not at all |
| `shareProcessNamespace` is not set | The application seeing the agent's processes |
| No `fsGroup`, no `fsGroupChangePolicy` | The kubelet re-grouping every space's files (it did, on a local disk) |
| `hostUsers` is not `false` | Ids that cannot be used, and id-mapped mounts NFS refuses |
| No ephemeral container, as an administrator too (a policy on `pods/ephemeralcontainers`) | A container with the pod's mounts that the Hub did not plan. To look into a pod, use its node |

### The layout of the shared volume

The mount rule admits exactly these sub-paths of the claim, one directory
per mount, where `<name>` is one path component of letters, digits, `.`, `_`
and `-`, not starting with `.` or `-`. This is the contract the Hub's pod
builder follows, derived from §5 of the design and from the Hub's own path
functions (`openseat-types`, `paths.rs`): a test of the builder reads the
chart's default pattern and checks every sub-path the builder can emit
against it, and the builder refuses a plan with a name that is not one
`<name>`. A pod never mounts a
parent that content can write beneath, the whole of a space, a run or a log
directory, or a directory inside an environment's tree:

| Sub-path | What | By |
| --- | --- | --- |
| `bundles/<space>/<bundle>` | An unpacked bundle, read-only | Service and run pods |
| `envs/<key>` or `envs/<key>.<claim>` | An environment's tree: read-only for a service or run, read-write for a build | Every kind |
| `spaces/<space>/data` | The space's data, read-write | Service and run pods |
| `logs/instances/<instance>.log`, `logs/builds/<name>`, `logs/runs/<name>` | A log file or the log directory of one instance, build or run (the agent's container) | Every kind |
| `runs/<run>/work` and `runs/<run>/output` | A run's working copy and the output of one attempt | Run pods |

`envs/<key>` is shared by every space that uses that environment, and it is
mounted read-only everywhere but in the build pod that makes it: the Hub's
comparison of each pod with what it planned enforces that, not admission
(the mount rule does not look at `readOnly`). A run's attempts and marks
live under `runs/<run>/work` and `runs/<run>/output`; no other path under a
run is admitted.

Not admitted: `spaces/<space>`, `runs/<run>`, `logs/instances`, `logs/<kind>`
alone, `envs/<key>/<anything>`, `held/`, `outputs/`, `moving/`, `members/`,
`builds/` and the database. The pattern is `content.subPathPattern`, where
`{name}` stands for one `<name>` (nothing else in the pattern is replaced,
and the chart refuses a pattern without it); an operator changes it only
together with the Hub.

What these rules cannot stop: a pod mounting another space's
sub-directory, because a prefix cannot tell spaces apart. That takes the
right to create pods in the namespace, which only the Hub and the
cluster's administrators have.

**Defence in depth.** The Pod Security level of the namespace already says
not privileged, no host namespaces, no added capabilities and no gain of
privilege; the policy says them again (and the seccomp profile
`RuntimeDefault`, the `procMount`, `runAsGroup` and, from Kubernetes 1.33,
`supplementalGroupsPolicy: Strict` where set), so that they hold if someone
changes the namespace's labels. A pod names no runtime class, except those
of `content.allowedRuntimeClasses` (none by default).

**A RuntimeClass with `overhead` or `scheduling` is not supported** with this
kind. For a pod that names such a class the API server adds `spec.overhead`,
and the class's node selectors and tolerations, to the pod. The Hub compares
every pod the cluster admitted with the pod it sent, field by field (it
keeps what it sent in the instance's row, so a pod made before an upgrade
is compared with what was sent then, and a change of the agent's image, of
`agent_cpu_limit`, of the AppArmor profile or of the base pod definition
applies to pods made from then on), and
none of these is a field the API server sets for every pod: each pod would
read as changed (`backend.pod_mutated`), and the message names
`spec.overhead` and says that the class is the cause. A class you list in
`content.allowedRuntimeClasses` and name in the base pod definition must
have neither part; put node selection and tolerations into the base pod
definition itself, where they are part of what the Hub sends.

**The Hub's rights** are these, and nothing else: in the content namespace,
`create`, `get`, `list`, `watch` and `delete` on pods, `list` on events and
`get` and `list` on network policies; in its own namespace, `get` on its
own pod by name. No secrets, no logs, no exec, no nodes and no
cluster-scoped object.

## The network rules, and what they do not cover

| Applies to | In | Out |
| --- | --- | --- |
| Every pod | Only from pods labelled as the Hub's, in the Hub's namespace, to the agent's port (`network.agentPort`, 7443) | Nothing |
| Pods labelled `openseat.io/network: open` | | The cluster's name service, and every address except `network.excludedRanges` |

The Hub puts the label on every pod: `open` for a space that may reach
outside addresses, and another value for a space with `network = "deny"`,
every build and every check pod. `network.excludedRanges` must cover the
cluster's pod, service and node ranges, the link-local range (cloud
providers serve node credentials at `169.254.169.254`, and they answered
pods in the test), the storage behind the shared volume and the database.
The default is the private and special-use IPv4 ranges: narrow it only for
a reason. `network.extraExcludedRanges` adds to it (your database, your
storage); the NFS server's own address is added as a /32 when it is an
address. A cluster with IPv6 sets `network.ipv6` and must list its own IPv6
pod, service and node ranges in `network.clusterRangesV6`: the chart refuses
to render without them. The IPv6 defaults include NAT64 (`64:ff9b::/96`) and
IPv4-mapped (`::ffff:0:0/96`). NodeLocal DNS answers on `169.254.20.10`,
which the link-local range excludes: open pods ask the name service by the
cluster's service address, which the policy admits, and a cluster whose pods
are configured to use the node-local address needs a second rule of your own
for it.

**What the rules do not cover.** Network policies do not stop the cluster's
nodes, or pods on the host network, from connecting to any port of a content
pod: on the plug-in tried (kube-router), the node's own traffic is let in
whatever a policy says. What protects a pod is therefore not the rule alone:

*   The agent's port answers only a client with a certificate issued by the
    Hub's authority; anything else, a node and a host-network pod included,
    gets nothing.
*   The agent reports every other listening socket that is not on a
    loopback address, and the Hub ends that instance
    (`backend.listener_exposed`).
*   Anything on the host network can reach every port of a content pod:
    restrict who may create such pods on your nodes.

A second plug-in has not been tried. A blocked connection is refused at
once, not timed out, on kube-router; another plug-in may time out.

**The Hub's own policy.** The Hub's pods accept connections only from one
another and, on the Hub's port, from the namespace
`hub.networkPolicy.ingressNamespace` (and the peers of
`hub.networkPolicy.extraFrom`). The default, `kube-system`, is where k3s
runs its Traefik and fits k3s only. With ingress-nginx, or any controller
in a namespace of its own, the value must be changed (`ingress-nginx` for
ingress-nginx's own manifests): otherwise the Hub is unreachable through
the ingress. It fails closed, never open.

## Storage: NFS without root squashing, and its preconditions

The shared volume is one NFS 4.2 export, mounted by the Hub whole and by
content pods in parts, by sub-path. The chart makes two persistent volumes
on it, one for each namespace, with the mount options
`vers=4.2,hard,nosuid,nodev`, and the two claims.

**The export must not squash root for the cluster's nodes.** The kubelet
runs as root and opens each sub-path on the volume before it mounts it;
with root squashed it fails (`failed to prepare subPath`) and no content
pod starts. So the export gives root to the nodes, and refuses every other
client. In `/etc/exports`, with the nodes' addresses (the ones here are
examples) and nothing else:

```
/export/openseat 10.20.0.11(rw,sync,no_subtree_check,no_root_squash) 10.20.0.12(rw,sync,no_subtree_check,no_root_squash)
```

**What that means.** The server then trusts the user ids a client claims
(`AUTH_SYS`). Anything that reaches it from a node's address can act as any
user, root included: the node itself, a pod on the host network, and any
pod whose traffic the node masquerades to its own address, in any
namespace, running an NFS client in user space. Hence three preconditions.
The Hub cannot read the first two and says so each time it checks:

1.  **A firewall drops forwarded traffic to the server.** Traffic that pods
    originate is forwarded by the node; the kubelet's own kernel mounts are
    the node's. On each node, or between the nodes and the server, drop
    what is forwarded to the server, on every port. With nftables, on each
    node (the address is an example):

    ```
    table inet openseat_nfs {
      chain forward {
        type filter hook forward priority -10; policy accept;
        ip daddr 192.0.2.10 drop
      }
    }
    ```

    The same with iptables: `iptables -I FORWARD -d 192.0.2.10 -j DROP`.
    Masquerading happens after the forward hook, so the rule sees the pod's
    own source address. Put it where your node's firewall is kept, so that
    it survives a reboot. Pods on the host network are not forwarded: they
    leave from the node, and whoever may create them on a node can use the
    export.
2.  **The cluster-wide rule against NFS volumes, which the chart installs
    (`nfsGuard`).** It is an allow-list, because a server named in a
    volume cannot be matched: an address has many spellings (decimal,
    hexadecimal, a trailing dot, IPv6 forms) and a name can point anywhere.
    So a pod in any namespace with an inline `nfs` volume, a persistent
    volume of type `nfs`, and an inline or persistent CSI volume of a driver
    in `nfsGuard.csiDrivers` are all refused, except: the chart's two
    volumes and yours of `nfsGuard.sharedVolumes` (matched by name and
    claim), the exact servers in `nfsGuard.allowedOtherServers`, and the
    persistent volumes whose names are in `nfsGuard.allowedVolumes`. A
    dynamic provisioner that makes volumes (their names are not known
    beforehand) is refused: give such storage another way of being
    admitted, or do not run it in this cluster.

    `nfsGuard.csiDrivers` lists only `nfs.csi.k8s.io`. Any other CSI driver
    of the cluster that can mount an arbitrary NFS server must be added to
    it by you: the rule knows a driver only by its name, and a volume of a
    driver that is not listed passes.

    A volume on the shared volume's export is admitted only **bound
    beforehand**: its `claimRef` must name the content namespace's claim
    (`content.volumeClaim`) or the Hub's (`storage.hubClaim`, in the
    release's namespace), when it is made and at every update. Without
    that, a claim in any namespace with `volumeName` set to the volume
    would bind to it and mount the export, and an update could point the
    volume at such a claim. With `storage.mode: existing`, list the names
    of your persistent volumes behind the two claims in
    `nfsGuard.sharedVolumes` and give each its `claimRef`:

    ```yaml
    apiVersion: v1
    kind: PersistentVolume
    metadata:
      name: openseat-content-volume    # listed in nfsGuard.sharedVolumes
    spec:
      claimRef:
        namespace: openseat-content    # content.namespace
        name: openseat-data            # content.volumeClaim
      # capacity, accessModes, mountOptions, nfs ...
    ```

    `nfsGuard.allowedVolumes` admits a volume by its name alone, whatever
    it names and whatever claim binds it. It is for volumes of NFS storage
    on **other** servers only; never list a volume on the shared volume's
    export there (the chart refuses a name that is in both lists).
3.  **The mount options** `nosuid,nodev` beside `vers=4.2,hard`, which the
    chart's volumes carry.

**Where `nosuid,nodev` are set.** They are options of the PersistentVolume:
`storage.nfs.mountOptions` in the chart's values with `storage.mode: nfs`,
and the `mountOptions` of your own volumes with `storage.mode: existing`. A
pod cannot set them: a volume mount in a pod has a sub-path and `readOnly`
and no mount options, so the Hub's pods carry none and the pod the Hub sends
does not show them. What a pod really has is in the agent's report at first
contact, which lists the options of every mount of its pod; the Hub refuses
or warns on that report (a `soft` mount, local locks, another file-system
kind than the Hub's own mount), and shows the options there. So a volume
made without `nosuid,nodev` is seen in the report, not prevented by the pod.

NFS with root squashing is not supported, and a type of volume that has not
been tried is not promised. With `storage.mode: existing` the chart makes no volume or claim; you make the claim `content.volumeClaim` in the content namespace and `storage.hubClaim` (default `<release>-shared`) in the Hub's, and, if they are NFS, name their persistent volumes in `nfsGuard.sharedVolumes` and give each a `claimRef` to its claim (precondition 2 above). On a cluster of one node, k3s's `local-path`
volume was tried, with one claim shared by pods of that node; the chart
makes no such claim (with `storage.mode: existing` you make both claims
yourself), and two `local-path` claims are two separate volumes, so that
the Hub and content would not see the same files. It is for tests of the
admission rules, not for running content.

**The volume's root.** The Hub's pod sets `fsGroup` to the volume's group
with `fsGroupChangePolicy: OnRootMismatch`, because its own block volume
(`state`) is otherwise not writable by a non-root user. On NFS the kubelet
changes no ownership. On a driver that does, `OnRootMismatch` compares only
the root of the volume and recurses only when it differs, so the root of the
shared volume must already be mode `2770`, owned by the volume's group
(`content.volumeGroup`); otherwise the first start of the Hub re-groups and
re-modes every file of every space. Content pods set no `fsGroup` at all.

**The database.** The Hub's block volume is mounted at `hub.stateDir` and is
`[server] state_dir`: `hub.db` is there, and the keys too unless
`hub.keys.existingSecret` names a secret. The shared volume holds no
database.

On the volume itself, files are group-writable by the volume's group
(`content.volumeGroup`): what keeps spaces apart is that a pod has only its
own directories mounted, and that the cluster refuses pods that mount more.
A node that creates a missing directory does so as root, and the Hub deletes
a pod whose directory it did not make.

## The agent's CPU

Each content pod has an agent beside the application. It is given 64 MiB of
memory as request and limit (counted in `max_memory`) and **100 millicores
of CPU as a request only, with no limit**. A limit of 100 m cut the relay's
throughput to a tenth in the measurements (675 requests per second and
about 30 MiB/s, with a p99 of 86 ms, from throttling; with a whole CPU
7,835 requests per second and 127 to 283 MiB/s); the agent's peak memory
was 22 MiB in both. A namespace whose quota demands a CPU limit for every
container needs `content.agentCpuLimit`, at least `1`. A limit range that
adds a limit to the agent is a difference that the Hub reports as
`backend.pod_mutated`, with the field and the text of the annotation
`kubernetes.io/limit-ranger` that the API server put on the pod.

A quota of the content namespace must have room for what each pod asks.
Every container sets requests and limits, so a limit range changes nothing
in it: the application asks for its memory and CPU as request and limit and
for 1 GiB of ephemeral storage (its `/tmp`, on the node's disk); the agent,
and the short first container that copies the launcher, ask for 64 MiB of
memory, 100 millicores of CPU and 64 MiB of ephemeral storage each, and
`content.agentCpuLimit` is the CPU limit of both. A pod that the quota has
no room for fails with `backend.no_capacity`.

## Loading the AppArmor profile on the nodes

Content pods run under the `Localhost` profile `openseat-content-1`, which
the chart carries (`files/apparmor`, and the same text in
`packaging/kubernetes/openseat-content-1.apparmor`). It is containerd's own
default profile with one added rule: the signals that processes of one
container send each other, which the runtime's default refuses on some
distributions (the launcher could not stop its workload, and applications
could not signal their children). The rule for tracing is not widened.

The chart does not load it: a privileged pod on every node is what the
design avoids. **On every node that may run content pods, as a step of
preparing the node:**

```bash
sudo packaging/kubernetes/load-apparmor-profile.sh --node NODE_NAME
```

This runs `apparmor_parser -r` on the profile (version 3.0 or later; the
2.13 of Ubuntu 20.04 and Debian 11 refuses the file, and such a node must
not be labelled), checks that the profile is loaded in enforce mode and
labels the node `apparmor.openseat.io/openseat-content-1=loaded`. The label
needs kubectl to reach the cluster as root: use `sudo -E` (to keep
`KUBECONFIG`) or `--kubeconfig FILE`. By hand
the same is:

```bash
kubectl -n openseat get configmap openseat-apparmor \
    -o jsonpath='{.data.openseat-content-1\.apparmor}' | sudo apparmor_parser -r
kubectl label node NODE_NAME apparmor.openseat.io/openseat-content-1=loaded
```

A loaded profile does not survive a reboot: put the file in
`/etc/apparmor.d/` as well (the `apparmor` service loads that directory at
boot) or run the script again.

The Hub adds the label as a node selector to every pod, so a pod goes only
to a node that has the profile, and **on a node that is not labelled no
content pod is placed**. If a node is labelled and the profile is not
loaded, the kubelet refuses the pod and the instance fails with
`backend.runtime_unavailable`, naming the node. A changed profile gets a new
number in its name, so that a node never holds two texts under one name.

Where AppArmor is not enabled, or where the runtime's default profile lets
processes of one container signal one another, set
`content.apparmorProfile: runtime-default`; the admission rule then admits
`RuntimeDefault` only. `check` tests it either way. The profile
`openseat-content-1` is also what `apparmor_profile` defaults to in the
backend entry; for another name the chart writes the key. The same goes for
`agent_cpu_limit`, a Kubernetes quantity of at least one CPU.

## What the kind does so far

A Hub with an entry of kind `kubernetes` starts, inside the cluster: it
reaches the API as its pod does, with its service account, and refuses to
start anywhere else. This release builds the kind for **services** only,
and has not run it on a real cluster yet: its tests use a stand-in whose
pods are processes of one host.

*   **Instances.** A start writes the instance's row, asks the cluster
    for the pod, compares the pod that was admitted with the one that was
    sent, connects to the agent in it, compares what the agent reports,
    and only then hands over the environment. Stopping tells the agent,
    waits the grace and deletes the pod. The state of an instance is the
    pod's status as the cluster says it, the exit code and a memory kill
    (`OOMKilled`) among it; what the agent says is never taken for an
    exit. Readiness probes and requests go through the agent, and the log
    is read from the volume.
*   **Not yet.** Runs
    are refused; images are listed as not examined; and no protection is
    probed, so every protection is shown as pending (for instances,
    `survives_hub_restart` alone is established, from the rows) and the
    backend meets none of the requirements of its `require` (by default
    `fs_isolation`, `peer_isolation`, `network_policy` and
    `survives_hub_restart`). A protection that is pending does not by
    itself stop a start, so the kind refuses content itself: while its
    protections are not established, a start on a `kubernetes` backend
    is refused with `isolation.protection_missing` and the words "starts
    no content yet", and so is the build of an environment. `openseat-hub check` does not look at a
    `kubernetes` backend yet: it reports the entry as "not examined
    yet", which is no fault of the configuration and does not make
    `check` fail.
*   **An image** is one of `[[images]]`, named by its name or its
    reference. A reference that `[[images]]` does not hold is refused as
    `backend.image_missing`, also one by digest.
*   **Moving a space** to or from a `kubernetes` backend is refused:
    every backend of the kind uses the one shared volume.
*   **Capacity** is the entry's `max_instances` and `max_memory`; the
    Hub counts against them and not against `[limits]`. Each pod counts
    in `max_memory` with its application's memory limit and the agent's
    64 MiB, as the cluster's quota counts it: 100 instances of 512 MiB
    need a `max_memory` of 57600 MiB, not of 51200. A build's pod and a
    maintenance pod count as an instance does, each as one of
    `max_instances` and with its memory and the agent's (`builds.memory`
    and 64 MiB for a build; 128 MiB for a maintenance pod, which is
    more than it takes): a build holds one place for all of its pods,
    which run one after another. A build that finds no room
    is refused with `node.at_capacity`, and so is a removal that needs a
    maintenance pod; the removal is tried again by the housekeeping. A
    pod that was deleted and is still there counts until it is gone.

### A directory the Hub did not make

The Hub makes every directory of the volume before a pod mounts it: as
its own user, with the group of the data directory, mode `2770`. A
sub-directory that is missing would be made by the node, as root, and the
pod would start in it. So before it asks for a pod, the Hub looks at each
directory the pod will mount, on its own mount of the volume: one that is
missing, is not a directory, is reached through a symbolic link, or has
another owner or group is refused as `backend.volume_mismatch`, and no
pod is asked for; so is a directory of another space than the
instance's. The refusal names the directory by its place on the volume;
the Hub's own path of it and the numeric owner are in the Hub's log
only. The agent then
reports the owner, the group and the mode of every directory it has
mounted, and a pod whose report differs is deleted before the environment
is sent, with the same reason. On a volume that shows every file as one
user's the check cannot tell who made a directory; the order (directory
first, pod after) is then the only guard.

The volume's group is the group of the Hub's data directory. Content
pods run with it as their group.

A pod that mounted such a directory all the same (the Hub's check and
the node's making of it can cross) is deleted as above, and the Hub then
removes the directory the node made. One it cannot remove is named in
the Hub's log, and no later pod mounts it: every start refuses it until
the operator has removed it.

### Files and environments

*   **A space's directory** `spaces/<space>/data` is made by the Hub, as
    above, when the space is first deployed. Deleting the space removes
    it: the Hub removes the tree itself. Where it may not, because a
    writer took the group's rights away from a directory (`chmod 700`),
    it starts a **maintenance pod**: the agent's image as that writer's
    user id (`openseat-agent --maintain empty <directory>`), with that
    one directory mounted, the network label `deny`, no secret and an
    empty environment. The pod empties the directory and the Hub removes
    it then. At most four maintenance pods run at once, and one for a
    space; each is recorded and compared with its plan as any pod is,
    and one that a stopped Hub left is deleted by the next
    housekeeping. A user id outside `space_uids` and `build_uids` is
    never run: what such a writer left is the operator's to remove, and
    the deletion says so. Deleting a space ends a build of its
    environment that runs (the deployment fails with
    `deploy.cancelled`) and waits for it; builds of one space run beside
    each other, and nothing else of the space runs beside its deletion.
*   **A pod is gone when the cluster no longer shows it.** A delete that
    the cluster accepted leaves the pod's processes running for a while,
    longer on a node that does not answer. After every delete of a
    build's pod or a maintenance pod the Hub looks the pod up again, by
    name and uid, for up to two minutes. Until a look shows it gone,
    nothing the pod mounts is removed and its user id is given to no
    other pod: the build, or the deletion of the space, ends with
    `deploy.in_progress`, what it left stays noted, and the housekeeping
    (at the start, then every hour) removes it once the pod is gone.
*   **An environment** is built in place, under the name its claim gave
    it (`envs/<key>.<claim>`), by **build pods**: one pod for each
    command of the restore (two for uv, two for renv), in the image the
    environment's key names, as a user id of `build_uids` that no other
    build holds, with the network label `deny` and the package proxy on
    the agent's loopback port. A build pod mounts the environment's tree
    and its own log directory and nothing else: no bundle, no cache
    (only the cache strategy `none` exists), so a content type's own
    build steps are refused on this kind (`plan.tool_unavailable`). The
    Hub writes the lockfile into a scratch directory `.openseat-build`
    inside the tree; the finishing removes it. The time limit is
    `builds.timeout`, counted by the Hub, and the exit of each command
    is read from the cluster; the wait for a pod to start is within it.
    The sizes of a build pod are `builds.memory` and `builds.cpu`.
*   **Finishing.** When the last command has ended, the Hub asks the
    agent of that pod to finish the tree: the scratch is removed and the
    tree is checked by the rules of every environment (no device, no
    set-id file, no link out of the tree, the limits). Then the Hub
    reads the tree itself, without following a link, checks the same and
    compares what it counted with what the agent counted. The result is
    written to the pod's row in the database before the pod is deleted;
    a row that does not take it fails the build. If the agent does not
    answer, the build's pod is deleted and seen gone, and then a
    maintenance pod does the agent's part, as the build's user id; the
    result is then in the maintenance pod's row. The finishing may take
    what is left of `builds.timeout` and ten minutes more, whichever way
    it goes; past that the build fails with `restore.timeout`. On this
    volume nothing depends on who owns a file, so the
    finished tree stays the build user's: directories are left `0770`
    and files read-only (`0440` or `0550`), and the tree is read-only
    where a pod mounts it. A build that fails, or a tree that is
    refused, is removed with everything it made.
*   **What the Hub keeps** of environments on this kind is in its data
    directory, in `kubernetes-envs/`: a record of each finished
    environment, a note of each build under way, and a file `uid-<n>`
    for each build user id that is held, which names its holder. A
    build's id is the lowest of `build_uids` that has no such file and
    that no pod the cluster lists runs as; the file is written whole or
    not at all, so two Hubs never hold one id. The housekeeping reads
    the notes and the files: what a build left that no call works on is
    removed (its pods first, seen gone), and a file that no note names
    is removed once no pod runs as that id and it is two minutes old.
    When every id is held a build is refused with `node.at_capacity`.
    None of it is mounted in a pod.
*   **Removing an environment** that the Hub may not remove itself is
    done by a maintenance pod as a build user id taken for that pod,
    not as the id that built it, which may long be another build's:
    any user of the volume's group can remove a finished tree.
*   **Logs.** The log of an instance and the output of a build are files
    of the volume that the pod's agent writes. The Hub opens the file
    again for each look, by its names from the data directory, and
    never through a symbolic link: a link put in the log's place is not
    read.
*   **Choosing package versions** for a bundle without a lockfile is not
    done on this kind (`connect.resolve_failed`).

### Why an instance did not start

Each reason has an error code of its own, described in
[troubleshooting.md](./troubleshooting.md): `backend.no_capacity`,
`backend.image_missing`, `backend.forbidden`, `backend.pod_mutated`,
`backend.image_wrong_platform`, `backend.image_changed`,
`backend.volume_mismatch`, `backend.listener_exposed`,
`backend.pod_evicted`, `backend.pod_gone`, `backend.start_interrupted`,
`backend.authority_rotated` and `backend.epoch_ahead`, beside
`backend.runtime_unavailable` for a cluster whose API cannot be reached,
a pod that did not answer in its time and a node that cannot run the pod
(its AppArmor profile is not loaded). A start that failed for one of
them is not counted as a crash of the application and does not make the
space back off, whether or not the Hub could already delete the pod; a
pod that may be left is stopped. A listener the application opened where
the Hub cannot guard it (`backend.listener_exposed`), and an exit at
start, are the application's and are counted.

### Pods the database does not know

"Not seen" is never "gone": a list of pods that was cut, or an API that
does not answer, closes no instance and deletes no pod. An instance is
lost only when the cluster answers that its pod is not there.

A pod with the installation's labels and no row is deleted, after two
complete lists that agree. That deletion is off after every start until
the database is known to be the one the Hub stopped with and the first
complete list finds a row for every pod; after a restored or copied
database it stays off. `openseat admin status` and `openseat admin
backends` show the sweep of each `kubernetes` backend: open, not judged
yet, or shut, and when it is shut why, how many pods were found without
a row and their names, and what to run. The Hub's log says the same once.
The operator decides with
[`openseat-hub backend sweep`](./cli.md#openseat-hub-backend-sweep-name---list--stop-unknown--leave-unknown),
run with the Hub stopped: first with `--list`, which shows each such pod
with its age and its labels and changes nothing, then with
`--stop-unknown` or `--leave-unknown`.

The command's word that the database is the right one is kept as the
mark of an orderly stop is: one value in the database and in a file of
the data directory, used up by the next start. A backup of the database
taken after the command does not carry it to a later restore, and the
word never opens the sweep while a pod without a row is there: the pods
started since a backup are not deleted when the backup is restored.

### The agent's authority while the Hub runs

`openseat-hub rotate-keys --agent-authority` still runs with the Hub
stopped. A running Hub reads the authority once, at its start.

## Testing the chart on a cluster

`tests/cluster/kubernetes/chart-tests.sh` installs the chart into a pair of
test namespaces and shows each item of the piece's proof, one line each
(`PASS`, `FAIL` or `SKIP`) and a summary. It needs `KUBECONFIG` with
administrator rights, `helm` 3.14 or later and `kubectl`. For the cases that
start pods under the profile it must run on the node, as root, with
`apparmor_parser` 3.0 or later; it loads the profile from the chart's own
ConfigMap with `load-apparmor-profile.sh` and removes it again if it loaded
it. `OPENSEAT_TEST_NFS_SERVER` and `OPENSEAT_TEST_NFS_PATH` name an export
that does not squash root for the node (for the case that mounts it);
`OPENSEAT_TEST_IMAGE` an image by digest that the node can pull;
`OPENSEAT_TEST_NODE` the node to use on a cluster of several.
`OPENSEAT_TEST_RECORD_DIR` names an existing directory: the case that sends
the pod builder's own pod (`pod-planned.json` of the `openseat-exec` tests,
with this installation's namespace, claim, group, user id, AppArmor profile
and images in it) as the Hub's account then writes there what it sent and
what the API server answered, for a server-side dry run and for the pod
created and read back. Those files, copied into
`crates/openseat-exec/tests/fixtures/kubernetes/recorded/`, are the only
fixtures of that crate that come from a cluster; its other Kubernetes
fixtures are written in the API's form. The Hub's own
network policy is checked as the API server stores it, not by sending
traffic. The test restores the node's AppArmor label as it found it. See the head
of the script.

`tests/cluster/kubernetes/files-tests.sh` shows what the kind's handling
of files relies on and no test on one host can: with a pod of another
user id, that the Hub's user cannot remove what that pod closed and that
the agent's image, run as that user, empties it; that the directory the
kubelet makes for a missing sub-path is not one the Hub made, and that
the Hub's user removes it once the pod is deleted; and, with
`OPENSEAT_TEST_SECOND_NODE`, that a log written on another node is read
within two seconds of its sync; that a pod whose delete was accepted is
still shown, and still writes, until a look shows it gone; that a claim
made by a hard link is taken once on the volume; and that a finished
tree is removed by another user of the volume's group. It runs against an installed release, as
root on a machine that has the shared volume mounted, and acts on the
volume as the Hub's user. See the head of the script for what it needs.
What needs the Hub itself in the cluster (the environment suites through
real build pods, the finishing, a pod that stays while it is deleted,
the count of builds in the limits, a refused relay) it lists as skipped, with what to run.
