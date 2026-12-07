# Work in progress

This file lists what is unfinished on this branch. It is removed when the
list is empty. Decision rows (C…) are in the specification repository,
`docs/designs/stage-4-containers.md` and `docs/designs/stage-5-cluster.md`.

## Stage 5: the copy back to SQLite (decision C61)

Points 1 to 9 are in the code. Not done:

*   Tests of point 10:
    *   marker formats: the first format (host, database, schema only), one
        without `to` or `port`, the same installation at a changed address
        (all start); another installation (refused, the port in the message);
    *   the race of point 1: the lease ended between the copy's lease check
        and its rename, a Hub on PostgreSQL opened then (refused, "still
        runs"), a rerun settles;
    *   a lease lost during the copy back (stays pending, nothing in place);
    *   a copy back while a Hub on PostgreSQL holds the lease;
    *   a crash after the marker is written and after the source is marked,
        each settled by a rerun and by a Hub; a command refuses a pending
        marker and leaves it;
    *   an older `hub.db` of the same installation put back under a pending
        marker (refused);
    *   after a copy back: a Hub on PostgreSQL with a new data directory,
        `backup` and `check` (refused or MOVED);
    *   the rename that replaces nothing; the new file's owner when root runs
        the command.
*   A marker written by root is not given to the data directory's owner.
*   Documents: `docs/postgres.md` ("Back to SQLite"), `docs/troubleshooting.md`
    (`storage.database_moved`, `storage.database_in_use`), `docs/cli.md`,
    `docs/upgrade.md`, and a CHANGELOG section.
*   Not run on this state: the Hub's test programs other than the copy's own,
    `xtask check-deps` and `check-kinds`, the Hub's library tests without the
    feature `postgres`.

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

## A test that failed twice and passed when repeated

`backends::nothing_of_a_space_falls_through_to_another_backend`: a stopped
backend was sent `RemoveRun`. Not reproduced. Places to look:

*   `BackendSet::remove_run` and `may_begin` do not look at whether the
    backend is stopped;
*   `Deployer::sweep_runs` calls `remove_left_run`, which asks every backend
    for a run recorded on none, a stopped one included (the likelier fault in
    the product);
*   the runner's own removal at the end of a run may land after the test has
    cleared what the backends recorded (a fault in the test).

First find which run the removal names: the first run, or the one refused on
the stopped backend. Then decide whether a removal on a stopped backend is
allowed at all before changing either side.

## Reviews not yet made

*   The second and third fix rounds of piece 4.3-H.
*   The third fix round of pieces 4.3-K and 4.3-I, and the last round of 4.3-L.
*   The C61 round, when it is finished.
