# The image the neutral suite runs in on the `podman` kind (piece 4.3-L,
# `tests/research/podman-43f.sh` NEUTRAL): Python 3.13 on glibc, with uv
# in /opt/uv, bash, which the neutral suite's scripts run with, and a C
# and C++ compiler with the C library's headers: a fixture's package that
# has no wheel for the architecture is built from source (`libsass` of
# the Shiny fixture has none on musl, nor on glibc for aarch64). The other sections keep
# podman-test.Containerfile (Alpine), whose set-user-id program and
# checks they were proven with. What it copies is pinned by digest (the
# multi-architecture index), so that a rebuild gives the same image; a
# new digest is a deliberate change here.
FROM ghcr.io/astral-sh/uv:0.8.0@sha256:5778d479c0fd7995fedd44614570f38a9d849256851f2786c451c220d7bd8ccd AS uv

FROM docker.io/library/python:3.13-slim@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7
COPY --from=uv /uv /opt/uv/uv
# The compiler comes from Debian's archive at the time of the build: the
# packages are not pinned, and a build needs the network.
RUN apt-get update \
 && apt-get install -y --no-install-recommends g++ \
 && rm -rf /var/lib/apt/lists/*
