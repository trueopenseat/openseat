# Work in progress

This file lists what is unfinished on this branch. It is removed when the
list is empty. Decision rows (C…) are in the specification repository,
`docs/designs/stage-4-containers.md` and `docs/designs/stage-5-cluster.md`.

## Stage 4: Podman

*   Four tests are left out whole on `podman` under C46 because their run waits
    for a file in the test's directory; a gate the run can see on `podman`
    would let them run.

## Stage 5: cluster (5.2)

*   Piece 5.2-H (the harness): the C114 round is built; its review is not
    yet made.
*   Piece 5.2a1 (members in the store): the C113 round is built; its review
    is not yet made.
*   Piece 5.2a2 (the Hub joins as a member) is built; its review is not yet made.
*   The Hub joins its database as a member, holds the lock in its runtime
    directory, sends a heartbeat on PostgreSQL and rejoins after it was
    declared gone. It admits one member: several at once need the feature
    `cluster-preview`, which no release has. Not built yet: the janitor
    (5.2a3), the checks of the shared directory, placement, and moving a
    lost run. A node outside a process-id namespace cannot be given a
    runtime directory of its own, so the tests of several nodes at once
    need root (the `host` job).

## Reviews not yet made

*   The second and third fix rounds of piece 4.3-H.
*   The third fix round of pieces 4.3-K and 4.3-I.
