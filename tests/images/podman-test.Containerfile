# The image the `podman` kind's tests run instances in (piece 4.3-F): a
# Python for the conformance suite's test server, and a set-user-id root
# program that prints its real and effective ids, whose effective id must
# not change inside an instance. Built from C: Alpine's `id` is busybox,
# which refuses to run under another name. Since piece 4.3-G also uv, the
# image's tool that builds Python environments, in /opt/uv.
FROM docker.io/library/python:3.13-alpine AS build
RUN apk add --no-cache gcc musl-dev
COPY setuid-id.c /src/setuid-id.c
RUN gcc -static -O2 -o /src/id-setuid /src/setuid-id.c

FROM ghcr.io/astral-sh/uv:0.8.0 AS uv

FROM docker.io/library/python:3.13-alpine
COPY --from=uv /uv /opt/uv/uv
COPY --from=build /src/id-setuid /usr/local/bin/id-setuid
RUN chown root:root /usr/local/bin/id-setuid && chmod 4755 /usr/local/bin/id-setuid
