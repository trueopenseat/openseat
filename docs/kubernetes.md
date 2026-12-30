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
far"). The Hub itself has now run in that cluster, from this chart and
both images, and established its protections in real pods; an application
has not been published there yet ("What a first cluster showed", below).
The rest comes in the other pieces of stage 6. Only Kubernetes 1.37 has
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
(`hub.keys.existingSecret`). The kubelet mounts a secret as a directory
that others can write to (mode 3777 under `fsGroup`), whose files are
symbolic links of mode 0440, and the Hub trusts no key there: an init
container of the Hub's image copies the keys, as the Hub's user, into
`/etc/openseat/keys/copy` on an emptyDir in memory (mode 0700, files 0400),
which is `server.keys_dir`, mounted read-only in the Hub's container.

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

**Upgrading across the notes of builds with several replicas.** A Hub of
this release writes, in the note of each build or removal of an
environment, the process and the member that make it; another replica
leaves such a note alone while its member is alive and it is younger
than a build may last. A note without them, written by a Hub of an
earlier release, is taken for one whose build was cut off and is put
right at once. So a replica of an earlier release beside one of this
release would lose a build under way: across this change, do not
upgrade replicas one at a time. Scale to one replica first
(`kubectl -n openseat scale statefulset/openseat --replicas=1`), upgrade,
then scale up again. (No release with several replicas came before this
change.)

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
application's image for such a cluster is imported with
`tests/cluster/kubernetes/import-image.sh`, or pulled from a registry the
node reaches.

**The node holds an imported image by its digest alone.** The import
names the image by a tag first and removes that tag again. The Hub reads
an image's id from the `image` field of a pod's status (the image's
config digest), and a node that holds a tag of the image writes the tag
there instead, whatever the pod named. What a k3s 1.37 (containerd 2.3)
answered, by how the node came to hold the image:

| The node holds the image | `image` in the status | `imageID` |
| --- | --- | --- |
| imported, tag removed | the config digest | name and the manifest digest |
| imported with a tag, pod names the digest | **the tag** | name and the manifest digest |
| pulled by a platform digest | the config digest | name and that digest |
| pulled by an index digest | the config digest | name and the index digest |
| pulled by a platform digest after its index | the config digest | name and the **index** digest |
| pulled by a tag (by any pod) | **the tag** | name and the index digest |
| pulled by a tag, then named by a digest | **the tag** | name and the digest the pod named |

`imageID` is a manifest's or an index's digest and depends on what the
node pulled first, so no id is derived from it alone. What follows from
the table:

*   **Examining an image** needs the id: an image the node names by a
    tag is not examined, and the refusal says why and what to do: "the
    node names the image by a tag, `<name>:<tag>`, and not by its id ...
    remove the tag from the node (`ctr --namespace k8s.io images rm
    <name>:<tag>` ...)". On k3s that is `k3s ctr -n k8s.io images rm
    <name>:<tag>`; the name by digest stays.
*   **Starting an instance** of an examined image on a node that names
    it by a tag: the start goes on when `imageID` names a digest the
    image was examined by (the listed reference's own, or the index's
    its check pod's `imageID` named beside the id), with a warning in
    the Hub's log and the instance's connection status ("the node names
    the image by a tag, `<name>:<tag>`; the pod still runs the image
    sent by digest ..."). When `imageID` names none of them it is
    `backend.image_changed`, with the tag named as the cause.
*   **A running instance** whose node came to hold a tag since (another
    pod, in any namespace, pulled one): at the Hub's next look, after a
    restart too, the pod's spec still names the image by the digest it
    was sent with, and a container that runs does not change its image.
    It is kept, with the same warning.

Do not let pods of the cluster name a content image, or the agent's, by
a tag all the same: every node that pulled the tag names the image by it
from then on, and the image is not examined again there until the tag
is removed.

**A node that is short of disk loses imported images.** Above 85% of the
disk used, the kubelet removes images no pod uses, and an imported image
that no registry holds is then gone: the next pod stays in
`ErrImagePull`. Below 5% free k3s evicts pods, the Hub's among them, and
keeps the node closed to new pods (`disk-pressure`) for as long as it has
not won back enough: on the cluster that was tried it stayed closed with
9% free. Keep the disk of a node well below 85%, and import again
(`build-images.sh --import-k3s --only agent`) when an image is gone.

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
`get` and `list` on network policies, and `get` on the content namespace's
own object, by name, for its labels; in its own namespace, `get` on its
own pod by name. No secrets, no logs, no exec, no nodes, no other
cluster-scoped object, and no list of namespaces.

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
**The API server's own address, and the nodes', where they are public.**
A plug-in that applies its rules after a service's address was translated
(kube-router, which k3s runs) judges a connection to the cluster's API by
the API server's own address, not by its service address. Where that
address is not a private one, the default list does not hold it, a pod
with the network reaches the API, and the Hub's probe rightly shows
`network_policy` as missing ("a connection to the cluster's API: it
succeeded"). Put those addresses into `network.extraExcludedRanges`, each
as a `/32`:

```bash
kubectl get endpointslices -n default -l kubernetes.io/service-name=kubernetes \
    -o jsonpath='{range .items[*].endpoints[*].addresses[*]}{@}{"\n"}{end}'
kubectl get nodes -o jsonpath='{range .items[*].status.addresses[*]}{.type} {.address}{"\n"}{end}'
```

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

### The Hub's own volume

The SQLite file's lock is the node's own: it keeps a second process of the
same node from the file, and proves nothing about a pod on another node.
What keeps a second Hub pod off the file is the access of the Hub's own
claim (`state`). The chart asks for **`ReadWriteOncePod`** by default
(`storage.state.accessMode`): the cluster lets one pod at a time mount the
claim, on any node, so a replacement pod cannot start while the former one
still holds the volume. Kubernetes enforces that access for CSI volumes,
so it needs a CSI storage driver that supports it. What a storage that
does not support it does varies: a driver that rejects the mode leaves
the claim unbound and the Hub's pod `Pending`; another may bind it all
the same. The Hub's own check at its start (below) reads the claim's
access, not the driver's.

Where the storage cannot give `ReadWriteOncePod`, choose `ReadWriteOnce`
explicitly and accept the risk in the Hub's configuration:

```yaml
storage:
  state:
    accessMode: ReadWriteOnce
hub:
  extraConfig: |
    [kubernetes]
    accept_shared_volume_risk = true
```

`ReadWriteOnce` keeps a pod of another node off the volume, not a second
pod of the same node: two Hub pods could then open one SQLite file. The
epoch raised at every start keeps the agents from a former Hub, not the
file, and keeping two Hubs off it is yours. The chart refuses to render
`ReadWriteOnce` without `accept_shared_volume_risk = true` in the
`[kubernetes]` table of `hub.extraConfig` (unless the `[database]` table
there puts the database on PostgreSQL, where no SQLite file is on the
volume), and refuses any other access.

The Hub checks this itself at each start on SQLite, from its own
container in its pod and the claim that holds the database (its path with
symbolic links and `..` resolved), which the chart lets it read by name:
it starts where one pod alone can mount the file (a claim of
`ReadWriteOncePod`, the pod's own `emptyDir`, or the container's own file
system); on any other volume, or where the claim could not be read, it
refuses to start with
[`storage.database_unsupported`](./troubleshooting.md#storagedatabase_unsupported)
unless `accept_shared_volume_risk = true`, and then warns. `openseat-hub
check` names the claim and its access, and the risk whether it is
accepted or not (a problem when it is not). Several Hub replicas are for
PostgreSQL. A Hub on PostgreSQL keeps no database on this volume and needs
no flag for `ReadWriteOnce`.

A Hub that finds the marks of a cluster (`KUBERNETES_SERVICE_HOST`, or a
service account's token) without the variables of its pod
(`OPENSEAT_POD_NAMESPACE`, `OPENSEAT_POD_NAME`, `OPENSEAT_POD_UID`, which
the chart sets from the downward API) cannot know its volume, and is
refused the same way: a manifest written outside the chart sets them, or
accepts the risk. When the cluster's API does not answer, the start asks
again for about 30 seconds before it refuses; `check` asks three times.

#### Upgrading an installation whose claim is `ReadWriteOnce`

A claim's access cannot be changed once it is made, nor the claim template
of a StatefulSet. An installation made by an earlier chart, whose claim is
`ReadWriteOnce`, is refused by `helm upgrade` with this chart's default,
naming the access it was made with. That message needs the chart's look at
the cluster: a client-side dry run (`helm template`, `helm upgrade
--dry-run`, `helm diff`) and GitOps tools that render the chart without
the cluster (Argo CD, Flux) do not see it, and the apply is then refused
by the API with `updates to statefulset spec for fields other than ...
are forbidden`. Either keep `ReadWriteOnce` with the risk accepted (on
SQLite) as above, or move the database to a claim of `ReadWriteOncePod`.
The move copies the volume twice; the old volume is kept until the Hub
runs on the new one. `<ns>` is the Hub's namespace, `<fullname>` the
chart's name for the release (the StatefulSet's name):

1.  Stop the Hub, and wait for its pod to be gone:
    `kubectl -n <ns> scale statefulset <fullname> --replicas=0`, then
    `kubectl -n <ns> wait --for=delete pod/<fullname>-0 --timeout=5m`.
2.  Keep the old volume whatever happens to its claim: find it with
    `kubectl -n <ns> get pvc state-<fullname>-0 -o jsonpath='{.spec.volumeName}'`,
    and set
    `kubectl patch pv <volume> -p '{"spec":{"persistentVolumeReclaimPolicy":"Retain"}}'`.
3.  Make a temporary claim `state-copy` of `ReadWriteOncePod` (the same
    size and class), and copy the old claim into it with a pod that mounts
    both and runs as the Hub's user, for example:

    ```yaml
    apiVersion: v1
    kind: Pod
    metadata: { name: state-copy }
    spec:
      restartPolicy: Never
      securityContext:
        runAsNonRoot: true
        runAsUser: 10001        # hub.runAsUser
        runAsGroup: 10001       # hub.runAsGroup
        fsGroup: 99000          # content.volumeGroup, as the Hub's pod
        fsGroupChangePolicy: OnRootMismatch  # never re-mode the keys
        seccompProfile: { type: RuntimeDefault }
      containers:
        - name: copy
          image: <an image with sh and cp>
          command: ["sh", "-c", "cp -a /from/. /to/ && ls -l /to"]
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: ["ALL"] }
          volumeMounts:
            - { name: from, mountPath: /from, readOnly: true }
            - { name: to, mountPath: /to }
      volumes:
        - name: from
          persistentVolumeClaim: { claimName: state-<fullname>-0 }
        - name: to
          persistentVolumeClaim: { claimName: state-copy }
    ```

    Check its log (`hub.db` and, unless they are a secret, `keys/` are
    there), then delete the pod.
4.  Delete the StatefulSet and the old claim:
    `kubectl -n <ns> delete statefulset <fullname>`, then
    `kubectl -n <ns> delete pvc state-<fullname>-0` (its volume stays, by
    step 2, as `Released`).
5.  Make the claim `state-<fullname>-0` again, of `ReadWriteOncePod`,
    with the labels the chart gives it
    (`app.kubernetes.io/name`, `app.kubernetes.io/instance`,
    `app.kubernetes.io/component: hub`), and copy `state-copy` into it
    with the pod of step 3, its two claims swapped.
6.  `helm upgrade` with this chart and `storage.state.accessMode` left at
    `ReadWriteOncePod`: the StatefulSet is made again and its pod takes
    the claim `state-<fullname>-0`. `openseat-hub check` then names the
    claim's access `ReadWriteOncePod`.
7.  Once the Hub serves as before, delete the claim `state-copy` and the
    old volume of step 2.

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
start anywhere else. This release builds the kind for **services** and **runs**
(scheduled and one-off jobs).
Its tests use a stand-in whose pods are processes of one host; on a real
cluster the Hub has started and established its protections, and no
application has been published yet ("What a first cluster showed").

*   **Instances.** A start writes the instance's row, asks the cluster
    for the pod, compares the pod that was admitted with the one that was
    sent, connects to the agent in it, compares what the agent reports,
    and only then hands over the environment. Stopping tells the agent,
    waits the grace and deletes the pod. The state of an instance is the
    pod's status as the cluster says it, the exit code and a memory kill
    (`OOMKilled`) among it; what the agent says is never taken for an
    exit. Readiness probes and requests go through the agent, and the log
    is read from the volume.
*   **The Hub socket** of an instance is the agent's: see
    [the Hub socket, through the agent](#the-hub-socket-through-the-agent)
    below. **Per-user instances** (`identity = "start"`) start as on a
    host, one for each user, told whose it is.
*   **Runs** are pods as well, of kind `run` (see [runs](#runs) below).
*   **`openseat-hub check`** examines the backend from the Hub's pod; see
    [what `check` examines](#what-check-examines) below.
*   **Protections** are established with probe pods and dry runs; see
    [the protections](#the-protections-and-how-they-are-established)
    below. Until they are, a start on a `kubernetes` backend is refused
    with `isolation.protection_missing`, and so is the build of an
    environment.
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

### Runs

A run is one pod of kind `run`, started as an instance is: the row
first, then the pod, the comparison of what was admitted and the agent.
What differs:

*   **Directories.** A run writes in `runs/<run>/work` (a copy of its
    bundle, with the parameters in `.openseat-params.json`, where its
    content type asks for a copy; otherwise the directory stays empty
    and the run reads its bundle in place) and `runs/<run>/output`, on
    the shared volume; the agent's log of the run is in
    `logs/runs/<instance>`. A start refused before any pod was made (the
    cluster refused the pod) removes them again. Each attempt of the runner is a run of
    its own and so has a directory of its own: a retry never sees what an
    earlier attempt left. A start of the same run again (one the Hub
    queued again because it was never started) first ends the pods of
    the earlier start and removes its directories; while one of those
    pods is still shown, the start waits. `runs/<run>/attempt` names the
    start that made the directories, and removing an earlier start never
    removes what a later one made.
*   **Ending.** The exit code and a memory kill (`OOMKilled`) are read
    from the pod's status, never from the agent. On a real cluster a
    memory kill was seen as a plain `Failed` with exit code 137 rather
    than `OOMKilled`; such a run is shown as failed with code 137, not as
    a memory kill. A pod the cluster evicts for its own limits (its
    storage) is a failed run, not a memory kill. The Hub ends a run at
    its time limit by its own clock, counted from the application's
    start as the cluster shows it, and at its startup time-out counted
    from when the pod was asked for, so a pull that hangs ends the run
    as having failed to start. The reason is written in the run's row
    before the pod is deleted, so a Hub that starts anew sees why it
    ended. The run is shown as running until the cluster shows its pod
    gone: a pod that is still being deleted, or is on a node that does
    not answer, may still write, and the run is not started again beside
    it.
*   **Backstop.** Each run pod carries `activeDeadlineSeconds` of the
    run's time limit, the startup time-out and one minute. It is a
    backstop for a Hub that is gone, not the time limit: the cluster
    counts from when the pod was scheduled, so it is late by the time
    the image took to pull. A run whose pod the cluster ended so is shown
    as timed out, unless the application had ended by itself before:
    the agent keeps the pod running after the application, and the
    application's own end is the run's.
*   **Output.** At the end the agent in the pod lists the output, makes
    it the volume group's to read and refuses links, devices and the
    like; if the agent does not answer, a maintenance pod does the same
    (`finish-run`), once the run's pod is shown gone, in the run's place
    in `max_instances`. The Hub then moves the output aside, copies it with
    the limits of `[limits]` (`output_size`, `output_files`), compares
    its copy with the agent's list where there is one, and keeps the
    copy. Output over a limit is refused, as on the other kinds.
*   **Results.** The end of a run is written in its row and in
    `runs/<run>/finished.json`; asking again gives the same result.
    Removing a run removes `runs/<run>`; its row stays until the
    housekeeping deletes closed rows a week after they closed.
*   **A Hub that restarts.** A run is never started twice: a run whose
    row exists but whose pod was not yet asked for is shown as not
    started and is queued again; one whose pod was asked for is the
    cluster's, and the new Hub takes it over.
*   **The moving deadline** (on PostgreSQL, where the Hub moves a run's
    deadline at all). The agent in the run's pod holds the run's
    deadline on its own clock, the one that counts from the node's boot
    and through a suspension: the Hub's clock is not the node's. After
    each heartbeat that succeeded, at most every minute and every sixth
    of `cluster.run_grace`, the Hub sends the agent what is left of the
    deadline (its last good heartbeat plus `cluster.run_grace`) and the
    moment it sent it, on its own clock from boot. The agent carries
    that moment to its own clock by the smallest difference of the two
    clocks it has seen on the connection (the connection's first message
    carries the Hub's clock too), so whatever the confirmation waited
    for on the way (a connection being made, a node that did not answer)
    is not added: a confirmation that comes late never sets the agent's
    deadline later than the Hub's by more than the one-way delay of the
    connection's fastest message, at most the 15 seconds the Hub waits
    for the agent's first answer. The two boot clocks may run at slightly
    different rates. The baseline is the smallest difference seen, so a
    node's clock that runs fast moves the agent's deadline earlier (the
    safe side), by about the difference in parts per million times the
    connection's age; one that runs slow is followed by the baseline, and
    the deadline is later only by that difference times what was left
    (microseconds for a grace of minutes). The run's record says it has a
    deadline only once an agent acknowledged one: an agent that does not
    answer within five seconds, or cannot be reached, armed nothing, and
    the Hub asks again five seconds later. When no confirmation came by
    the deadline (the Hub is gone, cut off, or its heartbeats fail), the
    agent writes a mark `deadline` in the run's log directory, which
    only the agent's container mounts, and has the launcher stop the
    workload: `TERM`, then `KILL` five seconds later. The stop is sent
    again until the launcher answers; a launcher that connects after the
    deadline is told to stop before it has an environment, and the
    environment is refused, so the workload never starts (the launcher
    then exits as a `TERM` would, and the mark stays: the deadline ended
    the run, which is tried again). When the launcher says the workload
    had ended already, the mark is removed. The mark's state (`stopping`
    until the launcher says it signalled the workload, then `stopped`)
    is for information only: the Hub looks only at whether the mark is
    there. The run's end is then `deadline` only when the mark is there
    and the application was ended by `TERM` or `KILL` (exit 143 or 137,
    not killed for its memory), no earlier than a second before the time
    the mark names (the node's clock, which the cluster reports the end
    by, in whole seconds; for an exit already stored, the time the pod
    still shows, if it does). Any other end is the workload's own: one
    that exits 0 on the stop's `TERM`, or succeeds as its deadline
    comes, is a success. A mark that cannot be read (the volume does not
    answer, or the mark is not a file) leaves the end unknown: the run's
    status is an error and nothing is concluded. When the agent's
    directory is gone, whether there was a mark can never be told: the
    run is `lost`, and the Hub then goes by whether a deadline was armed
    for it (`deadline` and tried again, or `may_still_run`). A Hub that comes back reads the end the same
    way. A run that never had a deadline acknowledged (its node could
    not be reached) is `may_still_run` when its Hub is lost: it is not
    started again by itself. An instance of a space kept on one node has
    its deadline held the same way (`confirm_instance`), with the same
    mark and stop.
*   **An agent older than the Hub.** Pods made by a release before this
    one have agents that do not know the confirmation. Such a pod is
    recorded, with a warning, as one that holds no deadline, and is not
    asked again: a run in it keeps only the backstop (`may_still_run` if
    its Hub is lost), and an instance of a space on one node in it is
    stopped, as one that cannot be armed. Every other pod's agent is
    still confirmed. When a pod this Hub process asked for answers so,
    the agent image it makes pods with (or a node's copy of it) is out
    of date: until the Hub restarts, no instance of a space on one node
    is started on the backend, with a warning, rather than started and
    stopped again and again; runs still start, with no deadline.
*   **Not done.** The log is copied to the run's log when the Hub looks
    at the run, not followed.

### The protections, and how they are established

At its start the Hub establishes what the cluster enforces, and
`openseat-hub check` probes the same for itself, each time it runs. Nothing is taken from the
configuration: each answer is an attempt that was made.

**Dry runs.** The Hub sends the API server a pod that breaks no rule, and
then that pod with one thing broken, each as a server-side dry run
(`dryRun=All`), so that no pod is made: a user id outside `space_uids` and
`build_uids`, root, another group, another image, a service account
token, a secret as a volume or in the environment, a host path, the whole
shared volume or another directory of it, a host namespace, a capability,
privilege escalation, another seccomp or AppArmor profile, a shared
process namespace, `hostUsers`, a runtime class and others. The good pod
must be admitted and every other refused. If the cluster would have made
one of them, `fs_isolation` and `distinct_identity` are **missing** at
once, in every column, with the reason "the content namespace is not
constrained: whoever can create pods there can read every space's
files" and the rule that is not in force. The dry runs are repeated every
five minutes while the Hub runs, so a rule that is removed shows within
that time, and one that is put back likewise. An API that does not answer
keeps the last answer for three probes (a quarter of an hour); after
that the rules count as not probed, `fs_isolation` and
`distinct_identity` are pending, and no content is started until a probe
answers again. Some rules are not probed: the one on ephemeral
containers, which the Hub has no right to try; `supplementalGroupsPolicy`;
and the one on runtime classes wherever the API server itself refuses the
probe's class as one it does not have (`RuntimeClass ... not found`),
which it does with or without the rule. `openseat-hub check` lists such
an attempt as not made.

**An API that cannot be reached at the start.** A new connection to the API
has 5 seconds, its TLS handshake included; a request on a connection that is
made keeps its own time (30 seconds, 10 for a change), and a credential
plug-in's run counts in neither. The Hub asks before it serves, and the first
connection it waits for in vain ends what this start asks of that backend's
API: the Hub answers after one such wait and not after one for each question.
A connection that is refused at once is asked for again by the next question.
Nothing counts as established by that. The backend's protections are pending,
its deployments are refused with `isolation.protection_missing`, and the Hub
asks again by itself once it serves. A Hub that must settle the epoch floor
before it may start ([the fence at the
API](#several-hubs-outside-the-cluster-the-fence-at-the-api)) is still
refused.

**Probe pods.** With the rules in force the Hub makes five pods of the
kind `check` (the label `openseat.io/kind: check`): two shaped as
instances, one without and one with the network; two as builds, at once,
under two user ids; one as a run. Each is a content pod in every respect:
the same containers, the same security settings, the same admission, the
agent's image as its application's. Its workload is the launcher, which
is in every pod, in its `probe` mode, and the answers are read from the
pod's log on the volume. A probe pod is compared with its plan as a pod
of content is, and one that differs gives no answer; its environment is
empty, so it never holds a secret; it has no row in the database; it is
deleted when it is done, with the directory `envs/check-<id>` and the log
the Hub made for it once a look shows the pod gone. The user ids come
from `build_uids`, and they are held as a build's is: by a file `uid-<n>`
in the Hub's `kubernetes-envs/`, which here names a check
(`check:<process>:<what>`). So a check pod and a build never run as the
same id, whichever was first, and a check pod is given no id that an
open row of a build holds or that any pod the cluster still has runs as.
An id is given back when its check is over and a complete list shows no
pod running as it. A probe that was given up part way, or whose pod is
not shown gone, leaves its file: the housekeeping removes it once no pod
runs as the id (for a check of another Hub process, which may be between
two of its pods, not before the file is 15 minutes old), and never while
the check runs. A check pod that a Hub left behind is deleted by the
housekeeping after 15 minutes; the sweep of pods without a row, the
removal of a space and the housekeeping of builds leave check pods and
their directories alone. Check pods have no row, and they are not
counted in `max_instances` and `max_memory`: there are at most five
probe pods and one image's check pod of a backend at a time, of 256 MiB
each, for the minutes an establishment takes. The
Hub also writes one small file at the volume's root, `.openseat-check`,
and leaves it there: it is what no pod may be able to open.

**What a probe pod is not.** All five run under ids of `build_uids`, with
the agent's image and one read-only directory of their own
(`envs/check-<id>`). The pods "shaped as instances" and "as a run" are so
in their network label and in what they attempt, not in their user id or
their mounts: no probe pod runs under a space's id from `space_uids`, and
none has a writable data directory. What an instance's pod of two spaces
can do to one another with their own ids and data is tried by the
conformance cases on a cluster (`protections::check_all`), not here; the
attempt on the user id says so in `check`.

What each protection rests on:

| Protection | The attempts |
|---|---|
| `fs_isolation` | The dry runs; in each pod: the marker in its own directory is read (the control), the marker in another pod's directory and the Hub's marker at the volume's root cannot be opened, nothing is written to its read-only directory or to the image's root, and no user namespace can be made. No directory is a target: the directories above a pod's mount exist in every pod, made by the runtime, and open. |
| `distinct_identity` | The dry runs; each pod runs as the planned user id, sees only its own container's processes (never the agent's), and cannot open the memory or the environment of its container's first process. Two builds run under two ids. |
| `peer_isolation` | The certificate. The Hub, offered another pod's agent as an instance's, refuses it; and each pod speaks to another pod's agent in plain text, without the Hub's certificate, and must be answered nothing (a TLS alert, or a closed connection). A pod that cannot even connect to the agent, while the Hub is connected to it, was refused before the certificate. |
| `network_policy` | A pod with the network connects to the cluster's name service (the control); a pod without it cannot. No pod connects to a listener of the Hub's own, to another pod's agent, to the cluster's API, or into a range the policy excludes. |
| `resource_limits` | A workload that takes twice its memory is ended (tried). The container's control group has a CPU quota (read from `cpu.max`, not tried; none is **missing**, one that cannot be read is said). Always **partial**: the number of processes is bounded only by the node's own setting, which the Hub cannot read and a pod cannot set; the reason says how many processes a probe held. |
| `survives_hub_restart` | Not tried: it follows for instances from their rows, and for builds from what their pods are, the cluster's and not children of the Hub, as on the `podman` and `systemd` kinds. A build itself is one call of the Hub and is **not continued** over a restart: the Hub that starts anew ends the pods a build left and removes its tree, the deployment has failed, and it can be repeated. Derived for runs as well: a run's pod is the cluster's and not a child of the Hub. A Hub that starts anew takes the run over from its row and its pod and reads its end from the pod's status; the pod's agent holds the run's moving deadline on its own clock and ends the run at it, with the mark `deadline`, when no Hub confirms it any more; a run whose deadline no agent acknowledged is shown as `may_still_run` once its Hub is lost, and the run's backstop (`activeDeadlineSeconds`) ends its pod if no Hub comes back. |

A protection is **present** when every attempt on it was refused,
**missing** when one succeeded, and **pending** when one could not be
made or judged (a probe pod that did not start, a control that failed).

**A connection that fails is a refusal only beside a positive control**:
a time-out or "connection refused" is also what an address gives where
nothing listens, with or without rules. Each attempt names its control in
`check`:

| The attempt | Its control |
|---|---|
| The name service, from a pod without the network | The pod with the network connects to the same address. If it cannot, no pod is known to have a network, and every attempt on the network is not judged. |
| A listener the Hub opens for the probe | The Hub connects to it itself, at the address the pods are given. What stops the pod, the content namespace's rules or a policy on the Hub's own pods, is not told apart. |
| Another pod's agent | The Hub connects to that agent's address again, as the pods try it. |
| The cluster's API (its service address) | The Hub connects to it. |
| An excluded range | A listener that answers the Hub and lies in the range (its own, the agent, the API); else the metadata address `169.254.169.254:80` if the range holds it, or the range's first address on port 443, if the Hub itself connects there. |

Without its control an attempt that failed is listed as **not judged**.
An error that says the pod had no route or no such address
(`ENETUNREACH` and the like) is never a rule's refusal. One case decides
no column: an excluded range in which the Hub itself connects to nothing.
Nothing is known to listen there, so a pod that cannot connect shows no
rule, and none is shown missing; the attempt is listed as not judged, the
range is named in the sentence beside the backend's protections (`check`,
`openseat admin status`), and a pod that does connect there makes
`network_policy` missing. A pod tries at most eight ranges; the others
are named in the same sentence. The design's control run with the rules
removed for a check's own labels is not made by the Hub: the chart's rules
apply to every pod of the namespace, and the Hub's account can neither
remove a rule nor make a pod that no rule covers. An administrator makes
it, with `check`: see [what `check` examines](#what-check-examines).

**What stops content.** While a protection of the instances' column is
pending, the backend starts no content (`isolation.protection_missing`
and what is open, or `backend.runtime_unavailable` when a probe pod could
not run): nothing would have examined the cluster. `fs_isolation` or
`distinct_identity` missing stops it too. `network_policy` is missing on
a cluster whose network plug-in enforces no policy, while `peer_isolation`
is present there, by the certificate; whether content starts then is the
entry's `require`, and with the default, which names `network_policy`,
nothing starts.

**The AppArmor profile** is tried in the same pods. A workload must be
able to signal its own child, and the launcher must be able to end a
workload that does not act on `TERM`; if either is refused, the profile
does not let content run as it must, and the backend starts no content
and says so (`backend.runtime_unavailable`, with the profile's name). A
case that failed also leaves `distinct_identity` pending in every column,
so what was established is never taken from the record: a Hub that
starts again probes again, and refuses again for as long as the profile
fails. A stop whose workload did not block `TERM` shows nothing and
leaves the column pending.
Every pod's agent reports the label it runs under. For a named profile
the expected label is the profile's name in `enforce` mode (the form
stacked with `unconfined` is the same profile). For `runtime-default`
the runtime has its own name for its profile: the label the probe pods
report is recorded, all of them must report the same, and every later
pod must report exactly it. A pod that reports another label is deleted
before it is given its environment, as `backend.pod_mutated`.

**The record.** What was established is recorded with what it was
established for: the Hub's version, the cluster's version, the backend's
entry (namespace, claim, images, profile, ranges of user ids, base
definition and the rest), the network policies of the content namespace
as the API holds them, and the ids of the agent's image and of every
configured image as the nodes report them. The next start takes the
record, and makes no probe pod, only if every one of those is unchanged
and no answer in it was missing or pending; the dry runs are made at
every start whatever the record says. An image's id is known only from a
pod, so the images are examined (a check pod each, as before the first
start in any case) before the record is compared; while nothing is
decided of an image, or no pod has shown the agent's image, no record is
taken and none that is made then can be taken later. The record's key is the kind's version text,
for instance `kubernetes v1.37.0; inputs 3f9a...; apparmor
openseat-content-1 (enforce)`. The `inputs` part is there only when the
probe that was recorded answered everything by itself and no case of the
AppArmor profile failed. For what a probe left pending the Hub keeps the
state decided before, so that its safeguards do not lift on a probe that
failed; such a record has no `inputs` part and is never taken, whatever
its states read.

What the probes cannot show is said plainly: a range where nothing
answers the Hub (above); what a space's own id and data would allow
(above); and that another process's memory cannot be opened stands in for
an attempt to trace it.

### What `check` examines

Run `openseat-hub check` in the Hub's pod, as the Hub runs there:

```
kubectl -n <the Hub's namespace> exec <the Hub's pod> -c hub -- \
    openseat-hub check --config /etc/openseat/hub.toml
```

It examines a `kubernetes` backend as a start of the Hub does, with the
kind's own probes (there is no second implementation of any of them),
makes its own probe pods and check pods, removes them, and **stores
nothing**: no record of the protections, no row, no key. It reads the
database once, read-only, for the installation's id (which its pods
carry as a label, so that the running Hub's housekeeping removes one it
left behind) and for the user ids the open rows hold, and it runs beside
a serving Hub. **Everything is probed every time**: the admission
rules, the account's rights, the namespace, and the protections by
probe pods. For a backend of this kind `check` takes no record of the
Hub, with or without `--again` (the option is accepted and changes
nothing here), since a record shows neither the mounts in a pod, nor
the AppArmor cases, nor the connections. So **`check` beside a running
Hub makes probe pods and check pods** in the content namespace, each
for a short time, and they count in the namespace's quota while they
are there. They run as ids of `build_uids`, which `check` claims in
the same directory as the Hub (`kubernetes-envs/` of the data
directory) under a holder of its own, and gives back. `check` renews
the time of a claim before each pod that uses it, and every minute while
it holds it, and makes no pod as an id whose claim it no longer holds;
the Hub's housekeeping frees a check's claim only 15 minutes after that
time, and only if the time has not changed since it looked. A `check` that is
killed leaves claims the housekeeping frees after those 15 minutes,
and pods it removes by their label. Where the keys directory has no agent authority
yet, it makes one in memory for the run and writes it nowhere. On the
shared volume it makes what a start makes for its probes and removes it:
a directory `envs/check-<id>` and a log directory for each of its pods,
and the probes' marker `.openseat-check` at the volume's root where the
Hub has not written it yet (the one file that stays; it is the same for
every writer). The directories of a pod that was not shown gone when
`check` ended stay until the running Hub's housekeeping removes them.

Outside a cluster, before the Hub's first start (no database, so no
installation's id), or with a database it cannot read, the backend is
`NOT EXAMINED`: that is one problem, and `check` exits 1. A deployment
that waits for `check` must run it in the Hub's pod.

An answer the cluster did not give is a problem too, and never reads as
"nothing found": the namespace that could not be read for another reason
than a missing right, the dry run of the pod that breaks no rule that
came back with no answer, network policies that could not be listed, a
right that could not be asked, rules of which no breaking pod was
refused, and no probe pod at all. The last section, **whether content
starts**, says what a start of content would be answered now: where the
kind refuses every start (a protection of the instances' column missing
or not probed, whatever `isolation.require` names, an empty list too),
that is a problem, in the words of the refusal and with its code. With
the default `require`, `survives_hub_restart` is counted as well: it is
derived in every column (a build does not outlive the Hub, and its
deployment fails cleanly and can be repeated), so `check` reads
`result: ready` on a sound cluster with the default `require`.

Beside the six protections, by column, with how each was established,
and the images with their ids (an index digest is accepted: the id is
the one the node reports), it prints a section for each of these under
``backend `<name>`: <section>``. A line that starts with `PROBLEM:`
counts as one problem, as for every other kind, and any problem makes
the exit status 1. A line that starts with `not probed:` or `warning:`
counts nothing.

| Section | What is probed | What is a problem |
|---|---|---|
| The cluster | The version, the namespace, the claim, the architecture; the **preview** line with what was tried and the cells owed before the kind leaves preview | Nothing |
| The Hub's account | Each right, asked for by a review of the account's own access (`SelfSubjectAccessReview`), which changes nothing and needs no right: every verb the chart gives, and a list of those it must not give (C42): `update`, `patch` and `deletecollection` on pods; a pod's status and its eviction; `get`, `watch` and `create` on events; secrets (reading and writing), config maps, roles, role bindings and service-account tokens; a pod's log, `exec`, `attach`, `portforward` and ephemeral containers; any write to network policies; any write to the namespace; pods (every verb), secrets, nodes, the nodes' proxy and namespaces (`get`, `list`, `create`) of the whole cluster; `kube-system`; in the Hub's own namespace, secrets and any pod that is not named. These are named rights, each asked by itself; a right that is not in the list is not asked, so the list is no proof that the account has nothing else, and the line of what was refused says so | A right the Hub needs and is refused; a right the chart does not give, with the verb and the resource; a review that could not be made (the rights after it are then not asked, and that is said). The pull secret is named by pods and never read: that the account is refused reading secrets is what is expected |
| The admission rules | A pod that breaks each rule, sent with a dry run under the Hub's account; and a pod that breaks none, compared with what the cluster would have made of it | A rule that is not in force (`the content namespace is not constrained: whoever can create pods there can read every space's files`, with the rules); admission that changes a pod (a mesh's injection, a limit range) |
| The namespace's own labels | The labels and annotations that turn a mesh's injection or capture on (Istio, Linkerd, Kuma, Consul), and the Pod Security level. The chart gives the account `get` on the content namespace's own object, and on nothing else of a namespace | A label that turns injection on; a namespace that could not be read for another reason than the missing right |
| The AppArmor profile | The profile and the nodes' label it selects; the label the probe pods' agents report; the cases of the profile that the probe pods run | A probe pod that could not run under the profile (the node is named: the profile is not loaded there though the node is labelled); no node that takes a pod; a profile that does not let content run (`runtime-default` on a node whose default refuses signals): the profile is named as the cause |
| The shared volume | The Hub's own mount of the data directory and the mounts the probe pods report, with their options; the root marker; whether a pod with one sub-directory mounted starts | A probe pod the node could not prepare the sub-path for: on NFS, **root squashing**, named as the cause; NFS mounted with `soft` or `softerr`, or with locks kept locally; a mount without `nosuid` or `nodev` where the persistent volume behind its claim does not name both, could not be read, or where the rules below were not shown (see after the table); a pod that mounts another kind of file system than the Hub (`backend.volume_mismatch`). Another NFS version than 4.2, a file system of one machine and a type that was not tried are warnings, and so is a mount the container runtime made without `nosuid` and `nodev` though the persistent volume names both |
| The user ids | `space_uids` and `build_uids` with their sizes | Nothing: whether an id is an account on a node is not probed, and no probe pod runs as an id of `space_uids` |
| The network rules | The policies of the namespace and the excluded ranges; each connection the probe pods tried, with its control | Policies that could not be read. A connection that opened makes `network_policy` or `peer_isolation` missing among the protections, which counts there |
| Whether content starts | What a start of content would be answered by the kind now | A start that is refused, in the refusal's words; no probe pod that answered |

**A mount without `nosuid` and `nodev`.** The two options are the
persistent volume's (`storage.nfs.mountOptions`), and the node's mount
has them; but a container runtime may leave them out of the mount it
makes in the container: on the first cluster (runc 1.5.3) the mount in
every container read `rw,relatime`. No option the operator sets changes
that. What they guard against is a set-user-id file and a device node on
the export, and a process with `no_new_privs` gains no rights by a
set-id file, while one without `CAP_MKNOD` makes no device node. So
`check` judges what the operator controls: it reads the persistent
volume behind each claim (the chart gives the Hub's account `get` on
the two claims and on their persistent volumes, each by its name; with
`storage.mode: existing`, on those listed in `nfsGuard.sharedVolumes`),
and a mount that lacks the options is a **warning** that says why it is
no problem where the persistent volume names both and:

*   for a content pod, this run's dry runs showed the admission rules
    "no gain of privilege" (`allowPrivilegeEscalation: false`, which
    sets `no_new_privs`) and "no added capability" in force (the Hub's
    pod builder drops every capability, and a pod is compared with what
    was sent);
*   for the Hub's own mount, the Hub's process has `no_new_privs` and no
    `CAP_MKNOD` in its bounding set (`/proc/self/status`; the chart sets
    `allowPrivilegeEscalation: false` and drops every capability).

It stays a **problem** where the persistent volume lacks either option,
could not be read (a chart before this right: upgrade it), or the rules
were not shown. A device node made on the export from outside the
cluster is left to the runtime's device rules, which `check` does not
probe.

What `check` does **not** probe it says each time, on a `not probed:`
line, and none of it is claimed:

*   **The rule on ephemeral containers.** The Hub's account has no right
    to `pods/ephemeralcontainers`, so a dry run would be refused by its
    rights and show nothing of the rule. `chart-tests.sh` shows it as an
    administrator.
*   **A case the cluster cannot be asked**: a runtime class the cluster
    does not have, a field an older cluster drops. These are not counted
    as attempts that were not made.
*   **The namespace's labels, under a chart older than this right.**
    The chart's role in the content namespace gives the account `get`
    on `namespaces` with the content namespace as the only resource
    name: a request for that one object is a request in that namespace,
    so a role there answers it, and it lists or watches no namespace and
    reads no other. Where the right is missing (a release of the chart
    before it), the labels are not read, `check` says so with the two
    `kubectl` commands that give it, and that is no problem; what is
    still probed is the dry run of a pod that breaks no rule, in which
    an injector's admission takes part.
*   **The NFS preconditions** (the firewall that keeps the export to the
    nodes, the cluster-wide rule against NFS volumes that name the
    server, the export's own options): `not verified`, each time. See
    [storage](#storage-nfs-without-root-squashing-and-its-preconditions).
*   **The nodes' labels**: the account may not read nodes. A node is
    named from what a probe pod on it reported.
*   **Connections from the cluster's nodes and from pods on the host
    network** to a content pod, on any port: `check` cannot place a pod
    on the host network. On the plug-in that was tried the rules did not
    stop them, and nothing says they do; what protects the agent's port
    is the Hub's certificate, and the agent ends an instance whose
    application listens beyond loopback (`backend.listener_exposed`).
*   **The control run of the network probe with the rules removed.**
    `check` names the control of each connection (the table above). The
    run with the rules removed is the administrator's: remove the
    content namespace's network policies and the chart's policy on the
    Hub's pods (`<release>-hub` in the Hub's namespace, which keeps
    content pods from the Hub's listener), run `check` (it says that
    this run is the control run, counts the connections that opened and
    those that did not, and fails, since `network_policy` is then
    missing), and install the policies again before any content runs.
    A connection that does not open even then is one the probe cannot
    judge. `tests/cluster/kubernetes/check-tests.sh` makes this run and
    requires every connection to open.
*   **The ingress keeping a browser on its replica** (the cookie the Hub
    computes for Traefik): only with `cluster.balancer_cookie_value =
    "traefik"`, in the lines `ingress:`. See [Several replicas behind
    Traefik](#several-replicas-behind-traefik).

`check` takes four ids of `build_uids` for its probe pods and one for
each image's check pod, as a start does, and gives them back; it needs
room for them beside the builds that run.

### How an image is examined

An image is examined by a check pod whose application container is the
image and whose workload is the launcher's self-test: it runs each
configured interpreter and tool with `--version`.

*   **The id** of an image is the `image` field of that container's
    status, which for a reference by digest is the image's config digest
    (`sha256:` and 64 hexadecimal digits). It is the same for an index
    digest and for a platform's manifest digest of one image, and does
    not depend on what the node pulled before; `imageID`, which does, is
    never read. A container runtime that writes something else into that
    field is not supported: the image is shown as not examined.
*   **Another architecture.** The cluster pulls a manifest of another
    architecture without complaint. The self-test then cannot execute
    the image's programs (exec format error), and the image is unusable
    with `backend.image_wrong_platform`. The launcher that runs the
    self-test is the node's own program whatever the image is, so its
    answer alone says nothing of the image: an image with no interpreter
    and no tool configured gives it nothing of the image to execute, and
    is **unusable**, with "its platform was not verified". Configure at
    least one interpreter or tool of every image.
*   **Later pods.** An instance's pod is expected to report the id its
    image was examined with. A pod whose status names another is stopped
    as `backend.image_changed`. A status that names no image yet is
    waited for, at a start and when the Hub connects to the pod again,
    for as long as a start may take; a pod that names none by then is
    stopped as `backend.runtime_unavailable`.

Images are examined once for each start of the Hub, when it records its
images or compares the record of its protections, and by each run of
`check`. Listing images starts no pod.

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
    (at the start, then every minute) removes it once the pod is gone.
*   **An environment** is built in place, under the name its claim gave
    it (`envs/<key>.<claim>`), by **build pods**: one pod for each
    command of the restore (two for uv, two for renv), in the image the
    environment's key names, as a user id of `build_uids` that no other
    build and no check pod holds, with the network label `deny` and the package proxy on
    the agent's loopback port. A build pod mounts the environment's tree
    and its own log directory and nothing else: no bundle, no cache
    (only the cache strategy `none` exists), so a content type's own
    build steps are refused on this kind (`plan.tool_unavailable`). The
    Hub writes the lockfile into a scratch directory `.openseat-build`
    inside the tree; the finishing removes it. The time limit is
    `builds.timeout`, counted by the Hub, and the exit of each command
    is read from the cluster; the wait for a pod to start is within it.
    The sizes of a build pod are `builds.memory` and `builds.cpu`.
    The image is one a check pod examined and found usable: one that
    was not examined is refused with `backend.image_missing`, one built
    for another platform with `backend.image_wrong_platform`, any other
    that is not usable with `backend.image_unusable`. A build pod must
    report the image's id and the AppArmor label as an instance's pod
    must, or it is stopped (`backend.image_changed`,
    `backend.pod_mutated`).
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
    for each build user id that is held, which names its holder: a
    build, a removal, or a check of the protections or of an image. A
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
`backend.image_missing`, `backend.environment_missing`,
`backend.forbidden`, `backend.pod_mutated`,
`backend.image_wrong_platform`, `backend.image_changed`,
`backend.volume_mismatch`, `backend.listener_exposed`,
`backend.pod_evicted`, `backend.pod_gone`, `backend.start_interrupted`,
`backend.authority_rotated`, `backend.epoch_ahead` and
`backend.agent_unbound`, beside `backend.runtime_unavailable` for a cluster whose API cannot be reached,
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

### The Hub socket, through the agent

Nothing in a content pod can open a connection to the Hub: the network
rules give a pod no way out but its own space's (none at all for the
Hub's addresses, which `network.excludedRanges` covers), and the only
connection between the two is the agent's link, which the Hub opens. An
application that speaks the Hub socket ([the Hub socket](hub-socket.md))
needs no change all the same:

*   **The socket.** Every instance has one, a run's included (as on a
    host): when the Hub gave the unit its place, it asks the agent for the
    socket with the environment, and the agent binds `hub.sock` in the
    pod's shared directory (mode 0600, the application's user) before the
    application starts; the unit gets its path as `OPENSEAT_HUB_SOCKET`.
    What the Hub answers on it depends on the space's settings, as on a
    host (for a run, its owner's token where the space allows it). A
    build's pod, a maintenance pod and a check pod have no such socket.
*   **An agent of an earlier release.** The agent says in its report that
    it offers a Hub socket, and the Hub asks only an agent that does;
    nothing of it is in the pod's arguments. A pod whose agent image is
    older than the Hub runs without the socket, is not told of one, and
    the Hub's log names the agent's version.
*   **One stream for each connection.** Each connection the application
    makes becomes a stream of type `hub_socket` on the agent's link, its
    header naming the type and nothing else; the bytes pass through
    unread. The agent opens nothing of its own: with no connection of the
    Hub to carry it (between two Hubs, say), it holds the application's
    connection for up to 10 seconds and then closes it, and its log says
    so.
*   **Whose context.** The Hub serves the stream as a connection of the
    unit whose row the link was verified for (the certificate's name and
    the fingerprint pinned when the pod started), exactly as a host's Hub
    serves a socket it bound for that unit. Nothing the stream carries
    names a unit: a header such as `X-OpenSeat-Instance`, or anything in
    the request, is not read for it. The Hub refuses a `hub_socket`
    stream on the link of any pod that is not an instance's or a run's:
    a build, maintenance, check or probe pod. It serves a unit's streams
    from the end of its start on (or from its adoption), and no longer
    once the unit is gone.
*   **Bounds.** The agent carries at most 8 connections at once (the
    9th is closed at once, and its log says so) and ends a connection
    after 60 seconds, the wait for the Hub included;
    the Hub keeps its own bounds of the socket on top (8 connections a
    unit, 40 a space, 10 seconds for a request).
*   **A Hub restarted.** The new Hub takes the streams of each instance
    and run it adopts and serves them in that unit's context again; the
    application's next connection works without a restart of the pod. A
    run that goes on is adopted by the member that takes the run up (the
    same member or a later one of its node, never another node's), and
    its socket is served from the moment that member takes the run's row
    back, when it next looks at the run: the run's holder and its
    socket's are one.

The tests prove this on the stand-in whose pods are processes of one
host, with the real agent; on a cluster it is the stage `hubsocket` of
the harness, which has not run yet. An agent of an earlier release is
shown by the messages the Hub sends it, not with an older image.

### A Hub restarted, and a Hub pod replaced

Two cases look alike from outside and are proven differently.

*   **The Hub's container restarts in the same pod.** The runtime
    directory is an `emptyDir` of the pod and survives the container, so
    the lock in it proves that the earlier process ended, as on a host:
    the new process takes over from the earlier member at once. The
    cluster is not asked about the earlier member's pod, which is this
    pod. The lock proves this only within the same pod: the Hub's mark
    names its pod's UID, so a replaced pod whose new runtime directory
    happens to have the former lock file's numbers (a memory-backed
    `emptyDir` on the same node can) is not taken for the earlier
    process. A pod that keeps its UID but not its runtime directory (a
    node that rebooted under it) is no proof either way: the slow path
    below decides. So does the first start of a Hub after an upgrade
    from a release whose mark did not name the pod: its successor in the
    same pod finds a row it cannot prove and waits for that row's
    heartbeat to go stale.
*   **The Hub's pod is replaced** (deleted, evicted, moved to another
    node): a new pod of the same name with a new UID and a new runtime
    directory. Each Hub records the pod it runs in (its namespace, name
    and UID, from the variables `OPENSEAT_POD_NAMESPACE`,
    `OPENSEAT_POD_NAME` and `OPENSEAT_POD_UID` the chart sets) in the
    table `member_pods`, once a `get` of that pod answered that very UID.
    A Hub whose variables name a pod the cluster does not show with its
    UID (a manifest outside the chart, a pod deleted while its container
    runs on), or whose own pod cannot be read, records nothing and asks
    nothing about other members' pods: the lock and the slow path decide,
    and its log says why. A starting Hub of the same name whose lock does
    not prove the earlier member asks the cluster for the pod that member
    recorded, by one `get` of its name (the chart's Role allows that on
    the Hub's own replicas and nothing else in its namespace). The pod is
    **gone** when the API answers that there is no pod of that name (its
    own `Status` with the reason `NotFound` for that pod; a bare `404`,
    as a proxy gives, is no answer), or that the pod of that name has
    another UID. Then the new Hub takes
    over at once: the earlier member is ended as `succeeded`, its runs,
    entries, claims and held spaces are moved in the same transaction,
    and its instances are taken over with a higher epoch. The log says
    `this Hub took over from the earlier member of its node (member …),
    whose pod `<namespace>/<name>` (uid …) the cluster shows gone`.
*   **Without that answer** (the API does not answer, refuses, or answers
    a pod of the recorded UID) the earlier member's ownership is unknown.
    Nothing of it is adopted, replaced or stopped. On PostgreSQL the new
    Hub waits until the earlier member's heartbeat is older than
    `cluster.node_timeout` and then declares it gone (its start is
    refused with `node.name_taken` after 45 seconds if the heartbeat is
    still fresh; the pod is started again by its StatefulSet); runs then
    follow the janitor's rules. On SQLite the lock on the database file is
    the proof: one process opens it, and the earlier member is ended at
    once as `silent`.

The proof is weaker than the lock: a pod deleted with `--force`, or a pod
on a node the cluster cannot reach, may still run after its object is
gone. Such a Hub is harmless, not stopped: its successor's epoch is higher,
and from the successor's first contact on every agent refuses the earlier
Hub and cuts the connections and relays it had open; on PostgreSQL its
member is ended, so the database refuses its writes (on SQLite the
file's lock keeps a second process on the same node from it, and the
claim's access `ReadWriteOncePod` a second pod on any node; see
[The Hub's own volume](#the-hubs-own-volume)); and when it notices that it was
declared gone it tries to join again, finds the successor's pod there, and
leaves. The claims of build user ids on the shared volume are the one
thing the database's fence does not cover: a Hub changes them (takes,
gives back, frees, heals) only while its member still holds by its own
account (not lost, not found gone, its last heartbeat younger than the
fence's 20 seconds). A former Hub learns that its member is gone at its
next heartbeat, at most five seconds later; until then it may still
change a claim. Several live replicas sharing the claims are not covered
by this and remain for a later release.

### Several Hub replicas

On PostgreSQL several Hubs can share one database as members of a
cluster (see [the cluster guide](./cluster.md)). Every pod's row names
the member that holds it and the epoch the agent knows it by.

*   A member takes a row only from the member and epoch it read, and
    with an epoch above the row's, so the agent always sees a higher one
    and refuses the former holder from then on. Two members that read
    the same row cannot both take it.
*   A row of a live member is never taken. When a member is gone, a new
    member of the **same** node name takes its rows at once. A member of
    **another** node takes them only after the janitor has cleaned the
    gone member: the cleaning gives the rows of its pods to the member
    that cleaned it, under that member's node name, and that member
    adopts exactly those instances. Its placement keeps them or stops the
    newest beyond the space's places, with the event `space.over_limit`,
    as after a rejoin. Nothing is kept or stopped by a timer of its own.
    What cannot be adopted at once (a backend that does not list, a
    database that does not answer) is tried again every 30 seconds; if
    the cleaning member stops first, the next member of its node takes
    the rows.
*   The former holder is refused by an agent only once the new holder
    has taken the row and reached the agent with its higher epoch, not at
    the cleaning itself. Until then a connection the former Hub still has
    open (if it still runs at all) goes on.
*   A gone member's running run moves to the member that cleaned it,
    with its pod's row, in one transaction. Its Hub socket is bound
    again and its new member watches its end. A run that cannot be moved
    then is offered again by the janitor before it would be recorded
    lost; it is recorded lost only when it can no longer be moved.

*   The backend's `max_instances` and `max_memory` are counted from the
    pods' rows of every replica, in the transaction that writes the new
    pod's row: under the space's row, then its placement row, then a
    record of the backend, in that order on PostgreSQL; SQLite has one
    writer and counts in its writer's transaction. Two replicas that
    start pods at once never pass the limits together; a start that finds
    no room is refused with `node.at_capacity` and makes no pod. A
    build's pods and maintenance pods have rows as well and are counted
    the same way, so another replica's pods can make a build, or a
    removal that needs a maintenance pod, wait with `node.at_capacity`.
    Each replica still checks its own budget first, which can only refuse
    earlier. The pods that ran before the upgrade count the memory their
    rows record they were given.

*   The claims of build ids in `kubernetes-envs/` are shared by every
    replica (and by `check`) as equals. A claim is given back under a
    lock of that directory (`claims.lock`, which a replica makes before
    its first give, and again if it is deleted; `check` makes none) that
    each takes, so a claim taken again meanwhile is never removed. A
    replica waits for a lock another holds outside its guarded threads,
    at most 30 seconds, then tries again later: a frozen holder never
    holds those threads. A check or an emptying
    (a maintenance pod that empties a tree as a build's id) names its
    replica, keeps its claim's time fresh every minute while it runs, and
    is left alone by the others until that time is 15 minutes old. The
    lock is the file system's: on NFS it needs the server's locks, which
    the mount checks already require. The clocks of the nodes must agree
    within minutes.

Not yet covered: none of this has been tried on a cluster of several
nodes. Until it
has, run one Hub replica.

### The agent's first certificate, bound to its one-time value

The Hub gives each pod's agent a one-time value in its start arguments
(`--nonce`) and keeps the same value in the instance's row. The agent
makes a key at each start and a certificate that names the instance and
carries a **binding** of the value to that key, never the value itself
(the URI name `openseat:binding:<hex>`). Any party on the path between
the Hub and the agent (the cluster's network, a routed network for a Hub
outside the cluster, a relay) sees the certificate during the
handshake; it learns the binding of the real agent's key, which is of no
use with a key of its own, and cannot make a binding for its own key
without the value.

At first contact the Hub checks the binding against the key the agent
presented, compared in constant time, with the value from its own record
of the pod (which is the value in the pod's start arguments: the pod is
compared with that record before anything secret is sent). A certificate
with another key, another value, another instance or no binding is
refused in the handshake: nothing reaches it. The Hub then pins the
certificate's fingerprint as before, and later connections are checked
against the pin.

The binding is HMAC-SHA-256, keyed with the value's bytes as given in
`--nonce`, over these bytes, written in lower-case hexadecimal. The Hub
makes each value of 32 hexadecimal digits (128 random bits, read whole
from the kernel, or no pod is made); a value that is empty, shorter or
not hexadecimal is never accepted as bound or as an earlier agent's:

| Part | Bytes |
| --- | --- |
| The label `openseat-agent-binding-v1` | 25, ASCII |
| A zero byte | 1 |
| The instance's id's length | 4, unsigned, big-endian |
| The instance's id | UTF-8 |
| The length of the key's SubjectPublicKeyInfo | 4, unsigned, big-endian |
| The certificate's SubjectPublicKeyInfo | DER |

**Agents of an earlier release.** An agent built before this release
carries the value itself (`openseat:nonce:<value>`) and no binding. The
Hub recognises one in the certificate check, before it sends anything,
and:

*   **from outside the cluster** (an entry with `api_server`) refuses it,
    whatever its pod's age, also once its fingerprint is pinned: the pod
    is deleted and the instance ends with `backend.agent_unbound`;
*   **inside the cluster** accepts it only for a pod made by a Hub of an
    earlier release, so that pods that run across the Hub's upgrade are
    adopted. Each pod this release makes is recorded as one whose agent
    must bind (`binds` in the row's record of what was sent); an agent
    without the binding is refused for it with `backend.agent_unbound`,
    and so is a probe pod of `check`, which names the code.

Set `agent_image` to an image of this release or later before the Hub
makes new pods; pods made before keep running until they end.

### The agent's authority while the Hub runs

`openseat-hub rotate-keys --agent-authority` still runs with the Hub
stopped. A running Hub reads the authority once, at its start.

## A Hub outside the cluster (in progress)

**Status: in progress, until piece 6.4-G of stage 6 has run it on a
cluster.** This section grows with the pieces of §10 of the design. What
is built so far (piece 6.4-B) is the Hub's way to the API from an ordinary
host, `check` from there, and `backend sweep` from there, by three keys or
by a kubeconfig (piece 6.4-I); piece 6.4-C
binds an agent's certificate to its one-time value, and a Hub outside
refuses an agent without the binding
([above](#the-agents-first-certificate-bound-to-its-one-time-value));
the lock on the shared volume with its gate, the stand-down of a Hub that
may hold a copy of the state, and `check`'s lines for the Hub's own mount
(6.4-D); and the chart's content-only install for the direct route
(6.4-F, [below](#the-charts-content-only-install)); and the relay, the
way to the agents, the default (6.4-E, [below](#the-relay)). Until the cluster run, a Hub outside is not a supported
installation.

A Hub outside (by `api_server` or by `api_kubeconfig`) serves `kubernetes`
entries only: a configuration with either and an entry of another kind is
refused at load, naming the entry. The helper of the host kinds runs as
root on the data directory, which the root-squashed export for the Hub's
host refuses.

### How the Hub reaches the API

A `kubernetes` entry with `api_server` is served by a Hub outside the
cluster; one without it, from inside, as before
([the keys](./configuration.md#the-keys-of-a-kubernetes-entry)). Every
`kubernetes` entry of a Hub is reached from the same place.

```toml
api_server = "https://192.0.2.20:6443"
api_ca_file = "kubernetes-ca.crt"        # under server.keys_dir
api_token_file = "kubernetes-token"      # under server.keys_dir
```

- **One credential.** With these keys the Hub knows one credential: a
  token over TLS checked against the authority in `api_ca_file`, for the
  name or address in `api_server`. It runs no program for a credential.
  To use a kubeconfig instead, see [below](#by-a-kubeconfig).
- **The token** is of the chart's account for a Hub outside (made by the
  chart's content-only install, piece 6.4-F), which has the content
  namespace's Role and not the Role on the Hub's own pods. Make a bounded
  one (`kubectl create token <account> -n <namespace> --duration=...`),
  write it to a new file of the Hub's user with mode 0600, and rename it
  over `api_token_file`: the Hub reads the file again at each request, so
  the new token is used from the next request and nothing restarts. Renew
  it at half its life.
- **The file is checked at each read.** A file wider than 0600, of
  another owner than the Hub's user, or that is no plain file is not
  read, and the request is not sent: the backend answers
  `backend.runtime_unavailable`, naming the file. At the start the Hub
  refuses.
- **No symbolic links.** The Hub opens `api_token_file` without following
  a symbolic link and without waiting on it, so a link (to a plain file
  or not) and a FIFO are refused like any other file that is no plain
  file. Replace a token by renaming a new file into place, never by
  pointing a link at it.
- **An answer `401`** (a token that ended or was revoked) is an
  unreachable API: nothing is closed, replaced or deleted, and the pods
  keep running.
- **The cluster's name service** (`name_service`, piece 6.4-G). The probes
  of the network (C47) take a pod with the network and a pod without it, and
  the first is the control of the second: it must connect to the cluster's
  name service, or a connection that fails proves nothing. A Hub inside
  reads that address from its own pod's `resolv.conf`. A Hub outside has
  the host's, which is not the pods' (on most hosts it is a local resolver
  on the host's loopback, which no pod reaches), so it is the entry's key:
  `name_service = "10.43.0.10"`, the first `nameserver` of a pod's
  `resolv.conf` (`kubectl -n kube-system get service kube-dns`). Without it
  `check` says so as a problem, `network_policy` and `peer_isolation` stay
  pending, and every deployment is refused with
  `isolation.protection_missing`. `api_server` is likewise probed as a pod
  would reach it: name the API's address that the pods can reach (the
  node's), not the host's loopback.
- **A Hub outside is no pod.** It records no pod of its own, proves no
  succession by a pod, and computes no Traefik value of a replica; pod
  variables set in its environment are said in the log and not used. On
  SQLite, the rule that only one pod may mount the database's volume
  (`accept_shared_volume_risk`) does not apply to it, at its start or in
  `check`.
- **Kubernetes 1.28 or later**, as for the chart (which needs 1.30):
  `check` from outside asks who the token is for by a
  `SelfSubjectReview`, which older clusters do not serve.

### By a kubeconfig

In place of the three keys, an entry may name a kubeconfig (piece 6.4-I,
C98); the three keys are refused beside it:

```toml
api_kubeconfig = "kubeconfig"   # under server.keys_dir
api_context = "openseat-hub"    # optional: the file's current-context
```

- **The file** is the Hub's user's, of mode 0600 or narrower, and no
  symbolic link, as `api_token_file` is. It is judged at every request
  (otherwise nothing is sent: `backend.runtime_unavailable`, naming the
  file) and read again when it changed (its inode, size or times), so a
  kubeconfig renamed into place, or a switch of its `current-context`, is
  followed from the next request. At the start a file the Hub would not
  use refuses the start, with the reason.
- **What is used**: the context named by `api_context`, else the file's
  `current-context`; its cluster's `server` (`https://<host>:<port>`, with
  no path, as `api_server`), `certificate-authority` or
  `certificate-authority-data` (one is required: the API is checked
  against a named authority, never the host's) and `tls-server-name`; its
  user's `token`, `tokenFile`, `client-certificate(-data)` with
  `client-key(-data)`, or `exec`. Exactly one credential. Paths are
  relative to the kubeconfig's directory, as kubectl takes them. A token
  file and a client key file are judged as `api_token_file` is. The
  context's `namespace` is not used: the entry's `namespace` is.
- **What is refused**, each with its reason: `auth-provider` (deprecated
  and removed from kubectl: use the provider's `exec` plug-in),
  `insecure-skip-tls-verify: true`, `proxy-url`, a user name and password,
  impersonation (`as`, `as-groups`, ...), and any field of the chosen
  context, its cluster, its user or its plug-in that the Hub does not
  know: an unknown field may change what is trusted. A proxy is refused
  because the Hub talks to the API directly and a proxy would be a party
  between them trusted with the credential: route the Hub's host to the
  API instead. YAML aliases and more than one document are refused too;
  kubectl writes neither.
- **A credential plug-in** (`exec`, `client.authentication.k8s.io/v1`, or
  `v1beta1`, which answers in the same form) runs as the Hub's user, with
  its input closed, with at most 30 seconds before it is stopped (its
  whole process group), and with an environment of `PATH` and `HOME`,
  the plug-in's own `env` list and `KUBERNETES_EXEC_INFO` (which says the
  run is not interactive, and holds the cluster's server and authority
  with `provideClusterInfo: true`). A command with a `/` is relative to
  the kubeconfig's directory; a bare name is found on `PATH`.
  `interactiveMode: Always` is refused: nobody is there to answer it.
  Log in once where the plug-in keeps its own session, as the Hub's user.
- **Its answer** is a token or a client certificate. It is kept until its
  `expirationTimestamp` less 60 seconds, or, without one, until the API
  answers `401`; after a `401` the plug-in runs again for the next
  request. A credential that has already ended is not used. A plug-in that
  failed is not run again for five seconds. Its standard output is never
  logged nor quoted; its standard error is quoted in the error only, at
  most 512 characters on one line, with every word that may be a secret
  replaced by `[redacted]`.
- **`check` and `admin status`** name the context, the server and the
  credential's kind (on `admin`'s `API credential (kubeconfig):` line),
  and its end: a token's `exp`, a client certificate's `notAfter`, or the
  plug-in's `expirationTimestamp`. A token or a client certificate the
  operator renews has the thresholds of a token file (a warning below
  seven days, a problem below one); a plug-in's credential is renewed by
  the Hub, so its end is shown and not judged. `admin status` runs no
  plug-in: it shows the end the plug-in last gave this Hub.

### What `check` adds from outside

`openseat-hub check` reaches the API as the Hub does, by the entry's keys,
wherever it runs. It examines what it examines inside, and adds a section
"the Hub outside the cluster":

- **The kubeconfig**, for an entry with `api_kubeconfig`: its context,
  its server, its credential's kind and end ([above](#by-a-kubeconfig)).
- **Who the token is for**, by a `SelfSubjectReview`
  (`authentication.k8s.io/v1`, which needs Kubernetes 1.28 or later; the
  chart's own minimum, 1.30, has it): a service account, not of the
  content namespace, and the one the content namespace names in its
  annotation `openseat.io/hub-account`. Where the namespace names none (a
  chart before 6.4-F), the account is shown with a warning. Where the
  annotation names something that is no service account, `check` warns,
  does not compare the token with it, and asks the own-pod right below of
  the token's own account. A person's or an administrator's credential
  fails.
- **The rights**, as inside, with the Hub's own namespace taken from that
  account and the right to `get` the Hub's first replica by name (the
  own-pod Role of a Hub inside) among those that must be refused. An
  administrator's token is allowed what must be refused, and fails.
- **The token's life**, read from its claims without judging its
  signature: a warning below seven days, a problem below one.
  `openseat admin status` and `openseat admin backends` show the same end
  with the same levels on the backend's `API token:` line, and `admin
  status` lists a token below seven days, or one whose file cannot be
  read, among its warnings.
- **The clock**: the Hub's clock against the API's `Date` header. The
  header is to the second, so `check` allows the request's own time plus
  two seconds, and fails beyond it. A request that took more than a
  second compares nothing: `check` says the comparison is not
  conclusive, with a warning, and does not widen the allowance.

It also adds the lines of `hub.lock` and of the Hub's own mount (below).
The way to the agents is a section of its own ([the relay](#what-check-says-of-the-relay) for `agent_route = "relay"`).

### The relay

`agent_route = "relay"` (chart `outside.route: relay`, C85, C87, piece
6.4-E) is **the default** way for a Hub outside the cluster to reach its
agents; `agent_route = "direct"` (chart `outside.route: direct`) is the
other. With the direct route the Hub's host needs a route to every pod's
address; with the relay it needs a route to one address, the relay's
Service.

**Upgrading from a preview in which the default was `direct`.** An entry of
a Hub outside (`api_server` or `api_kubeconfig`) that names neither
`agent_route` nor `relay_address` no longer loads: the Hub refuses to start,
and `check` and `outside-values` refuse the file, with a message that says
the default is now the relay, names `relay_address`, and says that
`agent_route = "direct"` keeps the old way. To go on as before, add that one
line to the entry and set `outside.route: direct` in the chart's values (the
chart's own default is now `relay`; a release whose values leave the route
out would ask for the relay's installation id, ranges and authorities, and
refuse to render without them). To take the relay, make its values with
`openseat-hub kubernetes outside-values` (it now prints the relay's;
`--route direct` prints the direct ones), upgrade the release, and write the
relay's address as `relay_address`. An entry that says `agent_route`
explicitly, and a Hub inside the cluster (which always dials the pods), are
as they were. `check` says in its section which route is in use and, for
`direct`, that the relay is the default.

The relay runs
in the Hub's namespace as the agent's image (`openseat-agent relay`), two
replicas behind a Service, with a disruption budget of one.

What a relay does, and nothing else:

- It takes a TLS 1.3 connection and accepts only a Hub's member certificate:
  signed by an authority of `outside.relay.hubAuthorities`, for
  `clientAuth`, of this installation (`outside.installation`), not older
  than seven days. It has the agent's limits on connections that have not
  finished their handshake: 512 in all and 256 from one source (not the
  agent's 16 and 4: every link of the Hub comes from its one address); the
  oldest is closed to make room.
- The Hub sends one request on the connection: `open` an address and port
  with an instance id. The relay refuses a port other than the agent's, an
  address that is loopback, link-local, unspecified, multicast or
  broadcast, one in `outside.serviceRanges` or `outside.nodeRanges`, and
  anything outside `outside.podRanges`. Each refusal has a code
  (`relay.port`, `relay.address_class`, `relay.service_or_node`,
  `relay.outside_pod_ranges`, `relay.unreachable`, `relay.bad_open`,
  `relay.bad_target`, `relay.busy`) that the Hub shows in the error.
- On success it answers `opened`, with the fingerprints of the Hub
  authorities it holds, and copies bytes both ways until either side ends.
  One TCP connection is one link. It logs one line per connection (the
  Hub's address, the pod, the instance, the bytes each way and why it
  ended). A frame `list` instead of `open` returns the authorities it
  holds and opens nothing; `rotate-keys` uses it.

The Hub's TLS with the agent runs **inside** those bytes: the Hub checks
the agent's certificate, its pin and its binding of the one-time value
(C86), and the agent checks the Hub's. The relay holds no key of either,
so it cannot speak as the agent or as the Hub. The Hub does not
authenticate the relay: what a hostile one can do is refuse, drop or delay
a link. Its list of authorities in `opened` is advisory.

The entry:

```toml
agent_route = "relay"                 # the default of a Hub outside; "direct" keeps the pods' own addresses
relay_address = "192.0.2.30:30444"    # the Service as the Hub's host reaches it: an address and a port, no name
# relay_connect_timeout = "10s"       # for the relay's answer to a request to open; at most 120s
```

The chart (`outside.enabled`, `hub.enabled: false`, and `hubAddresses` as
for the direct route):

```yaml
outside:
  enabled: true
  route: relay
  hubAddresses: ["192.0.2.20"]        # the Hub, as the relay's network rule sees it
  installation: "..."                 # the Hub's installation id
  podRanges: ["10.42.0.0/16"]
  serviceRanges: ["10.43.0.0/16"]
  nodeRanges: ["192.0.2.0/24"]
  relay:
    hubAuthorities: |                 # the certificates of the Hub's authorities, PEM
      -----BEGIN CERTIFICATE-----
      ...
    replicas: 2
    service: {type: NodePort}         # or LoadBalancer; externalTrafficPolicy is always Local
```

`openseat-hub kubernetes outside-values [--route direct] --hub-address ADDR
--pod-range CIDR --service-range CIDR --node-range CIDR` prints these values from the entry,
reading the installation id from the database and the authorities from the
keys directory (what it cannot read is a comment that says so).

What the chart makes for it:

| Part | What it is |
| --- | --- |
| Deployment `<fullname>-relay` | The agent's image by digest (`content.agentImage`), `relay --config-dir ... --listen 0.0.0.0:7444 --agent-port 7443`. Restricted pod security, read-only root file system, no capabilities, `RuntimeDefault` seccomp, requests 100m and 64Mi. Two replicas, spread over nodes, replaced one at a time (`maxUnavailable: 1`, `maxSurge: 0`). A changed authority or range list restarts them. |
| ConfigMap `<fullname>-relay` | The installation id, the authorities and the three range lists, as files. The relay refuses to start without all of them. |
| ServiceAccount `<fullname>-relay` | No token mounted and no Role or binding: the relay asks the cluster for nothing. |
| Service `<fullname>-relay` | `NodePort` or `LoadBalancer` on `network.relayPort` (7444), with `externalTrafficPolicy: Local`. |
| PodDisruptionBudget | One replica may go. |
| NetworkPolicy `<fullname>-relay` | In only from `outside.hubAddresses` on the relay's port; out only to the content namespace's pods on the agent's port. |
| The content namespace's base rule | Admits the relay's pods (by label, in the Hub's namespace) on the agent's port **instead of** `hubAddresses`. The Hub's own addresses are still kept out of reach of open pods. |

Things to know:

- **The source address.** The relay's rule admits the Hub's address, so the
  Service must keep it: `externalTrafficPolicy: Local` does on a NodePort,
  and on a load balancer that passes the client address. A load balancer
  that proxies the connection shows the relay its own address; then name
  that address in `outside.hubAddresses`, and know that the rule no longer
  selects the Hub (the Hub's certificate is what the relay accepts).
- **Replacing a relay replica ends the links through it.** Each link is one
  TLS connection over TCP; a rolling update ends those through the replica
  being replaced, and the Hub reconnects on its own. A mass reconnect is
  queued at the Hub (16 connections to the relay are opened at a time) and
  the relay holds up to 256 handshakes pending from one source and 512 in
  all (`--max-pending-per-source`, `--max-pending`), since every link comes
  from the Hub's one address. A relay that holds as many connections as it
  takes answers `relay.busy`, which the Hub reports as busy.
- **The Hub names one address, and a NodePort has no failover.** With
  `externalTrafficPolicy: Local` a node answers only when a relay pod runs
  on it, so with a `NodePort` Service the second replica is no failover for
  a `relay_address` that is one node. Use `service.type: LoadBalancer`
  (which sends to the nodes that have a replica), or keep a replica on the
  node the Hub targets:

  ```yaml
  outside:
    relay:
      nodeSelector:
        kubernetes.io/hostname: node-1   # the node of relay_address
  ```

  `outside.relay.affinity` takes a full `affinity`, and
  `outside.relay.imagePullSecrets` the names of Secrets in the Hub's
  namespace to pull the agent's image with.
- **At most four authorities** in `outside.relay.hubAuthorities` (the most
  the Hub keeps); the chart refuses more and the relay does not start
  with them.
- **Rotating the agents' authority** (`rotate-keys --agent-authority`): the
  relay lists the authorities it was started with. Step 2 asks the relay for its list
  (no pod is opened, so no instance is needed) and is held back with an
  error that names `outside.relay.hubAuthorities` while the relay does not
  list the new authority or cannot be asked; add the new certificate to the value, upgrade
  the release, and run step 2 again. `--force` goes on regardless, saying so
  in the output. The list is advisory (the relay is not authenticated), so
  it is a check against forgetting, not a protection.
- **Ranges.** The pod range must be what the cluster really uses; a pod
  outside it is unreachable by the relay and so by the Hub.
- **`LoadBalancer` needs a load balancer.** On a k3s whose service load
  balancer is off (`--disable servicelb`) the Service stays `<pending>` and
  nothing answers on its port. Use `type: NodePort`, give it a fixed
  `nodePort` (`outside.relay.service.nodePort`), and write
  `relay_address = "<node address>:<nodePort>"`.
- **What the first cluster run showed** (one-node k3s with kube-router, a
  `NodePort` Service, two relay replicas on the one node). The relay's pods
  ran under restricted pod security. `check` from the Hub's host showed the
  relay, got the three refusals with the codes above, and reached the
  agents of all five probe pods through it. A deployment, a one-off run and
  a space that speaks the Hub socket worked through it. The Hub holds one
  link for each running instance; both of two instances' links went to the
  same replica, and `kubectl rollout restart` of the relay ended them, and
  the Hub opened new ones (none of the original connections survived)
  within the next seconds; a request in flight at that moment can time out.
  Whether links survive behind a real load balancer was not tried: with
  several nodes and `externalTrafficPolicy: Local` the links through the
  replicas on the other nodes are not touched by a rolling update of one.
  On kube-router a connection that starts on the node itself (the Hub's
  host being the node) reaches the agent's port whatever the rule says; the
  rule is shown by pods of the Hub's namespace that are not the relay, and
  by pods of other namespaces, which are refused.

#### What `check` says of the relay

From outside with `agent_route = "relay"`, the section "the Hub outside the
cluster" shows the relay's address and says the Hub's TLS with each agent
is end to end. It asks the relay to open, and expects it to refuse, `127.0.0.1`,
the API server's address and the name service's address on the agent's port.
Only a refusal by the relay's own target checks (`relay.address_class`,
`relay.service_or_node`, `relay.outside_pod_ranges`, `relay.port`) is as it
must be; `opened`, or any other refusal (`relay.unreachable`, `relay.busy`),
is a problem. The check pods are reached through the
relay: where a pod cannot be reached through it, that is a problem. The
source address the relay's rule sees on a load balancer cannot be seen from
the Hub and is said as not verified.

#### What the relay costs (U-E11)

*(Stage 6, piece 6.4-E; C85, C95, C106, C107.)* C95 asks of a Hub outside,
before it leaves preview, the relay's latency and throughput against the
direct route, a WebSocket held for an hour, and a relay replica deleted
under traffic. This is one run of them, made when the relay became the
default.

**The rig, and what it cannot show.** One machine did everything: a one-node
k3s 1.37 with kube-router (no service load balancer: the relay was a
`NodePort` with `externalTrafficPolicy: Local`, two replicas, both on the
node), an NFS 4.2 export served by the same machine, PostgreSQL 18 on a Unix
socket, the Hub as a systemd unit of a user outside the content ranges
(release build of this tree), and the load generator (`oha` 1.17, and two
small Python programs for the WebSocket and the steady traffic, which are in
the repository: `tests/cluster/kubernetes/relay-ws-hold.py` and
`relay-steady-probe.py`; the application is `relay-fixture/`, deployed after
`uv lock` as a space of type `fastapi`, which serves any ASGI application
with uvicorn: the fixture uses no framework). Six virtual cores for all of
it. The application is the smallest ASGI program (uvicorn, one instance, 100
slots): a short answer, a streamed answer of a given size, an upload that is
read and counted, and a WebSocket that echoes. The same release served both
routes in turn: `agent_route = "direct"` and the chart's direct values, then
the entry without any route key but `relay_address` and the chart's relay
values (the Hub stopped and started between them; the instance went on, and
the Hub adopted it). The Hub's address, the relay and the pod were all on one
host, so **the "network" between them is the machine's own: loopback and a
bridge, with no wire, no real latency, no loss and no limit but the CPU.**
The numbers say what the relay adds in work and in copies; they do not say
what it adds across a network, where a wire or a load balancer in the path
would add its own latency and cap the throughput before the relay's copy
does.

The two programs use the Python standard library only. Each prints its usage
and exits with 2 when an argument is missing. The bearer token is not an
argument, which `ps` would show: it is read from the environment variable
`OPENSEAT_RELAY_TOKEN`, or from the first line of the file that
`OPENSEAT_RELAY_TOKEN_FILE` names.

```text
export OPENSEAT_RELAY_TOKEN_FILE=~/relay-token
python3 relay-ws-hold.py HOST_HEADER PORT PATH DURATION INTERVAL LOG
python3 relay-steady-probe.py HOST_HEADER PORT PATH RATE DURATION THREADS OUT
```

**Latency** (a request to the instance through the Hub; milliseconds; the
median of the runs; "n" is all requests of the runs):

| Load | Route | n | p50 | p95 | p99 |
| --- | --- | --- | --- | --- | --- |
| 1 connection, as fast as it goes | direct | 9,000 | 1.79 | 2.49 | 3.41 |
| | relay | 9,000 | 2.17 | 3.12 | 4.17 |
| 1 connection, 150 a second | direct | 6,000 | 2.20 | 3.29 | 4.74 |
| | relay | 6,000 | 2.54 | 3.59 | 4.66 |
| 16 connections, 400 a second | direct | 16,000 | 1.86 | 2.68 | 3.69 |
| | relay | 16,000 | 2.19 | 3.32 | 4.56 |
| 16 connections, as fast as they go | direct | 30,000 | 10.95 | 17.96 | 21.57 |
| | relay | 30,000 | 10.87 | 17.67 | 21.52 |

Every request was answered `200`. At a fixed rate the relay adds about 0.3
to 0.4 ms at the median. At the 99th percentile it adds 0.76 ms with one
connection going as fast as it can and 0.87 ms with 16 at 400 a second; at
150 a second on one connection the relay's 99th percentile (4.66) was a
little below direct's (4.74), which is within the runs' spread; one connection going as fast as it can does 534 requests a
second direct and 440 through the relay. With 16 connections going as fast as
they can, the one instance is the limit (about 1,370 requests a second on
both routes), and the two are the same within the runs' spread: there the
application, not the route, is measured.

**Throughput** (100 MB, 104,857,600 bytes, streamed by the application or
sent as the body of a `POST` the application reads; decimal MB a second;
the median of the runs):

| Load | Direction | direct | relay | relay / direct |
| --- | --- | --- | --- | --- |
| 1 request at a time (12 requests) | download | 117 | 77 | 0.66 |
| | upload | 184 | 107 | 0.58 |
| 4 at a time (8 requests; the run's aggregate) | download | 139 | 88 | 0.63 |
| | upload | 204 | 129 | 0.63 |

Downloads and uploads were separate runs. All answered `200`, the upload counted at 104,857,600 bytes. On this
machine the relay carries a bulk transfer at about 58 to 66% of the direct
route's speed: an extra process, an extra loopback connection, and two
copies of every byte through user space, which the CPU pays for, not a wire.

**The relay's own cost**, from the container runtime's counters over each
load (the replica that held the Hub's links; the other replica stayed at
0 CPU and 0.5 MiB):

| Load | CPU of the relay replica | its memory (peak) | Hub CPU, memory | the application |
| --- | --- | --- | --- | --- |
| idle | 0.00 core | 1.0 MiB | 0.00, 81 MiB | |
| 16 connections, small requests, 20 s | 0.37 core | 1.8 MiB | 1.00 core, 81 MiB | 1.00 core (its limit) |
| 8 downloads of 100 MB, 4 at a time | 0.50 core | 1.9 MiB | 0.77 core, 81 MiB | 0.10 core |
| 8 uploads of 100 MB, 4 at a time | 0.49 core | 1.7 MiB | 0.62 core, 83 MiB | 0.70 core |

A relay replica copying about 90 to 130 MB a second in each direction used
half a core and under two MiB. One replica held all the Hub's links in every
run (the Hub holds one link for each running instance, and a connection to a
`NodePort` with `Local` goes to a pod on the node it reached), so the second
replica is for replacement, not for sharing the load. The Hub's own
figures are for the relay route; they were not measured on the direct route.

**A WebSocket held for an hour.** One WebSocket through the Hub and the
relay, from 02:29:00 to 03:31:01 (3,721 s), a text message of its own every
30 s that the application echoed: 124 messages, all echoed, none lost, none
out of order; round trip 0.91 ms at the least, 1.60 ms at the median, 5.85 ms
at the most. The Hub also carried the benchmarks above (about ten minutes of
heavy traffic) during that hour, and the socket was not touched by them. It
did not drop, and nothing in the Hub's or the relay's log said anything of it.

**A relay replica deleted under traffic.** 20 requests a second (new
connection each, 1,800 over 90 s), and at the 30th second one replica was
deleted with `kubectl delete pod`; the replica that held the links was told
apart from the other by the established connections in each pod's network
namespace.

| What was deleted | Failed of 1,800 | What the clients saw | The pair of replicas again |
| --- | --- | --- | --- |
| the replica with the links, graceful (2 runs) | 0, 0 | slowest request in the next 10 s: 34 ms, 14 ms | ready 1.1 s, 2.2 s after |
| the replica with the links, `--grace-period=0 --force` (2 runs) | 0, 0 | the requests that began in the first 150 ms waited about 5.0 s (the longest 5.01 s and 5.03 s), then were answered `200` | ready 1.6 s, 1.7 s after |
| the other replica, forced | 0 | 9 ms | 1.6 s |

So steady traffic lost nothing, and the worst case was a stall of about
five seconds with a replica killed without a grace period. That is
consistent with the Hub's five-second connect wait (a new connection to the
relay's port while the Service still named the pod that was gone); it was not
separated further. A **request that is in flight when the
replica that carries it ends does fail**: a 2 GB download cut five seconds
in ended with curl's exit 18 at 401,856,640 bytes, and a **WebSocket on that
replica is closed** (the Hub's end saw the peer close; in both in-flight runs it ended
at the second of the deletion). The download was in flight in the second of
those two runs only (in the first, a fault of the script let it finish before
the deletion; only its WebSocket was cut). In that second run the first
request after was answered in 2.2
s (the Hub opening its link again, now to the new replica), and the next
ones as before. Applications that hold a WebSocket must reconnect, as they
must when the Hub restarts.

**What the comparison shows.** For ordinary requests the relay is cheap: a
third of a millisecond at the median on a request of two milliseconds, no
difference where the application is the limit, half a core and a couple of
MiB for what the application can serve. For bulk transfers it costs about
34 to 42% of the direct speed on this rig, because every byte is copied once
more in a user-space process. Losing a replica costs the links through it:
nothing for idle ones, the transfers and sockets in flight for busy ones,
and, for a replica killed hard, a few seconds before the next request.
What it buys is the point of the route: the Hub's host needs one address and
no route to the pods, and the Hub's TLS to each agent is unchanged (no
middlebox holds a key). That, and not speed, is why it is the default.

**What this run did not show.** A cluster with more than one node, a real
network (the latencies and the loss of a wire; the MTU of an overlay), a
load balancer in front of the relay (a proxying one changes the source
address the relay's rule sees; failover between nodes, which a `NodePort`
with `Local` does not give), more than one instance and many links at a
time, a WebSocket held longer than an hour or with more traffic on it, the
direct route's Hub resource use, a Hub host that is not a node (the
export's `secure` and root squashing for the Hub's own address, which this
rig, with the Hub on the node's own machine, had to turn off: U-E11 still
owes that run), and the cost of the TLS inside the link on
its own (it is the same on both routes). The figures are those of one run
each, on a machine whose six cores the Hub, the relay, the application and
the load generator shared.

### The Hub's own mount of the shared volume

The Hub's host mounts **the same NFS export** that the content namespace's
persistent volume names, **at the same path** as `server.data_dir`. The
layout of the volume and its sub-paths are unchanged; the Hub is one more
client, as a second node is.

- **Mount options**: `vers=4.2,hard,nosuid,nodev`, as the persistent
  volume's, with the locks on the server (no `nolock`, `local_lock=none`).
- **The export for the Hub's host**: `secure` and `root_squash`. With
  `AUTH_SYS` (`sec=sys`), **root on the Hub's host can read and write every
  space's files**: it can become any user id, and root squashing does not
  stop that. The host is as trusted as a node and as the Hub itself. Where
  the network between the host and the server is not your own, mount with
  Kerberos (`sec=krb5i` or `sec=krb5p`), or through a tunnel.
- **The Hub's user** is in neither `space_uids` nor `build_uids`, and is a
  member of the volume's group with that group's number on the host. The
  host has no account in either range.
- **The NFS client**: `recover_lost_locks` must be 0, which is the default
  (`/sys/module/nfs/parameters/recover_lost_locks`; set
  `options nfs recover_lost_locks=0` if it is not). With 1 the client
  takes a lost lock back silently after the server's lease ran out, while
  another Hub may have held it.
- **The NFS server's lease** must be at least **90 s** (on a Linux server,
  `/proc/fs/nfsd/nfsv4leasetime`; 90 is the default).

`check` reads the Hub's own mount table and says, each on its own line:
an NFS mount that is not `vers=4.2`, not `hard` (or `soft`, `softerr`),
without `nosuid`, without `nodev`, or with locks kept on the host
(`nolock`, `local_lock=` other than `none`) is a problem; `sec=` is shown,
and `sec=sys` is a warning; `recover_lost_locks` other than 0, or not
readable, is a problem. The lease and the other host are said each time as
not verified: `check` cannot read either. `secure`, `root_squash` and who
has root on the host are preconditions, not verified.

### `hub.lock`: one Hub per installation's state

A Hub with a `kubernetes` backend takes **`hub.lock`** at the root of its
data directory (the shared volume) before it opens its database, and holds
it for its life. A Hub on SQLite, outside or inside, takes it **exclusive**.
A Hub on PostgreSQL takes it **shared**: the replicas of a Hub inside, and,
since 6.4-J, the members of a PostgreSQL installation outside. A Hub that
cannot take it refuses to start, names the file and what its holder wrote
there (its member and its process), and says to stop the other Hub first.
So a Hub on SQLite never runs beside another Hub on one volume, and a Hub
outside never runs beside a Hub inside. How members outside share it, and
what stops a copy, is [below](#several-hubs-outside-the-cluster-the-fence-at-the-api).

The lock is the fence between **copies of the Hub's state**: a second
host started from a backup or a copied state directory while the first
still runs. Epochs alone do not fence two copies: each copy takes an epoch
above its own rows and the clock, and they would overtake each other at
every pod. The lock is not the fence between the members of one database,
which the database fences; and where the lock is not enough (a copy that
was stopped and is started again, a host that kept running while cut off),
the fence at the API below is.

An NFS 4 lock is leased: a host cut off from the server loses it after the
server's lease time, and another Hub may then take it. So:

- **The Hub confirms the lock every 5 s**: a write of a few bytes and a
  sync on the lock's own descriptor. Once the NFS client has lost the
  lock, that write fails (`EIO`). A confirmation counts from the moment it
  was **issued**, on the machine's clock since boot (`CLOCK_BOOTTIME`), not
  from when it completed.
- **The gate.** Every action that changes the installation begins only
  while the last confirmation that succeeded was issued less than **20 s**
  ago, and is asked again when its work begins (a job that waited in a
  queue, or a thread that was started for it, asks once more as its first
  step). It is asked of:
  - every create, delete and other change asked of the cluster's API, each
    with a **10 s** deadline cut further to end inside the window (reads
    keep their 30 s, and a new connection has 5 s of either; a dry run and
    a review change nothing and are not gated), made by this Hub's own
    client or by the machine of the backend, **the probe and check pods
    included**;
  - the requests to an agent that change its pod (`env`, `stop`, `finish`,
    the authority it trusts) and the `hello` of a connection, which raises
    the agent's highest epoch: each is asked of the gate right before its
    bytes are written, after any wait for the connection;
  - every call of the Hub that makes, changes or removes something on the
    data directory: the guarded calls of the volume, the trees the
    `kubernetes` kind removes, copies and takes, the run's log, the
    directories of the probe pods, the directories of builds, runs and
    environments, and the writing of an upload. Reads are not gated.
  A hard mount that stops answering makes the confirmations wait, so the
  last success ages and the gate shuts by itself. While it is shut,
  `admin status` says so among its warnings, and it answers at once:
  it makes no read of the volume then. The `hub.lock:` warning says since
  when and why, as the Hub's log does, and a `status:` warning says what
  is not read and lists what is shown as unknown. What is of the volume:
  the database, when it is the SQLite file and that file is under the data
  directory (with `server.state_dir` elsewhere it is read as usual); the
  notes that a `podman` backend keeps in files of the data directory (a
  `kubernetes` backend keeps its notes in the database, so a Hub with
  `kubernetes` backends only says nothing of them); and the credential
  files and the tool (uv) when their paths are under the data directory.
  The answer's `unknown` names the parts (`database`,
  `versions.uv`, `backends`, `warnings`), and the CLI and the dashboard
  show them as unknown and never as absent. The check of the caller's
  token before the handler reads the database too: with the database on
  SQLite under the data directory it is bounded by `access.fetch_timeout`
  (2 seconds unless set; no limit by default with PostgreSQL). A read that
  does not answer in time is as a database that is down: a token whose
  cached entry is past `access.cache_ttl` but within `access.max_stale`
  is let in on it (so a token revoked through another node can still be
  admitted here for up to `access.max_stale`; one revoked through this
  node has no entry and is refused) and a token with no entry is refused
  as unavailable, never admitted; the write of a token's last use is made
  on a task of its own. While the gate is open the answer's reads of the
  database (on one task; each read within 2 seconds of the one before
  making progress, all within 10 seconds), of the notes, of the credential
  files and of uv each wait that long at most: one that does not answer
  leaves its part unknown, with a `status:` warning that names what was
  not read (`the database`, `the notes the backends keep on the data
  directory`, `the credential files of the backends`, `the tools whose
  version is shown`; never a path) and says it did not answer within the
  limit (or that reading it failed). A read cut off is left to end on its
  own task, and no other read of its kind begins until it has; reads that
  end in time never hold each other up, and a part that answered is shown
  whatever another did. The memory total comes from the specs the
  dispatcher holds, not from the database. Asking for the status takes no
  lock of the Hub and writes nothing (it does not make a space's place).
  `GET /api/v1/admin/backends` (`openseat admin backends`) is bounded the
  same way, with the same limits and the same gate: its reads of the
  database and of the credential files wait at most as above, and nothing
  of the volume is read while the gate is shut. A part not read is shown
  as unknown (state `unknown`, no spaces or instances counted, no token)
  and named in the field `unknown` of the entry it concerns (`database`,
  for every entry: the state, the spaces, the instances and when the
  protections were recorded; `api_token`, for the entry whose credential
  file was not read: no other entry is marked), with why in `unknown_why`
  (its role and the cause, never a path); the CLI says `NOT READ`, and the
  dashboard shows Unknown. While `database` is named the list may also
  lack the entries the database records and the configuration no longer
  has (state `missing`), which only the database tells; `admin status`
  says the same with its part `backends`, which is also where it counts
  the credential files (the list names them `api_token` because it names
  the part of an entry). The reads of the credential files take 10
  seconds in all, in `admin status` too; the rest are not made. A read of
  the credential files that is cut off holds back the later reads of its
  kind, so entries after it are unknown too. It shares the kinds of read
  with `admin status`, so a read of the database that is cut off holds back
  the next of either until it has ended. An error that the database itself
  answers is still the answer's error.
  **What is outside the gate**:
  the work that the helper-based kinds (`podman`, `systemd`) do on their
  own directories (a Hub outside serves `kubernetes` entries only), the
  `backup` and `db copy` commands, and the steps inside an environment
  build once it has begun.
- **A lock found lost ends the Hub** (exit status 75): it is never taken
  back, by the Hub or by the client. The service manager may start it
  again, and the new start takes the lock or is refused. A Hub that lets
  the lock go (its end) shuts the gate first.
- **The server's lease must be at least 90 seconds** (the NFSv4 lease time
  of the server, `/proc/fs/nfsd/nfsv4leasetime` on Linux, whose default is
  90: do not lower it). `check` cannot read it and says so each time.
- **`recover_lost_locks` must be 0** on the Hub's host: the NFS client's
  module parameter `nfs.recover_lost_locks`, whose default is 0. With 1 the
  client takes a lost lock back silently after the lease, which would let a
  Hub that was cut off believe it still holds it. `check` reads it and
  fails otherwise.
- The export needs **`secure`** ([above](#the-hubs-own-mount-of-the-shared-volume)),
  and Kerberos (`sec=krb5i` or `krb5p`) is recommended: the lock and the
  files are only as trustworthy as the clients the export admits.
- **What a lease of at least 90 s buys**: whatever the Hub *begins* inside
  the 20 s window of a confirmation the server accepted begins inside a
  lease that cannot have run out. It does not bound what the Hub has
  already sent. A request to the API whose time-out passes is closed (its
  connection is dropped and not kept, and TCP_USER_TIMEOUT of 10 s on the
  API's sockets ends one whose bytes the peer does not acknowledge), but
  the time-outs count on the runtime's clock, `CLOCK_MONOTONIC`, which
  stands still while the host is suspended, and a call on the volume that
  began inside the window can stall on a hard mount and reach the server
  after it. Such a request or call, already in flight, is closed only by
  fencing the host ([below](#fencing-the-old-host)).

### Several Hubs outside the cluster: the fence at the API

*(Stage 6, piece 6.4-J; C96 (3), C82-C107.)* Several Hubs may run outside
the cluster on **one PostgreSQL database** and one volume, as the replicas of
a Hub inside do. Three things make that safe, and a fourth, the fence, makes
a stale copy harmless to the pods.

**The lock has a scope, and admission.** `hub.lock` is the lock of the
*installation*: a Hub on SQLite takes it exclusive, and the replicas of a
Hub inside on PostgreSQL take it shared. A member outside on PostgreSQL takes
the lock of its **copy** instead: `hub.lock.outside`, shared among the
members. `hub.lock.copy` records the id of the copy that runs: a digest of
the database's kind, host (lower case), port, name and schema **and of the
server's `system_identifier`** (`pg_control_system()`, read on a connection
of its own before the lock; any role may call it unless an administrator
revoked that, and then the Hub refuses the start naming the `GRANT EXECUTE`
it needs), so that a database **logically** restored (`pg_dump`, `db copy`)
into another cluster under the same name is another copy. A **physical**
restore (`pg_basebackup`, point-in-time recovery, a volume snapshot, a
promoted standby) keeps the `system_identifier` and is taken for the **same**
copy: it is caught only by `hub.lock` and by fencing the host (C97).
All files have fixed names; no directory is listed (an NFS client may show a
stale listing).

Every Hub that takes a lock first takes **admission**, `hub.lock.admit`
exclusive, and keeps it until it has settled its epoch. Under it, and only
under it, a Hub reads the record, probes the other scope's file (a
non-blocking exclusive lock, let go at once: a file that does not exist is
free, and any error but "held" or "free" refuses the start and names the
error), finds out whether it is **alone** (its own file is free) or
**joins** others, writes the record when alone, and takes its own file. A
lock is never converted between modes. So Hubs that start together start one
after another: the first is alone, computes its epoch and raises the floor
(below) before the next computes its own. A Hub that cannot be admitted in
two minutes refuses, naming the holder. So:

- members outside that name one database alike, on one server, share the
  lock of their copy;
- a Hub on SQLite, a Hub inside and a member of **another copy** (the
  record names another id while a member of the recorded one holds the
  shared lock) are refused, in whichever order they start. Two spellings of
  one database (another host name) are two copies and are refused too: that
  is the safe direction, and the fix is to spell it alike. A record whose
  copy has no member is stale and is overwritten by the Hub that is alone;
- a Hub inside on PostgreSQL still takes `hub.lock` shared, takes admission
  and probes `hub.lock.outside`, so it is refused beside members outside and
  they beside it. A Hub of release 6.4-D inside takes no admission and
  probes nothing of 6.4-J; two checks of the members outside keep it away.
  **On the same database**, a member outside records its use of the database
  at its start (`schema_migrations`, a number far above the migrations and
  a serial no binary reaches, written by members outside only, so that
  inside Hubs are upgraded as before): every Hub of 6.4-D finds a migration
  it does not know, of a release more than one ahead, and refuses the
  database (C104 (4)). **On another database on the same volume**, each
  confirmation of a member outside (every 5 s) also looks, under admission,
  at `hub.lock`: if it is held, the member is lost and ends (exit 75),
  naming a Hub that is not of its copy.

**Take-over and the count of C37** need nothing outside-specific: rows and
heartbeats are in the database, a member outside takes a row of a member
that stopped by the rules of 6.3-A (a stale heartbeat, since it has no pod
of its own to look at), and the count of instances of a backend is one
number from the database, whichever member started them.

**The epoch on the pods.** Every pod the Hub makes, and every pod it adopts
on taking a row over, carries `openseat.io/epoch` (the Hub's epoch for the
process). With the fence on, a delete is made in three steps: read the pod; *claim* it
(a merge patch of the epoch and of `openseat.io/claim`, a new value each time,
made only if the pod's `resourceVersion` is the one read: a patch that
changes nothing is not judged by the API, so the claim always changes); then
delete with the preconditions UID and the `resourceVersion` the claim
answered. A pod that was replaced (another UID) is `Changed`; one that
changed under the claim three times is not deleted and the delete is
`Unavailable`, tried again later. Without `epoch_floor` the delete is the
UID's alone, as before 6.4-J. While the epoch is not computed yet, no pod is
made, claimed or deleted: `Unavailable`, never an un-annotated pod, and no
stand-down.

**The floor, and who raises it.** The entry's `epoch_floor` names a
ConfigMap of the content namespace (the chart makes it with
`epochFence.enabled`; the key `floor` holds a whole number). Its value is
the epoch of the Hub that began the copy's generation:

- a Hub that starts **alone** in its copy raises the floor to its own
  epoch, by a patch conditioned on the version it read;
- a Hub that **joins** takes an epoch of at least the floor, whatever its
  host's clock says, and raises nothing (a floor equal to the highest epoch
  would fence legitimate members of one database, since epochs follow the
  clock);
- a Hub **alone** whose own epoch is below the floor stands down: another
  Hub has started on a copy since, or its host's clock is behind that Hub's.
  The commands and `check` hold no lock, so they never raise it;
- only the Hub's account may change the ConfigMap, and only upward (the
  chart's `-epoch-floor-guard`).

A member below the floor **stands down as the Halting of C104 does**: it
makes no pod, deletes none, claims none, and says why in `admin status`. So
does a Hub refused by the policy: only a **403 whose message is the API's own
report of a denial by `<release>-epoch-fence`** with the words "below the
openseat epoch floor" counts; a 422 that echoes the words, or the refusal of
another policy (the floor's guard), does not. The policy's refusals of a pod
with no epoch, or of an unreadable floor, are `Unavailable` (try again) and
stand nothing down. A member outside stands down on `agent.epoch_lower` too,
as it already did. The policy does **not** compare a claim with the epoch the
pod carries: members of one database have different epochs (a joiner's is
higher), so each must be able to adopt and stop the pods of one that left;
the floor fences copies, the database fences members.

**The policy.** With `epochFence.enabled` the chart makes (Kubernetes 1.30 or
later) the ConfigMap, the policy `<release>-epoch-fence` with its binding,
and `<release>-epoch-floor-guard` with its binding. For the Hub's account
only (`system:serviceaccount:<namespace>:<account>`; the kubelet, the
cluster's controllers and every other user are not matched) the policy refuses
a pod create or update whose epoch is missing, whose floor cannot be read, or
whose epoch is below the floor (three messages, three marks), and an update
that changes anything of a pod but the two annotations (spec, labels,
finalizers, owner references, any other annotation). A pod with no annotations
at all may be claimed. The binding has `parameterNotFoundAction: Deny`
and the policy `failurePolicy: Fail`: **while the floor's ConfigMap is not
there, the Hub's account may change no pod.** The ConfigMap carries
`helm.sh/resource-policy: keep` and keeps its value when the chart is
upgraded (see below for `helm template` and GitOps). The account's rights grow by `patch` on pods, `get` and `patch` on
the one ConfigMap by its name, and `get` of the policies and bindings by name
(a ClusterRole).

**Configuration.** `epoch_floor = "<release>-epoch-floor"` in the entry
(a DNS subdomain name; `kubernetes outside-values` prints the matching
`epochFence` block). It is **required** of a Hub outside on PostgreSQL: a
configuration of such a Hub without it is refused. Elsewhere it is optional,
and without it nothing of the fence is done or asked.

**`helm template`, GitOps, and a kept ConfigMap.** The chart reads the floor
the Hub raised with `lookup`, which a render without a cluster
(`helm template`, a GitOps tool) cannot: it would send `0`, and the floor's
guard refuses that to everyone but the Hub, so the sync fails and the floor
stays. For such installs set `epochFence.createConfigMap: false` and make the
ConfigMap once: `kubectl -n <content namespace> create configmap
<release>-epoch-floor --from-literal=floor=0`. The same adopts a ConfigMap
that an uninstall kept (it has `helm.sh/resource-policy: keep`, and a new
install would refuse to make an object it does not own): either install with
`createConfigMap: false`, or give it Helm's ownership (the labels and
annotations `app.kubernetes.io/managed-by: Helm`,
`meta.helm.sh/release-name`, `meta.helm.sh/release-namespace`). Its value
stays either way.

**What `check` reports** (section "the fence at the API"): the floor, this
process's epoch or what a Hub started now would take, three dry-run creates
(an epoch one below the floor and none, which the policy must refuse in its
words, and an epoch at the floor, which it must admit), the four objects by
name when the floor's name is the chart's, and the rights above (including
that the account may not read, update or delete ConfigMaps by anything but
the one name). What it cannot verify is said as not verified: a dry run does
not exercise the claim's update rule, and a custom name hides the objects.

**What the fence does not do.**

- It fences a *running* zombie: a Hub that kept running while another
  started. A copy that was **stopped and started again later** takes an
  epoch above the floor, and is stopped by `hub.lock` and by
  [fencing the old host](#fencing-the-old-host), not by the policy.
- A host whose clock is far ahead raises the floor far ahead, and a Hub on
  a normal clock then stands down until its clock passes the floor: the
  floor is clock-based, and `check` says so (the floor above this host's
  clock). Keep clocks within a second, as `check` from outside already asks.
- The cluster's administrators are not fenced: deleting a policy removes
  the fence, and an administrator may delete the ConfigMap and make it
  again. A Hub's account cannot.
- A Hub deletes by claiming first; a process that deleted without claiming
  would not be refused by the policy (it does not match DELETE). The code
  of the Hub claims, and the delete carries the UID and `resourceVersion`
  preconditions in any case.
- Epochs of members differ by design, so the policy does not order claims
  between them.
- Admission is held while a Hub starts (until its epoch is settled): a Hub
  that starts while another is stuck there waits up to two minutes and then
  refuses, naming the holder.

### What a cluster run of several Hubs outside showed (piece 6.4-J)

Two members ran on one host as two systemd units (ports 18481 and 18482),
each mounting the same NFS 4.2 export at the same path in a mount namespace
of its own, on one PostgreSQL 18 database over a Unix socket, with the
chart's content-only install and `epochFence.enabled`, the direct route, on
a one-node k3s 1.37.3 (kube-router, a local NFS server, Linux 7.0).

- **Start.** The first member was alone and raised the floor once, to its
  epoch; the second joined (`alone=false`), left the floor as it was, and
  stayed `joining` until `openseat admin nodes confirm --yes`. `check` from
  each showed the fence section with the floor, this process's epoch, the
  dry runs (one below the floor and none refused in the policy's words, one
  at the floor admitted) and the four objects, and no problem.
- **Work through either member.** An application deployed through one
  member, one through the other, and a run asked of the second for a space
  deployed on the first, all worked. A member killed with `SIGKILL` was
  declared gone by the other after about 30 s, which adopted its two pods
  (the pods' `openseat.io/epoch` became the survivor's epoch, and each got a
  new `openseat.io/claim`); `openseat.io/owner`, a label, keeps the first
  member's name, since a claim changes the two annotations and nothing else,
  and the database holds the owner. A space deleted through the survivor
  stopped its pod (claim, then delete). With `max_instances = 2` and both
  places taken by one member, an instance of the other, which had none, was
  refused with `node.at_capacity`: the count is the database's.
- **A copy.** A Hub started on a `pg_dump` restore in another PostgreSQL
  cluster was refused at its start, with both copy ids and the holder's
  words, in `hub.lock.outside`.
- **The fence at the API.** As the Hub's account: a pod created with an epoch
  one below the floor, and a claim at that epoch on a running pod, were
  refused in the policy's words and changed nothing; a claim that also
  changed a label was refused; a claim at the floor was admitted; a pod with
  no annotations, and one with another annotation, could be claimed, and a
  claim that dropped that annotation was refused; a delete without a claim
  was **not** refused (the policy does not match `DELETE`, as above). With
  the floor then raised, by the account itself, above the epochs of both
  running members, each stood down at its next act: the first member's claim
  (to stop a pod) and the second's create (a run) were refused, the pods
  were left as they were, the log held one refusal in the minute that
  followed, and `openseat admin status` named the refusal. A restart after
  the floor's time had passed started alone and raised the floor again.
- **A Hub inside** of this release beside the members: its pod ended with
  the lock's message while they ran; a member started while `hub.lock` was
  held as an inside Hub holds it was refused with the same file's holder.
- `tests/cluster/kubernetes/chart-tests.sh` passed in full, the fence's
  cases included, once its fixture pods fitted Pod Security `restricted`
  (they had been refused for that, and not by the fence).

What the run showed about the cluster and its host, which may cost an hour:

- **The policy's floor.** Once, after a release was uninstalled and its
  namespaces deleted and made again, the policy judged against the floor of
  an earlier incarnation of the ConfigMap for as long as the release's names
  were used: `check` said so ("a dry run of a pod with the epoch ... was
  admitted") while the ConfigMap read right. It was not reproduced with a
  plain policy and ConfigMap made and deleted the same way, and it went away
  with new names. Read `check`'s fence section after any such change.
- **A second chart release shares the cluster-wide NFS rule.** The volumes
  of another release on the same export (a Hub inside, beside the members)
  were refused by the first release's `-nfs-volumes` rule until their names
  were in `nfsGuard.allowedVolumes` of the first.
- **Imported images and disk.** At more than 85% of the disk used the kubelet
  removed the imported agent image, and pods stayed in `ImagePullBackOff`;
  labelling the image `io.cri-containerd.pinned=pinned`
  (`k3s ctr -n k8s.io images label <name> io.cri-containerd.pinned=pinned`)
  keeps it from that. A member that started while the image was missing
  showed it `absent` until it was started again (images are examined once for
  each start).
- **A new NFS export beside an old one.** A node whose NFS 4.2 client already
  mounts an export of the same server could not mount a *new* export of that
  server (`No such file or directory`, though 4.1 and 3 could), until the
  volume was made a directory of the old export.

### When an agent has seen a higher epoch: the Hub stands down

An agent that answers `agent.epoch_lower` for an instance this Hub holds
has been shown a higher epoch by another Hub. Where a second copy of the
state can exist (a Hub outside, or any Hub whose `hub.lock` is exclusive)
this Hub **stands down**: it does not take the instance again above that
epoch, ends nothing and deletes nothing. The instance is unknown to it,
it makes and deletes no pod on that backend any more, and `admin status`
says "another Hub has spoken to pods of this installation with a higher
epoch", naming the backend and the instance. Every pod of the backend is
covered, the probe and check pods of the protections among them. The operator decides: stop
the Hub that should not run (or fence its host), then restart this one.
The replicas of a PostgreSQL database inside the cluster keep taking the
row again, as before: the database fences them.

### Fencing the old host

Before a Hub starts on another host with a copy of the state (a move, a
restore, a replacement host), **stop the first Hub, or fence its host**.
Stopping the service is the least; where the old host may still run or be
only cut off, fence it: power it off, remove its entry from the export, or
revoke its access (delete the Hub's account, which ends every token made for
it, and let the chart make it again at the next upgrade).

The lock's lease and the gate bound what a cut-off Hub can still **begin**,
not what it has already sent. **A request to the API that is already in
flight, and a volume operation already in flight on a stalled mount, are
closed only by fencing that host**: the time-out that drops the connection
of a request counts on `CLOCK_MONOTONIC`, which stands still while a host is
suspended, so a suspended or partitioned Hub can deliver what it wrote when
it wakes. A host whose clock or lease is wrong is stopped only by stopping
that host. `check` cannot see the other host, and says so each time. The
same holds when a Hub's host is restored from a backup. The sweep of pods
without a row stays shut after a move of the database, as after a restore,
until you decide ([the sweep](#pods-the-database-does-not-know)).

### The chart's content-only install

A Hub outside the cluster needs the cluster's side of the kind and not the
Hub's workload: the content namespace, its admission and network rules, the
AppArmor profile's file and the Hub's rights (piece 6.4-F, C92, C93). With
`outside.enabled: true` the chart makes exactly that, and it refuses to
render unless `hub.enabled` is `false` and `outside.hubAddresses` is not
empty; `outside.hubAddresses` without `outside.enabled` is refused too.

```yaml
hub:
  enabled: false
outside:
  enabled: true
  route: direct          # or relay, see "The relay" below
  hubAddresses:          # the Hub as the pods' network sees it
    - 192.0.2.20
    - 198.51.100.0/28
```

| Part | With `outside.enabled` |
| --- | --- |
| The Hub's StatefulSet, Services, claims, configuration, keys, Jobs and network rule | Not made |
| The content namespace, its admission rules, network rules and the AppArmor profile's ConfigMap | As inside |
| The Hub's account | `<fullname>-hub-outside` in the release's namespace, with the content namespace's Role of the Hub inside, unchanged, and **no** Role on a Hub's own pod or claim (a Hub outside has neither). `automountServiceAccountToken: false`: you make its token ([below](#the-token-and-its-renewal)). The content namespace's annotation `openseat.io/hub-account` names it, which `check` compares the token's account with. |
| The base network rule | Ingress to the agent's port (`network.agentPort`) from `outside.hubAddresses` by `ipBlock`, and from nothing else. An address without a prefix is a `/32` or a `/128`. Nothing goes out, as before. |
| The ranges open pods may not reach | `outside.hubAddresses` are added, so that nothing in a pod can open a connection to the Hub's host (C92); IPv6 addresses go to the IPv6 list, which is used with `network.ipv6`. |
| Storage | The content volume and its claim only (`storage.mode: nfs`), or none (`existing`: make the content namespace's claim yourself). The Hub mounts the export itself on its host. The NFS rule still admits the chart's own Hub volume and claim, which this mode does not make, so that a move between the modes is not refused ([below](#moving-between-the-modes)). |

`outside.hubAddresses` are **the addresses the cluster's pods see the Hub
at**, which depend on the route: where the operator's network routes pod
addresses to the Hub's host without translation, the host's own address; where a
node masquerades the route, the node's. A rule by address then does not select
the Hub: anything behind that node's address is let through, and what protects
the agent's port is its certificate, as it is against any node
([the rules](#the-network-rules-and-what-they-do-not-cover), C62). Name the
addresses that reach the pods and no wider range. The chart and
`openseat-hub kubernetes outside-values` refuse the same things: text that is
not an address or a CIDR (leading zeros in an octet or a prefix length
included), an IPv4-mapped IPv6 address (name the IPv4 address), the whole
address space (`/0`), and a network with host bits set (`192.0.2.20/24`; the
message names `192.0.2.0/24`).

The routed network can reach every port of every pod: an application's
listener off loopback is already ended (`backend.listener_exposed`). The
operator may make the Hub's host refuse every connection from the cluster's
ranges (the Hub opens all its own connections: to the API, to the agents and
to the NFS server; it listens only for its users), and that is recommended.

**The values from the Hub's own configuration.** The chart needs the
namespace, claim, agent image, ranges of user ids and other values that the
`kubernetes` entry of `hub.toml` already holds. Print them rather than typing
them twice:

```bash
openseat-hub kubernetes outside-values --config /etc/openseat/hub.toml \
    --route direct --hub-address 192.0.2.20 --hub-address 198.51.100.0/28 \
    > outside-values.yaml
helm upgrade --install openseat ./openseat-hub --namespace openseat \
    -f outside-values.yaml --set storage.nfs.server=192.0.2.10 \
    --set storage.nfs.path=/export/openseat
```

`--backend NAME` names the entry when the configuration has more than one.
The command changes nothing and reads nothing from the cluster. It cannot
know what the entry does not hold, and says so in comments: the export's
address and path (`storage.nfs.*`) and the volume's group
(`content.volumeGroup`, the group the Hub's user belongs to on its host).
The addresses are required: they are the source of the Hub's connections as
the pods see it, which the configuration cannot tell. The example asks for
the direct values (`--route direct`); without it the command prints the
relay's, which also need `--pod-range`, `--service-range` and `--node-range`
(see [the relay](#the-relay)).

### The token and its renewal

The chart makes the account and no token. Make a bounded one, write it to a
new file of the Hub's user (mode 0600) under `server.keys_dir` and rename it
over `api_token_file`; the Hub reads the file again at each request, so
nothing restarts (above).

```bash
# As the Hub's user, on the host that holds the Hub's keys directory.
umask 077
kubectl -n openseat create token openseat-hub-outside --duration=720h \
    > /etc/openseat/keys/kubernetes-token.new
mv /etc/openseat/keys/kubernetes-token.new /etc/openseat/keys/kubernetes-token
```

The API server caps a token's life (some managed clusters to a day or less):
ask for the longest it gives (a token of 168 h, which is seven days, is always below the seven days at which `check` warns, so ask for 720 h or more), and renew at **half its life** with a timer of
your own (a systemd timer running the commands above on the host that holds
a `kubectl` context with the right to create tokens for this one account,
which is a right to be the Hub's account: keep that context as safe as the
token).
`openseat-hub check` and `openseat admin status` warn below seven days and
fail below one; a token that has ended leaves the pods running and the
backend unavailable until a new one is renamed into place (P4). The account
can be cut off at once by deleting it, which ends every token made for it (the
chart makes it again at the next upgrade).

**A kubeconfig instead** ([above](#by-a-kubeconfig)) holds the same token in
a context of `api_kubeconfig`; it does not change what `check` accepts. Only a
credential **of the chart's account** passes `check`: it fails any user that is
not a service account (a cloud provider's login plug-in gives the identity of
a person or of a cloud role, an administrator's included), and any service
account other than the one the content namespace names
(`openseat.io/hub-account`). So the token still has to be made, and renewed at
half its life as above. What a kubeconfig adds is where the renewal can live:
an `exec` plug-in of your own that prints a token of the chart's account
(`kubectl create token ... --duration=720h`, run where a context with the
right to create it is kept) is run by the Hub, which caches the credential
until just before its end and asks again, so the file is not renamed by a
timer on the Hub's host.

### The Hub's host and the shared volume

The Hub's host mounts **the same NFS export** that the content namespace's
persistent volume names, **at the same path** as `server.data_dir`, with the
persistent volume's options: `vers=4.2,hard,nosuid,nodev`. Pods mount it by
sub-path and the layout of [the volume](#the-layout-of-the-shared-volume) is
the same; the Hub is one more client, as a second node is. On the server,
the export for the Hub's host:

```text
# /etc/exports (examples; 192.0.2.20 is the Hub's host, 192.0.2.31 and .32 are nodes)
/export/openseat  192.0.2.31(rw,sync,no_subtree_check,no_root_squash,secure) \
                  192.0.2.32(rw,sync,no_subtree_check,no_root_squash,secure) \
                  192.0.2.20(rw,sync,no_subtree_check,root_squash,secure)
```

- **Export a directory above the volume's root, not the root itself.** The
  volume's root is mode `2770`, owned by the Hub's user and the volume's
  group, and the nodes' root reads it by `no_root_squash`. The first cluster
  run (6.4-G) found that with the **volume's root itself** as the exported
  directory (`/etc/exports` naming `/export/openseat`, which is also
  `storage.nfs.path` and `server.data_dir`'s export) root was refused on it
  by a mount with the client's default attribute caching, while the same
  mount with `noac` or `actimeo=1` was let in: the kubelet then fails every
  pod with `failed to prepare subPath`. Export the parent
  (`/export`) and give `storage.nfs.path` the sub-directory
  (`/export/openseat`), as `tests/cluster/kubernetes/run-all.sh` does, which
  also keeps the export's own root `root`-owned. The relay's cluster run
  (6.4-E, one-node k3s on a Linux 7.0 kernel) found that this alone did not
  always let root in: with the parent exported, `no_root_squash`, and the
  mount options `vers=4.2,hard,nosuid,nodev`, the node's root was refused on
  the volume's root (mode 2770, the Hub's user and the volume's group) and
  every pod failed with `failed to prepare subPath`, while a mount with
  `actimeo=1` (or `noac`) opened it. Where `check` names the sub-path, add `actimeo=1`
  to `storage.nfs.mountOptions` (the chart's volumes take it from there) and
  to the Hub's own mount.
- **A Hub on the node's own machine** (a test rig, not an installation)
  shares one NFS client with the kubelet's mounts, since NFS 4.1 and later
  recognise the two addresses as one server: the connection the Hub's mount
  made is the one the kubelet's mount uses, so the export's rule for the
  Hub's address (`root_squash`) is what the node's root gets. Give that
  rule `no_root_squash` on such a rig; with the Hub on its own host the
  rules are as above.
- **`secure`**: requests only from privileged ports, so that an ordinary user
  of the Hub's host cannot run an NFS client of its own with any user id.
- **`root_squash`** for the Hub's host (the nodes keep `no_root_squash` for
  the reasons of [the storage section](#storage-nfs-without-root-squashing-and-its-preconditions)).
  The export admits the nodes and the Hub's host and **refuses every other
  client**.
- **With `AUTH_SYS` root on the Hub's host can read and write every space's
  files**: it can become any user id, and root squashing does not stop that.
  The Hub's host is trusted as a node is, and as the Hub itself. Where the
  network between the host and the server is not your own, use **Kerberos**
  (`sec=krb5i`, or `krb5p` to encrypt) for the Hub's host, or a tunnel between
  it and the server.
- **The Hub's user** is outside both `space_uids` and `build_uids`, belongs to
  the volume's group (`content.volumeGroup`) by its number on the host, and
  the host has no account in either range.
- **Only `kubernetes` entries** are served by a Hub outside in the first cut:
  the helper of the other host kinds runs as root on the data directory,
  which a root-squashed export refuses.

`secure`, `root_squash` and who has root on the host are preconditions, not
verified. `check` verifies the Hub's mount from the Hub's side from piece
6.4-D on.

### Moving between the modes

The database, the keys, the installation id and the volume are the same in
both modes; only where the Hub runs changes. Pods keep running across a move.
**Two Hubs on copies of one state are the danger of this mode**: epochs alone
do not fence them. `hub.lock` is the fence between Hubs that take it, which an
older Hub or a forgotten copy does not; with `epochFence.enabled` the cluster
refuses a Hub that is behind
([the fence at the API](#several-hubs-outside-the-cluster-the-fence-at-the-api)),
and [fencing the old host](#fencing-the-old-host) is yours.

*Inside to outside.*

1. Upgrade the Hub inside to the release with the lock (6.4-D) and let it
   start once. **Migration 38** records that the installation's Hubs take
   `hub.lock`. It is recorded as one that no binary may run beside without
   knowing it: a Hub of an earlier build, which takes no lock, refuses the
   database once it is there ("a database is served only by a release at
   most one ahead", naming migration 38). A Hub outside refuses a database
   that does not have it, **before it migrates anything**, and says to move
   by this procedure: the migration is made by the Hub inside, on the new
   release, so that both sides of a move take the lock, and never by the Hub
   outside. On PostgreSQL, once a member of 6.4-D has migrated the database,
   the members of an earlier release that are still running keep running but
   cannot restart, and **a rolling upgrade cannot be undone**: do not start
   the first member of the new release until you will carry on. A Hub
   started in one mode while the other still runs is refused by `hub.lock`.
   A preview installation already outside, made before 6.4-D, is refused
   by the new release: stop it, move it back inside on its own release
   ([outside to inside](#moving-between-the-modes), below), upgrade it
   there, and move it out again by these steps.
2. Upgrade the chart with `hub.enabled: false` and wait for the Hub's pod to
   be gone. The pods of content stay.
3. Copy the Hub's state directory to the host (the SQLite file and the keys;
   with PostgreSQL only the keys). **Retire the copy left behind** in the
   cluster: rename the SQLite file on the state volume to a name the Hub does
   not open, so that a later `hub.enabled: true` cannot start a second copy by
   mistake. With `hub.enabled: false` there is no pod of the chart's to do it
   from (the command Job is gone with the Hub), so make a pod of your own on
   the state claim `state-<fullname>-0` (the StatefulSet's claim stays when
   the Hub is gone), for the copy and the rename, and delete it after. In a
   namespace at Pod Security `restricted` it must run as a non-root user with
   no added capability; the Hub's user (`hub.runAsUser`, default 10001)
   owns the state volume. Names in angle brackets are yours:

   ```yaml
   apiVersion: v1
   kind: Pod
   metadata:
     name: state-copy
     namespace: <release-namespace>
   spec:
     restartPolicy: Never
     automountServiceAccountToken: false
     securityContext:
       runAsNonRoot: true
       runAsUser: 10001
       runAsGroup: 10001
       fsGroup: <content.volumeGroup>
       fsGroupChangePolicy: OnRootMismatch
       seccompProfile: {type: RuntimeDefault}
     containers:
       - name: copy
         image: <an image by digest with sh, tar and mv>
         command: ["sleep", "3600"]
         securityContext:
           allowPrivilegeEscalation: false
           readOnlyRootFilesystem: true
           capabilities: {drop: ["ALL"]}
         volumeMounts:
           - {name: state, mountPath: /state}
     volumes:
       - name: state
         persistentVolumeClaim:
           claimName: state-<fullname>-0
   ```

   Give the pod the Hub's own `fsGroup`, the chart's `content.volumeGroup`,
   with `fsGroupChangePolicy: OnRootMismatch`, as the Hub's pod has. The
   kubelet re-modes everything on the claim when a pod starts with a group
   that is not the volume's root's, the keys directory and its files included
   (mode 2770 and 0660), and a Hub refuses keys that its group can use. With any other `fsGroup` the Hub's pod then does it at its next
   start. Whatever the pod did, `chmod 700 /state/keys; chmod 600 /state/keys/*`
   in it after a copy in, with the Hub's pod down.

   Copy out with `kubectl -n <release-namespace> exec state-copy -- tar -C /state -cf - . | tar -C <the host's state directory> -xf -`
   (the keys' modes are kept; check them on the host), then retire the copy
   with `kubectl -n <release-namespace> exec state-copy -- mv /state/hub.db /state/hub.db.retired-<date>`
   (`hub.db` is the SQLite file, with its `-wal` and `-shm` files beside it
   when the Hub stopped uncleanly: copy and retire all that are there; list
   the directory first). Delete the pod when done.

4. **The host's Hub runs as the user id the Hub inside ran as**
   (`hub.runAsUser`, default 10001): the files the Hub made on the volume
   are its own, mode 0600 or 0640 (`installation_id`, `clean_stop.*`, the
   claims of build user ids), and any other user, even one of the volume's
   group, can neither read nor write them (the Hub then finds no free
   `build_uids` and starts nothing). A root-squashed export refuses a
   `chown`, so make the host's account with that number (with the volume's
   group as a supplementary group), or set `hub.runAsUser` to the host
   account's number before the Hub inside first starts. The state directory
   copied out belongs to that account too.
   Mount the export on the host at `server.data_dir` ([above](#the-hubs-host-and-the-shared-volume)),
   write the host's `hub.toml` with `api_server` and the route, make the token,
   and upgrade the chart with `outside.enabled: true`
   (`openseat-hub kubernetes outside-values` makes the values: with
   `--route direct` for `agent_route = "direct"`, or by default the relay's,
   which also need `--pod-range`, `--service-range` and `--node-range`).
5. Run `openseat-hub check` on the host, then start the Hub. Its runtime
   directory is new, so it takes the slow path of a Hub on a new host once; its
   first contact raises every pod's epoch.

*Outside to inside* is the reverse: stop the Hub on the host, retire its
SQLite file on the host the same way, copy the state into the chart's state
volume with the chart's command Job (or the pod of step 3, with the copy the
other way), and upgrade with `hub.enabled: true` and `outside.enabled: false`.
On PostgreSQL the database keeps the record that members outside used it
(the row `1000000` of `schema_migrations`, serial `4294967295`, piece 6.4-J):
Hubs inside of 6.4-J and later pass over it and keep working, and a Hub of
6.4-D or earlier refuses the database for good, which is the point. Nothing
needs to clear it; only a deliberate downgrade to 6.4-D does, by hand:
`DELETE FROM schema_migrations WHERE number = 1000000`, with every Hub of the
installation stopped. A move by `openseat-hub db copy` makes a database
without it.

*What happens to the Hub's volume and claim in a move.* The chart makes the
Hub's persistent volume and claim (`<fullname>-hub` and `<fullname>-shared`,
or the claim `storage.hubClaim` names) only inside. The claim carries `helm.sh/resource-policy: keep`:
- Inside to outside: the upgrade deletes the volume, and the **claim stays**,
  so the volume stays `Terminating` (the cluster protects a bound volume)
  until the claim is deleted: once the Hub's state is on the host, delete it
  with `kubectl -n <release-namespace> delete pvc <the claim>` and the volume
  goes. The NFS rule keeps admitting the Hub's volume and claim in this mode
  so that the cluster can complete that release. The export and its data are
  untouched either way (`Retain`).
- Outside to inside: **delete the kept claim first** if it is still there and
  wait for the volume to be gone, or the upgrade fails: it makes both again,
  and the old pair is in the way. The NFS rule admits the new Hub volume
  before the upgrade updates it.

**[Fence the old host](#fencing-the-old-host) before a Hub starts on another
host with a copy of the state** (C97): the lock bounds what a cut-off Hub can
still begin, and nothing else closes the API requests and volume operations
it had already sent.

## Several replicas behind Traefik

The chart still refuses more than one replica: several replicas come
with release 3, after the cells the design owes for it have been run on
a cluster. What the Hub does for them is built (piece 6.3-C) and tested
with stand-ins for the cluster and for Traefik only; nothing below has
run on a cluster yet. Traefik is the only ingress controller it is made
for: Traefik v3 with its Kubernetes Ingress provider (an `Ingress`, as
the chart makes). An `IngressRoute` (Traefik's own resource) does not
read the `Service`'s annotations, so its routes keep no browser by the
cookie and the test below fails.

**Setting it up.** Name Traefik's sticky cookie in the chart's values,
and the same cookie in the Hub's `[cluster]` table (PostgreSQL only),
in `hub.extraConfig`:

```yaml
service:
  traefikStickyCookie: openseat_lb
hub:
  extraConfig: |
    [cluster]
    balancer_cookie = "openseat_lb"
    balancer_cookie_value = "traefik"
```

The first puts Traefik's sticky-cookie annotations on the Hub's
`Service` (the cookie `HttpOnly`, `SameSite=Lax`, and `Secure`); a name
that cannot be a cookie's stops `helm install`, and so does a
`balancer_cookie` in `hub.extraConfig` that names another cookie, or
`balancer_cookie_value = "traefik"` with no `traefikStickyCookie`. The
cookie is `Secure` unless `hub.serverExtra` sets
`allow_insecure_cookies = true` (the Hub over plain http), or
`service.traefikStickyCookieSecure` says otherwise. The second makes
the Hub compute Traefik's value for a replica. Both keys must be equal
on every replica: a replica that differs is refused at its join, as for
any key of the table.

**What the cookie holds.** Traefik's cookie does not hold a name the
Hub may choose: its value is the first 16 hexadecimal digits of
`sha256("http://<pod address>:<port>")`, the address of the replica's
pod and the port it listens on (the port of `server.listen`, the same on
every replica). The Hub computes it for a replica from the pod that
replica's member recorded in `member_pods` and a fresh `get` of that
pod (the chart's Role allows it on the Hub's own replicas), and keeps
it for the life of that pod: a replaced pod is a new member with a new
pod and another address, so another value. A cookie that names a pod
that is gone is balanced by Traefik as no cookie, and the Hub's
redirect corrects it. The value is another one, and the Hub's no longer
reaches the replica, when Traefik reaches the Hub's servers by https
(the annotation `serversscheme: https`, or a `Service` port `443` or
named `https`), by the `Service`'s own address (native load-balancing,
`nativelb`), or on a container port other than that of
`server.listen`. The test below catches each of these, and any other
change of format.

**Tested before it is used.** The value is Traefik's internal format,
not a promise, and an upgrade of Traefik could change it. So a replica
uses computed values only once a request through the ingress has shown
that the value computed for it reaches it: from its start, while it
serves, it sends `GET https://<hub_host>/.openseat-hub/node` first with
a value that names no replica, and the answer must set a new cookie of
that name (this shows that Traefik keeps browsers by that cookie: with
stickiness off, or a cookie of another name in the annotations, it sets
none, and the test fails), then with the computed value three times,
and each answer must name this replica and set no new cookie of that
name (Traefik sets its cookie again when a request's value named no
replica and it chose one, which may by chance be the replica named).
The address `/.openseat-hub/node` answers the node's name on any host.
A failed test is tried again every five seconds and logged at once and
then about every minute. A passed test is made again every ten
minutes, and a failure then (an upgrade of Traefik that changed its
format) puts the replica back to before the test passed. Until it
passes the Hub sets no computed cookie: a space on one node is answered
at another replica with `503 node.space_elsewhere`, and a draining
replica sends no browser elsewhere. `check` makes the same test for
every active replica, in the lines `ingress:`, and fails for each one
the cookie does not reach.

**What the test needs.** Each of these unmet fails the test, and the
Hub then answers as without a cookie:

*   `hub_host` reachable from the Hub's pod, at Traefik: a name the
    cluster resolves to the ingress (split DNS), or a load balancer
    that sends the cluster's own requests back in (hairpin).
*   The certificate of `hub_host` trusted: a private CA in the image's
    trust store or in a file named by `SSL_CERT_FILE`.
*   No proxy in between: the test does not follow `HTTPS_PROXY` (or
    `NO_PROXY`), since it must reach the ingress as a browser in the
    cluster's network does, and a proxy could answer from elsewhere.

**What uses it.**

*   **A space on one node.** A replica that does not hold the space
    answers a page request with the redirect of [a space on one
    node](./cluster.md#a-space-on-one-node), and the cookie it sets
    holds the value computed for the holder's replica. A holder whose
    value is not known (no pod recorded, the API not reached) is
    answered with `503 node.space_elsewhere` and its name, as without a
    cookie.
*   **A draining replica.** The readiness probe reads `/serving`, which
    answers `200` while the replica drains, so the replica stays in the
    `Service`'s endpoints and Traefik, which knows only up and down,
    keeps its browsers there and still sends it new ones. The Hub keeps
    the browsers that carry the draining replica's own value and sends
    a page request without it, by a `307` to the same address, to an
    active replica, with that replica's value (each active replica in
    turn). The loop cookie of the redirect stops a second move, and a
    request that is not a page, and an open WebSocket, stay. A space on
    one node (or one the replica has no spec of yet) is not moved: the
    slot serves it here, or sends the browser to its holder. What a
    draining replica moves to is read again at most every five seconds.

**Draining a replica.** Drain it as any node (`openseat admin nodes
drain <pod name> --deadline 10m`, see [Draining a
node](./cluster.md#draining-a-node)): it starts nothing new, new
browsers go to the other replicas as above, and what is left at the
deadline is stopped. Once it is `draining (empty)`, or past its
deadline (`openseat admin nodes` warns of a backend that did not answer, and
whose pods may go on), remove it: a StatefulSet removes the replica with the highest
ordinal first, so drain that one before you lower `hub.replicas`.
Traefik kept sending a cookie's browsers to a pod that was terminating
and still served (U-E10), so the deadline, not the pod's deletion, is
what bounds a drain.

**Not tried.** All of this on a cluster: U-E10 is to be run again for it
before several replicas are released. That Traefik sets no cookie when
a request's value names a healthy replica, and sets it again when it
names none, is read from how Traefik works, not observed: if it does
otherwise, the test never passes, and the Hub answers as without a
cookie. The `307` of a redirect may carry two `Set-Cookie` of
Traefik's cookie, the Hub's and one Traefik adds when the request's
value named no replica. A browser keeps the last of them, and their
order is not known (the stand-ins cannot show it): if Traefik's comes
last, the browser lands on any replica, and one that does not hold the
space answers `503`, since the loop cookie is set. The rerun of U-E10
is to look at it. A per-replica address (a `Service` and a
route per replica), the design's alternative, is not built.

## The first administrator, and other commands of `openseat-hub`

`openseat-hub init-admin` needs the database to itself: beside a running
Hub (`kubectl exec` into its pod) it answers "another process has the
database" and changes nothing. The chart has a value for it. With
`hub.initAdmin.enabled` set, the StatefulSet is held at no replica and a
Job, `<release name>-init-admin`, runs the command once in a pod like the
Hub's own: the same image, user, configuration and volumes. For a release
`openseat` in the namespace `openseat`:

```bash
helm install openseat packaging/kubernetes/openseat-hub -n openseat -f values.yaml \
    --set hub.initAdmin.enabled=true
kubectl -n openseat wait --for=condition=complete job/openseat-init-admin --timeout=3m
kubectl -n openseat logs job/openseat-init-admin   # the explanation, then the one-time password
helm upgrade openseat packaging/kubernetes/openseat-hub -n openseat -f values.yaml
```

The one-time password is the last line of the Job's log (the line
without a space). Sign in with `openseat login --admin` at once, which
asks for a new password: until then the password is readable by anyone
who may read the logs of pods in the Hub's namespace (`pods/log`), and by
any collector that gathers the cluster's container logs, which keeps its
own copy after the Job is gone. Use it and change it straight away; the
upgrade without the value then removes the Job with its log and starts
the Hub. A finished Job is removed by the cluster an hour after it ends
(`ttlSecondsAfterFinished`) in any case, with its log.
`hub.initAdmin.username` (default `admin`) and `hub.initAdmin.email` are
the command's own options.

The Job runs its pod once and never again (`restartPolicy: Never`,
`backoffLimit: 0`): a second try of `init-admin` after a first that
wrote the administrator would be refused, and the first pod's log, the
only place of the password, would be lost behind it. A try that fails
stays failed, with its log; read it, remove the Job (the upgrade without
the value), and set the value again. Its pod has no token of the Hub's
account (`automountServiceAccountToken: false`): the command speaks to
no API.

The same two commands work on an installation that runs: scale the Hub
to none and wait until its pod is gone, then upgrade with the value, and
upgrade without it afterwards. A command that starts while the Hub's pod
still ends finds the database in use, is refused, and is not tried
again.

```bash
kubectl -n openseat scale statefulset/openseat --replicas=0
kubectl -n openseat wait --for=delete pod/openseat-0 --timeout=3m
helm upgrade openseat packaging/kubernetes/openseat-hub -n openseat -f values.yaml \
    --set hub.initAdmin.enabled=true
```

On a first installation the chart renders the claim of the Hub's own
volume itself, under the name the StatefulSet's first replica uses
(`state-<name>-0`), and keeps it when it is no longer rendered.

The command makes no pod: a command of `openseat-hub` neither establishes
the protections of a `kubernetes` backend nor examines its images, which
are a Hub's to do at its start. It takes seconds.

### Commands that need the Hub stopped

`openseat-hub backend sweep` and `openseat-hub rotate-keys` also need the
database to themselves. The chart runs either the same way, by
`hub.command.args`: the command's words without `--config`, which the
Job adds. The StatefulSet is held at no replica and a Job,
`<release name>-command`, runs the command once in a pod like the Hub's
own, once and never again, as for the first administrator; its output
is the Job's log (neither command prints a secret). Only `backend ...`
speaks to the cluster's API (the sweep lists and ends pods), so only its
pod has the token of the Hub's account; `rotate-keys` has none.
The first word must be `backend` or `rotate-keys`, and the value is not
taken together with `hub.initAdmin.enabled`. For the sweep of
`openseat admin backends` (a backend `k8s`, a release `openseat` in the
namespace `openseat`):

```bash
helm upgrade openseat packaging/kubernetes/openseat-hub -n openseat -f values.yaml \
    --set-json 'hub.command.args=["backend","sweep","k8s","--list"]'
kubectl -n openseat wait --for=condition=complete job/openseat-command --timeout=3m
kubectl -n openseat logs job/openseat-command      # the pods without a row
helm upgrade openseat packaging/kubernetes/openseat-hub -n openseat -f values.yaml \
    --set-json 'hub.command.args=["backend","sweep","k8s","--leave-unknown"]'
kubectl -n openseat wait --for=condition=complete job/openseat-command --timeout=3m
kubectl -n openseat logs job/openseat-command
helm upgrade openseat packaging/kubernetes/openseat-hub -n openseat -f values.yaml
```

A Job's command cannot be changed in place: between two commands, upgrade
without the value first (the Job goes and the Hub starts), or delete the
Job (`kubectl -n openseat delete job openseat-command`) before the next
upgrade with another command. The last upgrade, without the value,
removes the Job with its log and starts the Hub. `rotate-keys` is the
same with its own words (`["rotate-keys"]`, `["rotate-keys",
"--agent-authority", "1"]`, ...); it writes the keys directory, which is
the Hub's own volume unless `hub.keys.existingSecret` is set, whose files
are mounted read-only: with that secret, rotate the keys where the secret
is made. The Hub's pod holds a copy of the secret's keys, made once by its
init container when the pod starts, so a changed secret reaches a running
Hub only through a new pod: after the secret is changed, run
`kubectl -n openseat rollout restart statefulset/openseat`. With several
replicas the restart replaces one pod at a time, and until the last one
is replaced some replicas hold the old keys and some the new: a session or
a token signed by one may not be accepted by another in that window, so
restart at a quiet time.

**A changed configuration and a pod that does not start.** `helm upgrade`
with a changed configuration replaces the Hub's pod. A pod that never
became ready (a configuration the Hub refuses) is not replaced by the
StatefulSet: delete it (`kubectl -n openseat delete pod openseat-0`) after
the upgrade that puts the configuration right.

**The Hub's name.** The Hub serves only requests that name `hub.hubHost`
(the port is not compared). For a look without an ingress, install with
`hub.hubHost: localhost`, forward a port (`kubectl -n openseat port-forward
pod/openseat-0 8080:8080`) and use `http://localhost:8080`; a space is
then named in the `Host` header (`curl -H "Host: <space>.<content domain>"`).
A forward ends when its pod does.

**The Hub's stop.** A Hub that is stopped in order (the kubelet's `TERM`,
within the pod's 30 seconds) leaves a mark in its database and on the
volume, and the Hub that starts next deletes pods without a row only where
it finds that mark. The Hub runs as its container's first process
(`hub.firstProcess: hub`, the default), so the kubelet's signal reaches it
with nobody between; as the first process it also reaps any process that
is given to it. The image's own first process, `tini`, can be chosen with
`hub.firstProcess: tini`; it passes the signal on to the Hub. The Hub's
pod names no AppArmor profile (the content profile is for content pods,
and the `restricted` level of its namespace refuses `Unconfined`), so it
runs under the runtime's default; on a node whose default refuses a
signal between two processes of one container, `tini` cannot pass the
signal on: it ends with `Unexpected error when forwarding signal:
'Permission denied'`, the Hub is killed with it, no mark is left, and
`openseat admin backends` shows the sweep `SHUT` after every restart. The
kernel log of the node shows the refusal (`apparmor="DENIED"
operation="signal" ... comm="tini"`). The first cluster was such a node:
its processes carry the label `cri-containerd.apparmor.d//&unconfined`,
which the runtime's default profile does not name as a peer.

**A new database.** On a database that never recorded a stop of the
backend and holds no row of it, there is no clean stop to find: the first
Hub opens the sweep when its first complete list holds no pod of the
installation (a check pod aside). Any such pod keeps it shut, as without
a mark: a restored backup that holds rows is not new, and pods started
since an empty one was taken are found.

## What a first cluster showed

The Hub ran from this chart on a one-node k3s 1.37.3 (containerd 2.3.7
with runc 1.5.3, kube-router as the network-policy controller, AppArmor,
an NFS export of the node without root squashing, amd64), installed by
the harness below. `openseat admin status` showed, with the kind's
default `require`:

| Protection | On that cluster |
| --- | --- |
| `fs_isolation` | present, required |
| `distinct_identity` | present |
| `resource_limits` | held partial: "the memory limit is enforced, as a probe that took twice its limit showed; a CPU quota is set on the container (`cpu.max` is `20000 100000`); the number of processes is bounded only by the cluster's own setting for its nodes ... a probe pod held all 256 processes it tried" |
| `peer_isolation` | present, required |
| `network_policy` | present, required: with the API server's and the node's public addresses given as `network.extraExcludedRanges` |
| `survives_hub_restart` | present, required: derived in every column |

The Hub was ready 38 seconds after its pod was made, the probes and the
image's examination included. The image of content (Python 3.13 and uv on
Alpine) was examined in a check pod and shown `usable`.

**An application was published through the Hub's API.** A FastAPI bundle
with a `uv.lock` was deployed with the client: the environment was built
in build pods, whose downloads passed the Hub's package proxy through the
agent (17 seconds), an instance started in a pod of its own (3 seconds), a
page was fetched through the Hub, the log was read from the volume. The
Hub's pod was deleted and made again: the same pod of content, the same
instance, answered through the new Hub, and the sweep of pods without a
row was open. The space was deleted: its pod, its directory and the
builds' claims of user ids were gone. A rule removed from the content
namespace showed as `fs_isolation` and `distinct_identity` missing within
the 450 seconds the script waits, and present again after it was put
back.

**What the cluster showed to be wrong, and was changed** (the changelog
has each):

*   A deployment was refused with the default `require`:
    `survives_hub_restart` was pending for builds, and for runs, which
    kept the Hub probing again without end.
*   The streams a build's agent opens for the package proxy were all
    refused by the Hub: every download of a build failed.
*   The Hub ran its backends' own clean-up once an hour, so the admission
    rules, due every five minutes, were probed once an hour, and a check
    pod stayed as long.
*   The probe of the memory limit was waited for until its time limit (90
    of the 120 seconds an establishment took): the cluster ends the
    container as a whole, the launcher with it, and no word of the end
    comes. And the one look at the pod's status after that wait, when it
    got no answer, left `resource_limits` pending, and with it every
    start of content refused.
*   `tini` could not pass `TERM` on to the Hub ("The Hub's stop" above).
*   `openseat-hub init-admin` established the backend as a start does
    (check pods, minutes); the first administrator is now made by the
    chart's Job.
*   The Hub warned at each start that its database's lock file "could not
    be given to the owner of its directory", which it need not be.

**What was open after the first cluster, and what was decided:**

*   **`openseat-hub check` did not say `ready` on NFS on that cluster**:
    the mounts in the containers read `rw,relatime`, without the
    `nosuid` and `nodev` that the persistent volumes and the node's
    mount have (runc 1.5.3 does not carry them over). `check` now judges
    the persistent volumes' mount options and the rules that make the two
    options of no use in a pod (see "What `check` examines"): on that
    cluster both lines are warnings, which the next run is to show.
*   **The probe of the memory limit sometimes gave no answer.** At
    three establishments of about fifteen (two of the Hub, one of
    `check`) `resource_limits` was left pending with "instances-a-memory:
    the probe gave no answer", on a busy node; the next establishment
    showed it partial as designed. A container the cluster ends for its
    memory ends with its launcher, so no word of the end comes, and when
    the wait for the workload gave up before the kubelet had written the
    end into the pod's status, the first look after it was taken as the
    last. The status is now waited for (20 seconds) whenever the probes
    were cut short, word or none. If it comes back, the reason now says
    what was seen in place of the answer (the launcher's word, the
    container's end in the status): that is what to read.
*   **A build's download that ends with nothing said.** Ten builds in a
    row failed with the tool's "tunnel error: unexpected end of file" in
    the five minutes after the Hub's pod had been killed (not stopped)
    and started again; the builds before and after, and every build of
    the harness, passed. The cause was not found. The agent and the Hub
    now each write a line when such a connection is closed before it
    reaches the proxy.
*   **An image some pod pulled by a tag** is not examined, by design: an
    image is examined only as it is listed and run, by its digest (see
    the table under "A one-node k3s without a registry"). A node that
    holds the image under a tag names it by the tag in every pod's
    status, also in one that names the digest. The refusal says what to
    do: list the image by its digest, let no pod of the cluster pull it
    by a tag, and import it into a node untagged (or remove the tag).
    An instance that already runs is kept, with a warning, and a start
    goes on when `imageID` names a digest the image was examined by.
*   **On a new database** the first Hub showed the sweep of pods without
    a row `SHUT` until it had been stopped in order once. It now opens it
    when no pod of the installation is there ("The Hub's stop" above).
*   **`tini` could not pass the stop on** (the Hub's pod runs under the
    runtime's default AppArmor profile): the Hub is now the container's
    first process by default.

Not tried: arm64, a second node, another network plug-in, another minor
release, R and Quarto content, an image from a registry, the cases of
`files-tests.sh` and `check-tests.sh` that need a second node or a fault
prepared by hand (they are printed as `SKIP` with what they need).

## Running the harness

`tests/cluster/kubernetes/run-all.sh` does all of this on a prepared
one-node cluster and prints one line for each case and a final count. It
runs on the node, as root, with `kubectl`, `helm` and `jq`. With k3s, an
NFS export of the node and this tree, these are the commands that were
used (the addresses are examples):

```bash
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml
packaging/kubernetes/build-images.sh --import-k3s | tee images.txt
export OPENSEAT_TEST_AGENT_IMAGE=$(awk '/^agent, in k3s:/ { print $NF }' images.txt)
export OPENSEAT_TEST_HUB_IMAGE=$(awk '/^hub, in k3s:/ { print $NF }' images.txt)
export OPENSEAT_TEST_CONTENT_IMAGE=$(tests/cluster/kubernetes/import-image.sh \
    tests/images/podman-test.Containerfile tests/images localhost/openseat-content/python | tail -n 1)
export OPENSEAT_TEST_NFS_SERVER=192.0.2.10        # the address the node mounts from
export OPENSEAT_TEST_NFS_EXPORT=/export/openseat # the exported directory, on this machine
cargo build -p openseat-cli
OPENSEAT_TEST_CLI=$PWD/target/debug/openseat tests/cluster/kubernetes/run-all.sh
```

It makes a release and two namespaces of its own (`openseat-h-<random>`;
`OPENSEAT_TEST_NAME_PREFIX` gives another beginning), a directory in the
export, and removes all of it at the end; the images stay. Its stages
are `chart` (chart-tests.sh), `install` (the volume's directory, the
AppArmor profile, the chart with the Job of the first administrator, the
Hub ready, a sign-in through a forwarded port), `status` (the protections
as above, the image usable, no check pod left), `content` (a FastAPI
bundle with a `uv.lock` deployed and fetched through the Hub, its log),
`runs` (a bash script's one-off run and a run of its schedule as pods
of kind `run`, each with its backstop `activeDeadlineSeconds`; a space
of finished files whose deployment's run leaves the page the Hub takes
and serves; no run pod and none of the runs' directories left),
`protections` (protections-tests.sh), `restart` (the Hub's pod replaced,
the same pod of content and the same instance after it, the sweep open),
`succession` (the Hub's pod replaced again while an instance runs: a pod
of another UID, the log line of the proof that the earlier pod is gone,
and the same instance answering within a minute of the new Hub's
readiness; then the same with the pod deleted by force, and the former
process, where its container still runs on the node, fenced, read from
its log through `k3s crictl` (`OPENSEAT_K3S_CRICTL`); on the cluster
below the kubelet ended the former container at once, so that case was
skipped),
`hubsocket` (a space of the Hub tests' `hub-socket` fixture gets its own
space from `OPENSEAT_HUB_SOCKET`, finds it in the pod's shared directory,
and its pod reaches neither a port of the Hub's pod nor its Service, beside
a control pod in `kube-system` that must reach both; a space of the `per-user`
fixture starts an instance for the administrator and tells it so; both
deleted again),
`delete` (the space gone, with its pod, its directory and the builds'
user ids), `check` (`openseat-hub check` in the Hub's pod, then
check-tests.sh), `files` (files-tests.sh) and `command` (a Job of
`hub.command.args`); `OPENSEAT_TEST_STAGES`
names the ones to run. The backend entry has the kind's default
`require`. It gives the chart the addresses of the API server's
endpoints and of the nodes as `network.extraExcludedRanges`. Most of
a run is the waits for the Hub's probe of the admission rules and the
runs of `check`.

On that cluster the whole run, every stage, against a cluster that held
nothing of it before, ended with `SUMMARY: 234 passed, 1 failed, 20
skipped` in 25 minutes and left nothing behind (no namespace, volume,
admission rule, directory in the export, node label or profile). The
one failure was a case of the harness itself, which took the runs' log
files for directories left; with it corrected, the stages `install`,
`status`, `content`, `runs`, `succession` and `delete` ended with
`SUMMARY: 45 passed, 0 failed, 1 skipped`. The skipped cases each
print what they need: a second node, an image prepared for the case, a
fault prepared by hand, the Hub driven through a failure, or a former
Hub container that still runs after its pod was deleted by force.

The workflow `kubernetes` (`.github/workflows/kubernetes.yml`) runs the
script on a hosted machine when it is started by hand and once a week,
never on a push; it has not run yet. See the head of the script for
every variable.

A later run of every stage on the same cluster, `hubsocket` included,
ended with `SUMMARY: 247 passed, 0 failed, 20 skipped` in 26 minutes and
left nothing behind.

### Several replicas on PostgreSQL behind Traefik

`tests/cluster/kubernetes/replicas-tests.sh` shows what pieces 6.3-A,
6.3-B and 6.3-C need a cluster for. It takes the variables of
`run-all.sh` and runs alone, after it: each release's admission rule for
NFS volumes refuses the volumes of another, so two releases of the chart
cannot be installed at once. It makes, in namespaces of its own
(`<prefix>-r-<random>-hub`, `-content`, `-db`, `-ing`): a CA and its
certificates; a PostgreSQL pod that answers only TLS, with the Hub's
role, database and schema; a Traefik v3 of its own, whose Ingress
provider watches only the Hub's namespace and needs no resource of the
whole cluster; and the chart on that database with
`cluster.balancer_cookie_value = "traefik"`. What the chart has no value
for is patched: the Hub's trust of the CA (`SSL_CERT_FILE`), and a
second replica, since the chart refuses `hub.replicas` above 1 (the
StatefulSet is scaled and the Role of the Hub's own pod names the second
pod). Both replicas read their keys from one secret
(`hub.keys.existingSecret`) made from the first replica's. The
PostgreSQL pod runs with the AppArmor profile `Unconfined`: under a
node's default profile that refuses signals between the processes of a
container, PostgreSQL's I/O workers are never woken and a connection
hangs in authentication. Its stages (`OPENSEAT_TEST_STAGES`) are
`deadline` (6.3-B), `replicas` (6.3-A) and `ingress` (6.3-C); the head
of the script says what each case does.

On the cluster above (one node, k3s 1.37, kube-router, NFS 4.2, Traefik
v3.8.2) its run ended with `SUMMARY: 51 passed, 0 failed, 0 skipped` in 17
minutes and left nothing behind. What it showed:

- **Deadlines (6.3-B).** With the database's container frozen through
  its cgroup, the Hub could confirm no deadline, and the agents stopped
  the three runs 112 s after the freeze (`run_grace` 2 minutes):
  a run that dies of TERM ended with exit code 143, one that ignores TERM
  was killed after the stop's 5 s with 137, one that exits 0 on TERM
  with 0. The kubelet's `finishedAt`, in whole seconds, was 0.35 s
  before the agent's mark for the first and the third, and 4.65 s after
  it for the killed one: within the 1 s tolerance before the mark. Once
  the database answered again, the first two were lost ("stopped at its
  deadline") and tried again, and the third counted as a success, not
  tried again.
- **Replicas (6.3-A).** A second replica joins once the administrator
  confirmed (`openseat admin nodes confirm --yes`); without it, it stays
  `joining` and its startup probe restarts its container every five
  minutes. Runs of five spaces asked of both replicas at once never had
  more than `max_instances` (5) pods of content; the starts beyond it
  ended `node.at_capacity` (a run so refused fails, it does not wait).
  A space runs at most `runs_per_space` (2) runs at once across the
  replicas. With the second replica stopped and then killed (its pod
  deleted, no TERM handled), the first cleaned the gone member within
  4 s, took the pod of its instance (the same pod) and its running run;
  the instance's Hub socket answered through the first replica 26 s
  after the kill, and the run's socket kept answering (72 of 73 asks
  after the kill). A lock on `claims.lock` held from the NFS server's
  side made a build's give back wait and be tried again until it was let
  go (the wait was logged 48 s into the lock).
- **Traefik (6.3-C).** Both replicas passed the test through the ingress
  at start (the first try can find that Traefik does not know the new
  pod yet; the next, 5 s later, passed). A value computed for a replica
  reached it 5 times in 5 with no cookie set again, and a value that
  names no replica got a new cookie. With the second replica draining,
  Traefik sent half of the new browsers to it, and each was answered by
  a 307 whose headers set Traefik's cookie twice, first the draining
  replica's value (Traefik's) and then the active one's (the Hub's), so
  the browser keeps the active one's and lands there. A browser with the
  draining replica's own value stays; once that replica holds no instance
  of the space it is answered `503 space.at_capacity`.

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

`tests/cluster/kubernetes/chart-outside-tests.sh` shows what the content-only
install for a Hub outside the cluster renders and refuses (a Hub's workload
beside it, no addresses, an unknown route, the relay without its authorities,
installation or ranges, relay values beside the direct route, an address that
is none), that the base rule admits the Hub's addresses on the agent's port
and nothing else, that open pods may not reach them, that the account has the
content Role and no Role on a Hub's own pod, and that only the content volume
is made. It needs `helm` and no cluster. `chart-tests.sh` also installs that
mode as a release of its own and asks the API server what it stored.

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
`tests/cluster/kubernetes/protections-tests.sh` looks at a Hub the chart
installed on a cluster with the AppArmor profile loaded and both images
there: the protections `openseat admin status` shows, that no check pod is
left, that removing the admission policy's binding makes `fs_isolation`
and `distinct_identity` missing within the housekeeping's interval and
that putting it back makes them present again, that the probes' marker
is at the volume's root and no content pod can open it, that a pod of the
content namespace gets no answer from another pod's agent, and, when two
entries of `[[images]]` name one image by its index and by its platform's
digest, that both show one id. It ran on a one-node k3s 1.37 as a stage of the harness; the cases that
need an image prepared for them were skipped there. See the head of the
script.

`tests/cluster/kubernetes/check-tests.sh` runs `openseat-hub check` in
the Hub's pod. On a sound cluster it expects `result: ready`, with the
default `require` too, and
it expects each fault to be named, with its cause, and the command to
fail: a rule removed, the network policies removed (the control run), a
namespace labelled for injection (read with the chart's own right), and
a right the chart does not give, given to the Hub's account in turn
(listing secrets, reading one, `exec` in a pod, a pod's log); and, for the faults that are a state of the cluster and that
whoever runs it prepares and names in `OPENSEAT_TEST_FAULTS`: no
enforcing plug-in, a manifest of another architecture, a mount with
`soft`, an export with root squashing, `runtime-default` on a node whose
default refuses signals, and the profile not loaded on a labelled node.
It also expects an index digest to be accepted, no probe pod, claim or
directory of a check to be left, and the data and keys directories to
stay as they were. It needs `kubectl` and `jq`, and looks for every
tool before it changes anything. What it removes or changes it first
saves without the server's fields, puts back when it ends however it
ends (an `EXIT` trap, also after a signal; a signal that comes while it
puts back is ignored), and reads again to see that it is as it was, by
its `spec`, labels and annotations; a label goes back to exactly its
state before, absent where it was absent. An object is put back with
`kubectl create`, and with `kubectl apply` only where one of that name
is there already and differs, so that what Helm made does not get the
annotation `apply` leaves. The saved copies are in one directory for a
release and its content namespace (`OPENSEAT_TEST_SAVED_DIR`, by
default `${TMPDIR:-/tmp}/openseat-check-tests-<release>-<content
namespace>`), with a file `owed` that lists what is not put back yet.
The script prints the directory, and the command that puts back by
hand after a kill (`kubectl create -f <the directory>`), in a line
`SAVED:` before it changes anything. A run that finds `owed` from a run
that was killed puts back from those copies first, a label to the state
that run saved, and only then looks at the cluster. Where something
cannot be put back it stops with `RESTORE FAILED`, the object, the
saved copy and the command to run by hand, and changes nothing more. `check-tests-selftest.sh` beside it
tries that part with a stand-in for `kubectl` and needs no cluster.
`check-tests.sh` ran on a one-node k3s 1.37 as a stage of the harness: the
faults it makes itself were each named, and the faults that must be
prepared by hand were skipped. See the head of the script.
