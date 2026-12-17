# The Hub's image for a cluster

The image the chart's StatefulSet runs (`hub.image`). It is not the image
of [`packaging/container`](../../container/README.md), which is for trying
the Hub on one machine: that one runs content as the Hub's own user, says
"TESTING ONLY" in its labels, and carries Python and uv for it. Its entry
point and its user would suit the chart, but its contents and its labels
are for another use, so the cluster has an image of its own.

## What it holds

| Part | What |
| --- | --- |
| Base | Ubuntu 24.04, pinned by digest in `Containerfile` |
| First process | `tini -g`: it reaps every orphan, and passes a signal to the Hub's whole process group |
| The Hub | `/usr/bin/openseat-hub`, built with the release profile. The entry point is `tini -g -- openseat-hub`; the chart gives the arguments `serve --config /etc/openseat/hub.toml` |
| User | `openseat`, `10001:10001`: the chart's `hub.runAsUser` and `hub.runAsGroup`. No shell, no home of its own |
| Certificate authorities | The distribution's `ca-certificates`, for the Hub's own connections |
| Interpreters, uv | None. In a cluster content is built and run in pods |
| Configuration | None. The chart mounts `/etc/openseat/hub.toml` from its ConfigMap |

No file in the image has a set-user-id or set-group-id bit; the build fails
if one is left. It also fails if the Hub it compiled, or the base image, is
not of the architecture the image is built for, and if the Hub does not
start in the finished image as user 10001 (`openseat-hub --version`): a
shared library the image lacks is found at the build, not in the cluster.

## What the chart expects of it

The Hub's pod runs it as a user that is not root, with no capability, no
privilege escalation and a read-only root file system. The Hub writes only
where the chart mounts something:

| Path | The chart's value | What |
| --- | --- | --- |
| `/etc/openseat/hub.toml` | | The configuration, read-only |
| `/etc/openseat/keys` | `hub.keys.existingSecret` | Where a secret holds the keys: an init container copies them into `copy` (mode 0700, files 0400), read-only to the Hub |
| `/var/lib/openseat` | `hub.dataDir` | The shared volume |
| `/var/lib/openseat-state` | `hub.stateDir` | The Hub's own volume: the database, and the keys it makes |
| `/run/openseat` | `hub.runtimeDir` | The lock file, in memory |
| `/tmp` | | Temporary files |

The directories exist in the image, so another path in the values works as
well: the container's runtime makes a mount point that is missing.

## Building it

`packaging/kubernetes/build-images.sh` builds it, and the agent's image,
with podman or docker; see [the chart's documentation](../../../docs/kubernetes.md#the-images).
The Hub is compiled inside a container (Debian 12 with the Rust compiler
`rust-toolchain.toml` names), so the machine needs no Rust.
