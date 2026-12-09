# Work in progress

This file lists what is unfinished on this branch. It is removed when the
list is empty. Decision rows (C…) are in the specification repository,
`docs/designs/stage-4-containers.md` and `docs/designs/stage-5-cluster.md`.

## Stage 4: Podman

*   Four tests are left out whole on `podman` under C46 because their run waits
    for a file in the test's directory; a gate the run can see on `podman`
    would let them run.

## Stage 5: cluster (5.2)

*   Piece 5.2-H (the harness) is built and reviewed.
*   Piece 5.2a1 (members in the store) is built and reviewed. The small
    change after it (one reading of the clock in an ending) is not yet
    reviewed.
*   Piece 5.2a2 (the Hub joins as a member): the C116 round is built; its
    review is not yet made.
*   The Hub joins its database as a member, holds the lock in its runtime
    directory, sends a heartbeat on PostgreSQL and rejoins after it was
    declared gone. It admits one member: several at once need the feature
    `cluster-preview`, which no release has. Not built yet: the janitor
    (5.2a3), the checks of the shared directory, placement, and moving a
    lost run. The directory of the member's lock can be set with `[node]
    runtime_dir`; the harness gives each node its own with it, so the
    tests of several nodes at once need no root (the `cluster` job). Only
    the tests of a node in a process-id namespace of its own need root
    (the `host` job).
*   Piece 5.2b1 (the shared directory) is built in two rounds (C117).
    Round 5.2b1a is built; its review is not yet made. It has: the
    guarded threads and the storage state in `openseat-types`
    (`shared.rs`); the Hub's `shared.rs` (the checks before a member is
    active, the member's file under `members/`, the witness, the small
    read while stuck, what a member publishes) and `mounts.rs`; `/ready`
    with three answers; the refusal of a SQLite database on a mount
    with local locks; `tests/cluster_storage.rs` in the `cluster` job.
    A build with `cluster-preview` reads two variables for tests: a
    control file of a stand-in layer in front of the guarded calls, and
    a file of mount-table lines.
*   Left to round 5.2b1b: the executor's, the deployer's and the
    proxy's work on the data directory through the guarded threads (the
    source-reading test covers the Hub's `src` and the lock rule only);
    the syncing of logs; putting a tree in place without the no-replace
    rename, and the helper's new protocol version; the helper's trial
    as root (`check` says "not tried"; only the stand-in layer gives
    the finding `root is root`); `503` for published output while
    stuck. Not shown yet from the plan's lines: requests to a running
    instance and the balancer while a directory stands still, sixteen
    threads after ten minutes, the lines on the no-replace rename and
    on the syncing of logs, and the line on a real NFS mount, which is
    run by hand.
*   A stuck node answers `404` once another member's heartbeat, written
    at least 10 s after the node became stuck, says "answers". Without
    that margin two nodes that lose the directory together answered
    `404` for some seconds, because one finds the outage up to 5 s
    before the other. So `404` comes up to about 60 s after a
    directory stands still, not within the plan's 40 s.

## Reviews not yet made

*   The second and third fix rounds of piece 4.3-H.
*   The third fix round of pieces 4.3-K and 4.3-I.
