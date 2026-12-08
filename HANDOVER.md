# Work in progress

This file lists what is unfinished on this branch. It is removed when the
list is empty. Decision rows (C…) are in the specification repository,
`docs/designs/stage-4-containers.md` and `docs/designs/stage-5-cluster.md`.

## Stage 4: Podman

*   Four tests are left out whole on `podman` under C46 because their run waits
    for a file in the test's directory; a gate the run can see on `podman`
    would let them run.

## Stage 5: cluster (5.2)

*   Piece 5.2a1 (members in the store) is built; its review is not yet made.
*   The Hub does not use the members yet: it joins nothing and holds the
    `hub` lease as in 5.1. Piece 5.2a2 brings that.

## Reviews not yet made

*   The second and third fix rounds of piece 4.3-H.
*   The third fix round of pieces 4.3-K and 4.3-I.
*   The C65 round (what the review of the C64 round left).
*   The C153 round (a mark says that a run was started).
