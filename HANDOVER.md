# Work in progress

This file lists what is unfinished on this branch. It is removed when the
list is empty. Decision rows (C…) are in the specification repository,
`docs/designs/stage-4-containers.md` and `docs/designs/stage-5-cluster.md`.

## Stage 4: Podman

*   Four tests are left out whole on `podman` under C46 because their run waits
    for a file in the test's directory; a gate the run can see on `podman`
    would let them run.
*   The C159 round (no host path in any refusal of a move, the sweep of
    outputs tested and going on after a failed removal) is built and
    reviewed. The C160 round, which answers that review (a move's
    preparation and removal of a space pass the rule; a directory of
    the host is replaced only where a path begins; the original detail
    goes to the Hub's log), is built; its review is not yet made. Its
    tests of the `podman` kind ran with the fake runtime only; the
    suites on a real Podman were not run here. The preparation that a
    move's deployment asks for at its activation passes the rule too
    and has no test of its own.
    Left by C159(4): a kept output waiting without a line in the run's
    log; a late record by a Hub that lost its lease (to be read with
    5.2d1); an older Hub reading a record with a tree limit; the build
    message quoting the shim's line. Left by C160(4): the same move on
    the `systemd` kind still names host paths; the two orderings the
    sweep's tests rely on. Also left: the keys of an error's detail are
    not looked at, only its texts; an address `file://` with a host
    name in front of the path stays.

## Stage 5: cluster (5.2)

*   Piece 5.2-H (the harness) is built and reviewed.
*   Piece 5.2a1 (members in the store) is built and reviewed, the small
    change after it (one reading of the clock in an ending) included.
*   Piece 5.2a2 (the Hub joins as a member): the C116 round and the C120
    round are reviewed. The C121 round, which answers the review of the
    C120 round, is reviewed. The C122 round, which answers that review
    (the log's result written last, a result that could not be written
    is no result), is built; its review is not yet made. Left: a Hub
    whose rejoin is refused still stops its instances, also in a build
    that admits one member; a deployment that was cut
    before its log had a file gets the rest of its end only from the
    join's answer, not from the logs; what C121(3) names (the hour's
    bound on a start's wait, the rejoin's flag after a panic, the strong
    reference a rejoin holds, a stop racing a rejoin, no test for a
    failed migration or a failed reopening); what C122(4) names (the
    whole log read to find the phase that was cut, the scan of the log
    directory at every start, the phase differing by which start wrote
    the end, a late success whose line says the database was out of
    reach, the owed ends of a node that was renamed). The host tests' new place
    for the member's lock (`/run/openseat-test-lock`) was not run on a
    host with systemd here.
*   Piece 5.2a3 (the janitor, retention under its lease, the commands
    that need the database alone) is built; its review is not yet made.
    The take-back at a start (C100) calls the deployer's
    `take_back_member` (built in round 5.2d1b). The janitor ends a
    member and fails its deployments, and after the wait records its
    runs `lost` (round 5.2d1b).
*   The Hub joins its database as a member, holds the lock in its runtime
    directory, sends a heartbeat on PostgreSQL and rejoins after it was
    declared gone. It admits one member: several at once need the feature
    `cluster-preview`, which no release has. Not built yet: the checks of
    the shared directory, placement, and the deadline of a run with
    the retry of a lost run on another node (5.2d2). The directory of the member's lock can be set with `[node]
    runtime_dir`; the harness gives each node its own with it, so the
    tests of several nodes at once need no root (the `cluster` job). Only
    the tests of a node in a process-id namespace of its own need root
    (the `host` job).
*   Piece 5.2b1 (the shared directory) is built, in two rounds (C117);
    the second also built what the review of the first found (C123,
    points 1 to 7). The review of the second round is not yet made. It
    has: the guarded threads and the storage state in `openseat-types`
    (`shared.rs`), with the pool of the process (`shared::install`,
    `shared::pool`) and the calls on files that the executor, the
    deployer and the proxy use (`shared::files`); the Hub's `shared.rs`
    (the checks before a member is active, the member's file under
    `members/`, the witness, the small write while stuck, what a member
    publishes, the trial as root through the helper, the log syncer)
    and `mounts.rs`; `/ready` with three answers; `503` for published
    output while the directory does not answer; `logs::Syncer` in
    `openseat-exec`; the helper's `place_new` and `probe_shared`
    (protocol 5); the refusal of a SQLite database on a mount with
    local locks; `tests/cluster_storage.rs` in the `cluster` job. A
    build with `cluster-preview` reads two variables for tests: a
    control file of a stand-in layer in front of the guarded calls, and
    a file of mount-table lines.
*   The pool is one for the process, installed by the Hub, and not an
    argument handed to the executor, the deployer and the proxy as the
    brief of 5.2b1 recommended: their functions on files are free
    functions with many callers. A test that needs a pool of its own
    is a test program of its own (`tests/output_stuck.rs` of the proxy,
    `tests/log_stuck.rs` of the deployer).
*   Not yet through the guarded threads, and named in the test
    `no_file_of_the_data_directory_is_touched_outside_a_guarded_call`
    (Hub, `shared.rs`): the thread that unpacks an upload; the trees of
    builds, runs and instances (`env/mod.rs` but for an environment's
    record, `runs.rs`, `process.rs`, the deployer's `deployment.rs`,
    `foreign.rs`, `runner.rs`); removals of trees run in a guarded
    thread without a time limit (`files::long`). A line of a
    deployment's log is written in a guarded call while the log's own
    lock is held, to keep the lines in order; after a write that was
    not answered the file is left alone for 10 s. The key lock of an
    environment is held while its record is read in a guarded call.
    Piece 5.2b2 names these trees anew and is the place to finish this.
*   Not shown from the plan's lines of 5.2b1: requests to a running
    instance while a directory stands still (the harness runs no
    service without packages from the network; the proxy's path to an
    instance makes no call on the directory); `/serving` (5.2e1; `/live`
    stands in); the ten minutes are two in the harness; a line of an
    instance read through another node (a run's line is, since the log
    API of instances lists the asked node's own instances until 5.2c);
    the no-replace rename is shown in the helper's tests, which need
    root (the `host` job); the line on a real NFS mount is run by hand.
*   The log syncer takes the logs of instances from the dispatcher and
    the logs of builds and runs from their directories (files written
    in the last 30 s, looked for every 5 s): nothing names the builds
    and runs of one node in one place before 5.2b2 and 5.2d.
*   A stuck node answers `404` once another member's heartbeat, written
    at least 10 s after the node became stuck, says "answers". Without
    that margin two nodes that lose the directory together answered
    `404` for some seconds, because one finds the outage up to 5 s
    before the other. So `404` comes up to about 60 s after a
    directory stands still, not within the plan's 40 s.
*   Piece 5.2d1 (runs of a member) is built, in two rounds (C124,
    C129). Round 5.2d1a: migration 22 (`runs.has_deadline`, written by
    a take and read by nothing yet); the gate of a space's runs in the
    store (`request_run`, `fire_run`, `take_run`, under the guard of
    the space's placement row); the writes as a run's holder
    (`end_run_as`, `insert_output_as`, `publish_output_as`,
    `move_run`); the watcher that belongs to one member and stops after
    a rejoin. `limits.concurrent_runs` is a limit of each node.
*   Round 5.2d1b is built; its review is not yet made. It has:
    -   `take_back_member` (C129(1)): at a rejoin in the same process
        and at a late start, each run that is going and names the
        earlier member is moved to this member and watched by a new
        task; a run that cannot be moved is stopped and removed, and
        its row is not written. The task of the earlier member returns
        from `record_end_of` instead of asking for ever.
    -   The store moves no run from a member that lives; `take_run`
        answers a take that was already made; `update_run_as` writes a
        running run as its holder (C129(2) to (4)).
    -   At a start the take-back comes before the runs are resumed and
        before the scheduler (C124(7)). A Hub whose join is refused at
        a rejoin stops every run it carries (`stop_carried_runs`,
        C124(8)); one refused after it had a new member row leaves the
        runs it took back.
    -   The janitor's third step (`janitor.rs`, `end_runs_left`): after
        the wait on both clocks each `running` run of the member is
        ended `lost` with the member as the condition
        (`Deployer::lose_run`, which calls `end_run_as` under the
        lease). There is **no store method `lose_runs_of`**: the end
        of a run as its holder already has the condition and the mail,
        so the janitor uses it. Every loss is `may_still_run` and is
        never retried by itself; the retryable `deadline` kind comes
        with 5.2d2. A waiting run of a deployment or rollback whose
        member is ended and cleaned is ended `cancelled`
        (`end_stranded_run`, C124(5)).
    -   `UNFINISHED_OF`, `DELETE_ENDED` and `RUNS_LEFT` count `running`
        runs only: a waiting run keeps no ended member.
    -   `sweep_runs` and `bind_running_runs` are per member among
        several members. The store's other readers of unfinished runs
        (`space_units`, the backend's "does anything still run", the
        deployment's check) still read every node's rows, as they
        answer for the space or the backend.
    -   Not built, by C129(5) and the plan: the deadline of a run and
        the retry of a lost run (5.2d2); a waiter of another node's run
        polls the row; the in-memory guards of a requeued run are per
        process; a request whose answer was lost is not asked again.
    -   `resume_runs` still moves the runs of every earlier row that
        `earlier_work` gives it, not only those the take-back left;
        the two do the same conditional move, so the second finds
        nothing. C119(2) for deployments (a rejoin can end a deployment
        that a task of the same process still drives) is left as it
        was.
    -   The tests that go back to the schema of the release before
        (`back_to_the_release_before` in `e2e_postgres.rs`, `members.rs`,
        `UNDO_22` in `upgrade_safeguards.rs`, the unit test of a restored
        database in `database.rs`) must undo every migration since: they
        failed after round a's migration 22 until this round. A new
        migration needs a line in each.
    -   Harness: `tests/cluster_runs.rs` of the Hub has lines H2 to H5
        (three tests of 2 to 5 minutes each, `cluster-preview`). H5
        ends `lost` on the harness's `process` backend, where a run's
        result is written by the Hub that started it; "ends
        `succeeded`" needs a `systemd` node, which the harness has
        not. H4's "its retry starts on another node" waits for 5.2d2.
        H6 is a changed comment in `tests/cluster_harness.rs`; the case
        of a schedule whose holder left a run going was not added.

## Reviews not yet made

*   The C122 round of piece 5.2a2 (stage 5).
*   The C160 round (stage 4).
*   Round 5.2b1a of piece 5.2b1.
