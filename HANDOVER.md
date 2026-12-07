# Work in progress

This file lists what is unfinished on this branch. It is removed when the
list is empty. Decision rows (C…) are in the specification repository,
`docs/designs/stage-4-containers.md` and `docs/designs/stage-5-cluster.md`.

## Stage 4: Podman

*   The `podman` job is still allowed to fail. It becomes required when it has
    passed on both hosted architectures with the neutral suite, the images
    journey and the moves (C145(6)).
*   Not yet shown by a hosted run: the neutral image with a compiler, and the
    fix of the four `e2e_variants` tests (the content type file's mode).
*   Not yet run on a real host: the changes of C145(1) and (2) (a neutral form
    refuses starts, runs and builds; a keep tag that cannot be added fails the
    start). A run of the sections IMAGE, NEUTRAL, CUJ and MOVE is needed.
*   Four tests are left out whole on `podman` under C46 because their run waits
    for a file in the test's directory; a gate the run can see on `podman`
    would let them run.

## Reviews not yet made

*   The second and third fix rounds of piece 4.3-H.
*   The third fix round of pieces 4.3-K and 4.3-I, and the last round of 4.3-L.
*   The C61 round (the copy back to SQLite).
