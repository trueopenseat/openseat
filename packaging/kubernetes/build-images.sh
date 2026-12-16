#!/usr/bin/env bash
# Builds the two images a cluster needs, from this checkout:
#
#   <prefix>openseat-agent:<tag>   packaging/kubernetes/agent/Containerfile:
#                                  the agent and the launcher of a content
#                                  pod (the chart's `content.agentImage`)
#   <prefix>openseat-hub:<tag>     packaging/kubernetes/hub/Containerfile:
#                                  the Hub (the chart's `hub.image`)
#
# Both are compiled inside the build: the machine needs podman or docker,
# and neither Rust nor a C compiler. The build downloads the two base
# images and the crates of Cargo.lock, and the Hub's image the packages
# `tini` and `ca-certificates`; nothing else is fetched and nothing is
# pushed. What is compiled is what git tracks of the workspace, as the
# files are in the working tree now.
#
# The last lines name each image and its id on this machine. An id is not
# a digest: an image is pulled by the digest of its manifest, which a
# registry answers at a push and --import-k3s prints, and never by its id.
#
# Usage: packaging/kubernetes/build-images.sh [options]
#
#   --tag <tag>        The images' tag. Default: the version of Cargo.toml.
#   --arch <arch>      amd64 or arm64. Default: this machine's. The other
#                      one is compiled under emulation, which the machine
#                      must have set up (binfmt) and which takes long. The
#                      build fails if what it made is of another one.
#   --prefix <prefix>  What comes before the images' names, with its last
#                      `/`. Default: `localhost/`. For a registry:
#                      `registry.example.com/openseat/`.
#   --only <image>     `agent` or `hub`: build that one only.
#   --jobs <n>         How many compilations run at once. Default: one for
#                      each processor.
#   --ca-file <pem>    Certificates the build trusts beside the usual ones,
#                      where the network inspects TLS. Used by the
#                      compiling stage only; never part of an image.
#   --network <mode>   The network of the build's steps, as the tool's
#                      `--network` takes it (`host`, for instance).
#   --import-k3s       Import the images into the k3s of this machine
#                      (`k3s ctr images import`), so that a one-node
#                      cluster uses them without a registry. Needs root,
#                      or sudo, and images of this machine's architecture.
#                      Prints the references to give the chart.
#
# Environment:
#   OPENSEAT_CONTAINER_TOOL  `podman` or `docker`. Default: podman if it is
#                 installed, else docker.
#   OPENSEAT_K3S_CTR         The command that reaches the cluster's
#                 containerd, for --import-k3s. Default: `k3s ctr`.
#   HTTPS_PROXY, HTTP_PROXY, NO_PROXY (and in lower case) are passed to the
#                 build when they are set.
set -euo pipefail

die() {
    echo "build-images: $*" >&2
    exit 1
}

root="$(cd "$(dirname "$0")/../.." && pwd)"
here="$root/packaging/kubernetes"
tag=""
arch=""
prefix="localhost/"
only=""
jobs=""
ca_file=""
network=""
import_k3s=0
while [ $# -gt 0 ]; do
    case "$1" in
    --tag | --arch | --prefix | --only | --jobs | --ca-file | --network)
        [ $# -ge 2 ] || die "$1 needs a value"
        case "$1" in
        --tag) tag="$2" ;;
        --arch) arch="$2" ;;
        --prefix) prefix="$2" ;;
        --only) only="$2" ;;
        --jobs) jobs="$2" ;;
        --ca-file) ca_file="$2" ;;
        --network) network="$2" ;;
        esac
        shift
        ;;
    --import-k3s) import_k3s=1 ;;
    -h | --help)
        sed -n '2,51p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    *) die "unknown argument '$1'; see --help" ;;
    esac
    shift
done

cd "$root"
version="$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml)"
[ -n "$version" ] || die "no version found in [workspace.package] of Cargo.toml"
tag="${tag:-$version}"
case "$tag" in
*[!A-Za-z0-9._-]* | "" | [.-]*) die "'$tag' cannot be a tag: letters, digits and . _ - only" ;;
esac
case "$prefix" in
"" | */) ;;
*) die "--prefix must end with '/': '$prefix'" ;;
esac
case "$prefix" in
*[!a-z0-9._/:-]*) die "--prefix may hold lower-case letters, digits and . _ / : - only: '$prefix'" ;;
esac
case "$(uname -m)" in
x86_64) machine_arch=amd64 ;;
aarch64 | arm64) machine_arch=arm64 ;;
*) machine_arch="" ;;
esac
if [ -z "$arch" ]; then
    [ -n "$machine_arch" ] || die "this machine is $(uname -m): name --arch amd64 or --arch arm64"
    arch="$machine_arch"
fi
case "$arch" in
amd64 | arm64) ;;
*) die "--arch is amd64 or arm64, not '$arch'" ;;
esac
# The k3s of this machine runs images of this machine's architecture only.
if [ "$import_k3s" -eq 1 ] && [ "$arch" != "$machine_arch" ]; then
    die "--import-k3s is for the k3s of this machine, which is $(uname -m): it cannot run images of --arch $arch"
fi
case "$only" in
"") images="agent hub" ;;
agent | hub) images="$only" ;;
*) die "--only is agent or hub, not '$only'" ;;
esac
case "$jobs" in
*[!0-9]*) die "--jobs is a number, not '$jobs'" ;;
esac
if [ -n "$ca_file" ]; then
    [ -r "$ca_file" ] || die "cannot read --ca-file '$ca_file'"
fi

tool="${OPENSEAT_CONTAINER_TOOL:-}"
if [ -z "$tool" ]; then
    if command -v podman >/dev/null; then
        tool=podman
    elif command -v docker >/dev/null; then
        tool=docker
    else
        die "neither podman nor docker was found; install one of them"
    fi
fi
case "$tool" in
podman | docker) ;;
*) die "OPENSEAT_CONTAINER_TOOL is podman or docker, not '$tool'" ;;
esac
command -v "$tool" >/dev/null || die "'$tool' was not found"
for needed in tar sed awk mktemp; do
    command -v "$needed" >/dev/null || die "'$needed' is needed and was not found"
done

# The command that reaches the cluster's containerd, as words.
read -r -a k3s_ctr <<<"${OPENSEAT_K3S_CTR:-k3s ctr}"
if [ "$import_k3s" -eq 1 ]; then
    command -v "${k3s_ctr[0]}" >/dev/null ||
        die "'${k3s_ctr[0]}' was not found: --import-k3s needs the k3s of this machine"
    if [ "$(id -u)" -ne 0 ]; then
        command -v sudo >/dev/null || die "--import-k3s needs root, or sudo"
        k3s_ctr=(sudo "${k3s_ctr[@]}")
    fi
fi

# The compiler of each Containerfile is the one of rust-toolchain.toml.
rust="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)"
[ -n "$rust" ] || die "no channel found in rust-toolchain.toml"
for image in $images; do
    grep -q "^FROM docker.io/library/rust:$rust-[a-z0-9.-]*@sha256:[0-9a-f]\{64\} AS build\$" \
        "$here/$image/Containerfile" ||
        die "packaging/kubernetes/$image/Containerfile does not build with Rust $rust, the version of rust-toolchain.toml"
done

# The build context: what the workspace needs to compile, and no more. A
# checkout may hold a build directory of many gigabytes, which a build
# would otherwise copy, and files git does not track (an editor's, a
# key's), which have no place in a layer of a build. So the context holds
# the files git tracks, as they are in the working tree now: a change not
# yet committed is built, a file not yet added is not.
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/context"
sources=(Cargo.toml Cargo.lock crates xtask)
if command -v git >/dev/null && git ls-files --error-unmatch Cargo.toml >/dev/null 2>&1; then
    git ls-files -z -- "${sources[@]}" >"$work/files"
    [ -s "$work/files" ] || die "git names no file of the workspace"
    tar -c --null --no-recursion --files-from "$work/files" | tar -x -C "$work/context" ||
        die "cannot copy the workspace: a file git tracks may be missing from the working tree"
else
    echo "build-images: git does not answer for this checkout: the build context is ${sources[*]} as they are on disk, with every file in them" >&2
    tar -c "${sources[@]}" | tar -x -C "$work/context" || die "cannot copy the workspace"
fi
for needed in Cargo.toml Cargo.lock crates xtask; do
    [ -e "$work/context/$needed" ] || die "the build context lacks $needed"
done
if [ -n "$ca_file" ]; then
    cp "$ca_file" "$work/context/build-ca.pem"
else
    : >"$work/context/build-ca.pem"
fi

# OPENSEAT_ARCH: each Containerfile fails unless what it compiled is of
# this architecture, whatever base image the builder found.
build_args=(--platform "linux/$arch" --build-arg "VERSION=$version"
    --build-arg "CARGO_BUILD_JOBS=$jobs" --build-arg "OPENSEAT_ARCH=$arch")
if [ -n "$network" ]; then
    build_args+=(--network "$network")
fi
for name in HTTPS_PROXY HTTP_PROXY NO_PROXY https_proxy http_proxy no_proxy; do
    if [ -n "${!name:-}" ]; then
        build_args+=(--build-arg "$name=${!name}")
    fi
done
# Docker's builder adds a record of the build to the image, which makes
# it an index of two entries; the image alone is what a node needs.
if [ "$tool" = docker ] && docker buildx version >/dev/null 2>&1; then
    build_args+=(--provenance=false)
fi

# The id of an image on this machine: the digest of its configuration,
# which is not the digest of its manifest. No registry and no node knows
# an image by it.
id_of() {
    local id
    id="$("$tool" image inspect --format '{{.Id}}' "$1")" || return 1
    echo "sha256:${id#sha256:}"
}

# The architecture the tool holds an image as.
architecture_of() {
    "$tool" image inspect --format '{{.Architecture}}' "$1"
}

# The digest containerd shows for a name: the first word of its line
# that is one.
k3s_digest_of() {
    "${k3s_ctr[@]}" --namespace k8s.io images ls "name==$1" |
        awk 'NR > 1 { for (i = 1; i <= NF; i++) if ($i ~ /^sha256:[0-9a-f]+$/) { print $i; exit } }'
}

# Imports one image into the cluster's containerd, names it there by its
# digest as well as by its tag, and prints the reference by digest. A pod
# that names an image by digest finds it only under that name. The digest
# is the one containerd holds the image under, which need not be the one
# the building tool printed.
import_image() {
    local reference="$1" repository="${1%:*}" archive="$work/image.tar" digest named
    rm -f "$archive"
    if [ "$tool" = podman ]; then
        podman save --format docker-archive --output "$archive" "$reference" >/dev/null
    else
        docker save --output "$archive" "$reference"
    fi
    "${k3s_ctr[@]}" --namespace k8s.io images import "$archive" >&2 ||
        die "cannot import $reference"
    digest="$(k3s_digest_of "$reference")"
    [ -n "$digest" ] || die "$reference is not in the cluster's containerd after the import"
    "${k3s_ctr[@]}" --namespace k8s.io images tag --force "$reference" "$repository@$digest" >&2 ||
        die "cannot name $reference by its digest"
    "${k3s_ctr[@]}" --namespace k8s.io images ls --quiet "name==$repository@$digest" |
        grep -qxF "$repository@$digest" ||
        die "$repository@$digest is not in the cluster's containerd after the import"
    # The name by digest must lead to that digest: a pod that names the
    # image so is given what the name holds, and nothing checks it again.
    named="$(k3s_digest_of "$repository@$digest")"
    [ "$named" = "$digest" ] ||
        die "the cluster's containerd holds $repository@$digest as '$named', not as that digest"
    # The name by tag is taken away again, so that the node holds the
    # image by its digest alone. The Hub reads an image's id from the
    # `image` field of a pod's status, and for an image the node also
    # holds under a tag the runtime writes that tag there, not the id
    # (seen on k3s 1.37 with containerd 2.3): the Hub then shows the image
    # as not examined and runs nothing in it.
    "${k3s_ctr[@]}" --namespace k8s.io images rm "$reference" >&2 ||
        die "cannot remove the name $reference from the cluster's containerd"
    "${k3s_ctr[@]}" --namespace k8s.io images ls --quiet "name==$repository@$digest" |
        grep -qxF "$repository@$digest" ||
        die "$repository@$digest is gone from the cluster's containerd with its tag"
    echo "$repository@$digest"
}

summary=()
for image in $images; do
    reference="${prefix}openseat-$image:$tag"
    echo "build-images: building $reference for linux/$arch with $tool" >&2
    "$tool" build "${build_args[@]}" --file "$here/$image/Containerfile" \
        --tag "$reference" "$work/context" >&2 || die "the build of $reference failed"
    built="$(architecture_of "$reference")" || die "cannot read the architecture of $reference"
    [ "$built" = "$arch" ] ||
        die "$reference was built as '$built', not as $arch: the tool may hold a base image of another architecture under the same name; remove it and build again"
    id="$(id_of "$reference")" || die "cannot read the id of $reference"
    case "$id" in
    sha256:*[!0-9a-f]* | sha256:) die "cannot read the id of $reference: '$id'" ;;
    esac
    summary+=("$image: $reference (image id $id, not a digest)")
    if [ "$import_k3s" -eq 1 ]; then
        imported="$(import_image "$reference")"
        summary+=("$image, in k3s: $imported")
    fi
done

printf '%s\n' "${summary[@]}"
if [ "$import_k3s" -eq 1 ]; then
    echo "build-images: give the chart the references of the lines 'in k3s'. An image id is not a digest: never write it after '@'." >&2
else
    echo "build-images: an image id is not a digest: never write it after '@'. Push the images, and give the chart the digests the registry answers." >&2
fi
