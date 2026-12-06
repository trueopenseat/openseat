# The image the `podman` kind's tests run instances in (piece 4.3-F): a
# Python for the conformance suite's test server, and a set-user-id copy
# of `id`, whose effective id must not change inside an instance.
FROM docker.io/library/python:3.13-alpine
RUN cp /usr/bin/id /usr/local/bin/id-setuid && chmod 4755 /usr/local/bin/id-setuid
