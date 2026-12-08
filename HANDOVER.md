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
*   Piece 5.2a1 (members in the store): the C113 round is built; its review is not yet made.

*   Piece 5.2-H (the harness): the C114 round is built; its review is not
    yet made.
*   Piece 5.2a1 (members in the store) is built; its review is not yet made.
*   The Hub does not use the members yet: it joins nothing and holds the
    `hub` lease as in 5.1. Piece 5.2a2 brings that.

## Reviews not yet made

*   The second and third fix rounds of piece 4.3-H.
*   The third fix round of pieces 4.3-K and 4.3-I.
*   The C67 round (what the review of the C65 round left).
*   The C156 round (a kept record can be found again; a rebuild that cannot take its second look cancels).
