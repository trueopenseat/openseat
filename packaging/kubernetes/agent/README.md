# The agent's image

The image a backend of the `kubernetes` kind names as `agent_image`
(`content.agentImage` in the chart). Every content pod runs two containers
from it: a first one that runs once, and the agent. The application's
container runs the operator's own image.

## What it holds

| Part | What |
| --- | --- |
| Base | None (`scratch`): no shell, no C library, no account file |
| `/usr/local/bin/openseat-agent` | The agent: the network side of a content pod. A static program |
| `/usr/local/bin/openseat-launcher` | The launcher: the program `shim` of `openseat-shim`, which the application's container starts as `openseat-launcher exec --socket <socket> ...`. A static program |
| User | `65532:65532`, a number. A pod sets its own user and group |

Both programs are linked static for musl, so neither needs anything of the
image it runs in. The build fails if one of them has a program interpreter
or needs a shared library.

## The first container: `--copy-launcher`

The application's image needs nothing of Open Seat. Its first process is
the launcher all the same: the pod's first container copies it from this
image into the pod's shared, memory-backed directory, and the
application's container, which mounts that directory, starts the copy.

```text
/usr/local/bin/openseat-agent --copy-launcher <shared directory>/openseat-launcher
```

That is the command the Hub's pod builder writes. The mode

*   reads `/usr/local/bin/openseat-launcher` (`--launcher-source <path>`
    names another file; the tests use it);
*   writes the copy under a temporary name in the destination's directory,
    gives it mode 0555, synchronises it and renames it over the
    destination, so the copy is whole or absent;
*   replaces a destination only if it is a regular file of the same user
    (the copy of an earlier run), refuses anything else there, and follows
    no symbolic link at the destination;
*   writes nowhere else: it works with a read-only root file system, as any
    user, with no capability, where the shared directory is writable by
    the user or by its group;
*   exits 0 only when the copy is whole, 1 when it is not, and 2 when the
    command line was not understood.

## Architecture

An image is for one architecture: `amd64` or `arm64`, the backend's
`architecture`. The launcher is copied into the application's container, so
the application's image must be of the same architecture. An application
image of another one is pulled all the same; its command then cannot be
executed and the Hub refuses the image as `backend.image_wrong_platform`.

## Building it

`packaging/kubernetes/build-images.sh` builds it, and the Hub's image, with
podman or docker; see [the chart's documentation](../../../docs/kubernetes.md#the-images).
The build compiles both programs inside a container (Alpine with the Rust
compiler `rust-toolchain.toml` names), so the machine needs no Rust. The
build context is not the checkout but a directory the script makes: the
workspace's `Cargo.toml` and `Cargo.lock`, `crates`, `xtask` and a file
`build-ca.pem`.
