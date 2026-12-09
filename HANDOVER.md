# Work in progress

This file lists what is unfinished on this branch. It is removed when the
list is empty. Decision rows (C…) are in the specification repository,
`docs/designs/stage-4-containers.md` and `docs/designs/stage-5-cluster.md`.

## Stage 4: Podman

*   Four tests are left out whole on `podman` under C46 because their run waits
    for a file in the test's directory; a gate the run can see on `podman`
    would let them run.
*   The C159 round (no host path in any refusal of a move, the sweep of
    outputs tested and going on after a failed removal) is built; its
    review is not yet made. Its tests of the `podman` kind ran with the
    fake runtime only; the suites on a real Podman were not run here.
    Left by C159(4): a kept output waiting without a line in the run's
    log; a late record by a Hub that lost its lease (to be read with
    5.2d1); an older Hub reading a record with a tree limit; the build
    message quoting the shim's line.

## Stage 5: cluster (5.2)

*   Piece 5.2-H (the harness) is built and reviewed.
*   Piece 5.2a1 (members in the store) is built and reviewed, the small
    change after it (one reading of the clock in an ending) included.
*   Piece 5.2a2 (the Hub joins as a member): the C116 round and the C120
    round are reviewed. The C121 round, which answers the review of the
    C120 round, is built; its review is not yet made. Left: a Hub whose rejoin is refused still
    stops its instances, also in a build that admits one member; a deployment that was cut
    before its log had a file gets the rest of its end only from the
    join's answer, not from the logs; what C121(3) names (the hour's
    bound on a start's wait, the rejoin's flag after a panic, the strong
    reference a rejoin holds, a stop racing a rejoin, no test for a
    failed migration or a failed reopening). The host tests' new place
    for the member's lock (`/run/openseat-test-lock`) was not run on a
    host with systemd here.
*   Piece 5.2a3 (the janitor, retention under its lease, the commands
    that need the database alone) is built; its review is not yet made.
    The take-back at a start (C100) calls the deployer's
    `take_back_member`, which moves nothing until piece 5.2d1. The
    janitor ends a member and fails its deployments; the runs of an
    ended member are left as they are until piece 5.2d1.
*   The Hub joins its database as a member, holds the lock in its runtime
    directory, sends a heartbeat on PostgreSQL and rejoins after it was
    declared gone. It admits one member: several at once need the feature
    `cluster-preview`, which no release has. Not built yet: the checks of
    the shared directory, placement, and moving a lost run (5.2d1). The directory of the member's lock can be set with `[node]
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
*   Piece 5.2d1 (runs of a member) is built in two rounds (C124).
    Round 5.2d1a is built; its review is not yet made. It has:
    migration 22 (`runs.has_deadline`, written by a take and read by
    nothing yet); the gate of a space's runs in the store
    (`request_run`, `fire_run`, `take_run`, under the guard of the
    space's placement row); the writes as a run's holder (`end_run_as`,
    `insert_output_as`, `publish_output_as`, `move_run`); the watcher
    that belongs to one member and stops after a rejoin; the deployer's
    `tests/cluster_runs.rs` and the Hub's (line H1).
    `limits.concurrent_runs` is now a limit of each node.
*   Left to round 5.2d1b: `take_back_member` (still moves nothing), so
    after a rejoin in the same process a run that was under way stays
    `running` under the earlier member until the Hub starts again;
    losing the runs of a member that is gone (`lose_runs_of`); the
    sweep and the binding of runs for each member (`sweep_runs`,
    `bind_running_runs` and the store's readers of unfinished runs
    still look at every member's runs); ending the queued deployment
    runs of a cleaned member (C124(5)); the deadline of a taken run.
    A start resumes the runs of its node's ended rows as before and
    moves each to the new member first.

## Reviews not yet made

*   The second and third fix rounds of piece 4.3-H.
*   The third fix round of pieces 4.3-K and 4.3-I.
