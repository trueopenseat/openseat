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
or needs a shared library, or is not a program of the architecture the
image is built for.

## The first container: `--copy-launcher`

The application's image needs nothing of Open Seat. Its first process is
the launcher all the same: the pod's first container copies it from this
image into the pod's shared, memory-backed directory, and the
application's container, which mounts that directory, starts the copy.

```text
/usr/local/bin/openseat-agent --copy-launcher <shared directory>/openseat-launcher
```

That is the command the Hub's pod builder writes. `--copy-launcher` asks
for the mode only as the first argument; anywhere else the word belongs to
the agent's own command line. The mode

*   reads `/usr/local/bin/openseat-launcher` (`--launcher-source <path>`
    after the destination names another file; the tests use it);
*   writes the copy under a temporary name in the destination's directory,
    gives it mode 0555, synchronises it and renames it over the
    destination, so the copy is never partial: it is whole, or it is
    reported as failed;
*   replaces a destination only if it is a regular file of the same user
    (the copy of an earlier run), refuses anything else there and a
    destination written as a directory (`dir/`, `dir/.`), and follows no
    symbolic link at the destination;
*   writes nowhere else: it works with a read-only root file system, as any
    user, with no capability, where the shared directory is writable by
    the user or by its group;
*   exits 0 only when the whole copy is at the destination, 1 when the copy
    failed, and 2 when the command line was not understood.

A failure leaves the destination as it was, with one exception: when the
directory cannot be synchronised after the rename, the mode exits 1 with
the whole copy in place. It does not take the copy away again: what it
replaced is gone already, and a whole launcher harms nobody. The first
container has failed then, and its next run replaces the copy.

"Only a regular file of the same user" is hygiene, not a boundary. Every
container of the pod runs as the same user, so the rule tells an earlier
copy from something stray and does not tell the first container from the
application. The application can replace the launcher in the shared
directory. It gains nothing by it: nothing executes the launcher again
once the application's container has started.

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
build context is not the checkout but a directory the script makes: what
git tracks of the workspace's `Cargo.toml` and `Cargo.lock`, `crates` and
`xtask`, and a file `build-ca.pem`.
