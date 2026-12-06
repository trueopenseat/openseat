# The image the neutral suite runs in on the `podman` kind (piece 4.3-L,
# `tests/research/podman-43f.sh` NEUTRAL): Python 3.13 on glibc, so that
# the fixtures' packages come as wheels (on musl, `libsass` of the Shiny
# fixture has none and needs a compiler), with uv in /opt/uv and bash,
# which the neutral suite's scripts run with. The other sections keep
# podman-test.Containerfile (Alpine), whose set-user-id program and
# checks they were proven with. What it copies is pinned by digest (the
# multi-architecture index), so that a rebuild gives the same image; a
# new digest is a deliberate change here.
FROM ghcr.io/astral-sh/uv:0.8.0@sha256:5778d479c0fd7995fedd44614570f38a9d849256851f2786c451c220d7bd8ccd AS uv

FROM docker.io/library/python:3.13-slim@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7
COPY --from=uv /uv /opt/uv/uv
