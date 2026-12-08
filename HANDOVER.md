# Work in progress

This file lists what is unfinished on this branch. It is removed when the
list is empty. Decision rows (C…) are in the specification repository,
`docs/designs/stage-4-containers.md` and `docs/designs/stage-5-cluster.md`.

## Stage 4: Podman

*   Four tests are left out whole on `podman` under C46 because their run waits
    for a file in the test's directory; a gate the run can see on `podman`
    would let them run.

## Stage 5: cluster (5.2)

*   Piece 5.2-H (the harness) is built; its review is not yet made.

## Reviews not yet made

*   The second and third fix rounds of piece 4.3-H.
*   The third fix round of pieces 4.3-K and 4.3-I.
*   The C65 round (what the review of the C64 round left).
*   The C154 round (the kind keeps its record of a start that failed after the mark).
