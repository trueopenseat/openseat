# The image the `podman` kind's tests run instances in (piece 4.3-F): a
# Python for the conformance suite's test server, and a set-user-id root
# program that prints its real and effective ids, whose effective id must
# not change inside an instance. Built from C: Alpine's `id` is busybox,
# which refuses to run under another name. Since piece 4.3-G also uv, the
# image's tool that builds Python environments, in /opt/uv. Since piece
# 4.3-L also bash, which the neutral suite's scripts (`script-bash` and the
# test types that run `/bin/bash`) run with. What it copies
# is pinned by digest (the multi-architecture index), so that a rebuild
# gives the same image; a new digest is a deliberate change here.
FROM docker.io/library/python:3.13-alpine@sha256:9ef1a599f863231c3d91e941389bfdc4a2d6070557243d54df1a4e57015b960e AS build
RUN apk add --no-cache gcc musl-dev
COPY setuid-id.c /src/setuid-id.c
RUN gcc -static -O2 -o /src/id-setuid /src/setuid-id.c

FROM ghcr.io/astral-sh/uv:0.8.0@sha256:5778d479c0fd7995fedd44614570f38a9d849256851f2786c451c220d7bd8ccd AS uv

FROM docker.io/library/python:3.13-alpine@sha256:9ef1a599f863231c3d91e941389bfdc4a2d6070557243d54df1a4e57015b960e
COPY --from=uv /uv /opt/uv/uv
COPY --from=build /src/id-setuid /usr/local/bin/id-setuid
RUN chown root:root /usr/local/bin/id-setuid && chmod 4755 /usr/local/bin/id-setuid \
 && apk add --no-cache bash
