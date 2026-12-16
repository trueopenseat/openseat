#!/bin/bash
# Builds one image from a Containerfile and imports it into the k3s of
# THIS machine under its digest alone, for a one-node cluster without a
# registry (stage 6, piece 6.1-H): the image content runs in, for
# run-all.sh. It prints the reference by digest on its last line.
#
#   import-image.sh <Containerfile> <context directory> <name>
#
# for instance
#
#   tests/cluster/kubernetes/import-image.sh tests/images/podman-test.Containerfile \
#       tests/images localhost/openseat-content/python
#
# The name is a repository without a tag; the chart's
# `content.allowedImagePrefixes` must hold what is before its last `/`
# (here `localhost/openseat-content/`). It needs root (or sudo) for the
# cluster's containerd, podman (or docker), and the network for the base
# images. Environment: OPENSEAT_K3S_CTR, the command that reaches the
# cluster's containerd (default `k3s ctr`); OPENSEAT_BUILD_NETWORK, the
# network of the build's steps (`host`, for instance).
#
# Why by digest alone: a pod's status names an image the node also holds
# under a tag by that tag, and the Hub, which takes only an image's id
# there, then shows the image as not examined. So the tag the import
# needs is removed again.
set -eu

die() { echo "import-image: $*" >&2; exit 1; }
[ $# -eq 3 ] || die "usage: import-image.sh <Containerfile> <context directory> <name>"
file=$1 context=$2 name=$3
case "$name" in *:* | *@*) die "the name must be a repository without a tag or a digest: $name" ;; esac
if command -v podman >/dev/null 2>&1; then tool=podman; else tool=docker; fi
command -v "$tool" >/dev/null 2>&1 || die "neither podman nor docker was found"
read -r -a ctr <<<"${OPENSEAT_K3S_CTR:-k3s ctr}"
command -v "${ctr[0]}" >/dev/null 2>&1 || die "'${ctr[0]}' was not found: this is for the k3s of this machine"
[ "$(id -u)" = 0 ] || ctr=(sudo "${ctr[@]}")

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tag="$name:import"
build=(build --file "$file" --tag "$tag")
[ -n "${OPENSEAT_BUILD_NETWORK:-}" ] && build+=(--network "$OPENSEAT_BUILD_NETWORK")
"$tool" "${build[@]}" "$context" >&2 || die "the build of $tag failed"
if [ "$tool" = podman ]; then
    podman save --format docker-archive --output "$work/image.tar" "$tag" >/dev/null
else
    docker save --output "$work/image.tar" "$tag"
fi
"${ctr[@]}" --namespace k8s.io images import "$work/image.tar" >&2 || die "cannot import $tag"
digest=$("${ctr[@]}" --namespace k8s.io images ls "name==$tag" |
    awk 'NR > 1 { for (i = 1; i <= NF; i++) if ($i ~ /^sha256:[0-9a-f]+$/) { print $i; exit } }')
[ -n "$digest" ] || die "$tag is not in the cluster's containerd after the import"
"${ctr[@]}" --namespace k8s.io images tag --force "$tag" "$name@$digest" >&2 ||
    die "cannot name $tag by its digest"
"${ctr[@]}" --namespace k8s.io images rm "$tag" >&2 || die "cannot remove the name $tag again"
"${ctr[@]}" --namespace k8s.io images ls --quiet "name==$name@$digest" | grep -qxF "$name@$digest" ||
    die "$name@$digest is not in the cluster's containerd after the import"
echo "$name@$digest"
