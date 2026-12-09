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
    The C161 round, which answers the review of the C160 round (a path
    after `://` of any scheme when a `/` follows, and after a written
    `\n`, `\t` or `\r`), is built; its review is not yet made. Left by
    C161: `~name/`, a path glued to a character of a name, the tail of
    a path after a space, the keys of an error's detail, `file://host/`.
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
    is no result), is reviewed. The C127 round, which answers that
    review (the recovery's own ends remember a refused result, a
    dropped event leaves the end unwritten, the mark is checked,
    synced and written past the cap), is reviewed; the C130 round
    answers that review. Left: a Hub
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
    that need the database alone) is built and reviewed. The C125
    round, which answers that review (the janitor's own heartbeats
    judged by the time they cover; one writer for the end of a
    deployment, which asks the database; the tests the review named),
    is reviewed. The C130 round, which answers that review and the
    review of the C127 round (the heartbeats timed by the database,
    the event of an end sorted where it is written, a lock on the log
    around its end, no own event after another ended the deployment),
    is built; its review is not yet made.
    The take-back at a start (C100) calls the deployer's
    `take_back_member`, which moves nothing until piece 5.2d1. The
    janitor ends a member and fails its deployments; the runs of an
    ended member are left as they are until piece 5.2d1.
    Left by the C125 and C130 rounds:
    *   A Hub that is cut off and still runs records the failed try of
        a followed commit before it finds that another member ended
        its deployment. The writer whose event the store took records
        that try too: two tries for one deployment in that case.
    *   A task that still drives a deployment appends to the log
        without the lock of the log's end. With a shared data
        directory its lines can stand after the mark that the janitor
        of another node wrote.
    *   The key of an end's event is read from the events of the
        deployment's space, by their kind and their detail, under a
        lock on the deployment's row. It costs one read of the space's
        events for each end. A unique column would need a migration.
    *   When the retention of events removed the event of an end, a
        writer that finds the end owed writes the event again.
    *   A writer of an end that was cut between the event and the
        failed try loses the try: the commit is tried once more.
    *   A deployment that a cleaning recorded as succeeded, because
        its version was active, gets its late end from its node's next
        start only, and only when its log has a file.
    *   The log line at a start still says "taken back"; the documents
        say that nothing is moved.
    *   Of two flushes of the event queue at one time, one is told of
        a dropped event; the other may be answered that nothing was
        dropped.
    *   What C125(5) names: a command during a database slow for every
        node declares every member (Q83); retention's grace for a
        bundle uploaded again is one node's memory (with 5.2b2); one
        missed renewal restarts the count of the second wait; 5.2d1
        acts before a row is removed in a pass.
*   The Hub joins its database as a member, holds the lock in its runtime
    directory, sends a heartbeat on PostgreSQL and rejoins after it was
    declared gone. It admits one member: several at once need the feature
    `cluster-preview`, which no release has. Not built yet: the checks of
    the shared directory, placement, and moving a lost run (5.2d1). The directory of the member's lock can be set with `[node]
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
    (The C128 round below changed the deployment log and the long
    work.)
*   The C128 round, which answers the review of round 5.2b1b, is
    built; its review is not yet made. What it changed: a call given
    up by its caller no longer counts as a directory that did not
    answer, and on SQLite the directory's state never stops work
    (C128(1)); long work has at most eight threads and is counted
    (C128(2)); the deployment log has a queue and one writer for each
    log, `DeployLog::result` and `DeployLog::end_begun` are awaited
    (the writer writes each alone and syncs the file), and `LogEnd` has
    the answer `NotRead` (C128(3), C128(4)); the heal of an
    environment, the record read by `prepare`, the start's runtime
    directory and the export of instance logs make awaited guarded
    calls (C128(4)); a busy helper is asked again (C128(5)); the look
    for logs is bounded and does not overlap, and a single node on a
    local disk syncs nothing (C128(6)). Also: `openseat_types::shared`
    is built on unix only, so that the CLI builds for Windows again.
*   Left by the C128 round. A line that comes while more than 8 MiB of
    a deployment's lines wait to be written is left out, and the log
    says how many were; before, the source of the lines waited.
    `DeployLogs::read`, `read_bounded`, `tail`, `result` and
    `Deployer::deployment_error` still wait in the caller's thread:
    they are for tests and for code that is not a task, and tasks use
    `read_page`, `tail_of`, `result_of`, `lacks_result` and
    `error_of`. In the executor, `Envs::record` and
    `platform_changed` still wait in the caller's thread, and other
    direct file calls in `env/mod.rs` and `process.rs` (the rename
    before a removal, the build's scratch files, `spawn`, the run
    directories) are not converted: they belong to the trees of
    5.2b2. The heal of a build whose future was dropped waits for its
    guarded calls in the thread that drops it, since it must end in
    one poll. `write_owed_ends` lists the log directory unguarded.
    The test of a run's line read through another node runs on a
    local directory, where the file system carries the line; it says
    so, and nothing here shows the sync carrying a line from end to
    end. What C128(8) names is left as it is.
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
*   Piece 5.2c1 (placement), round a, is built; its review is not yet
    made. It has migration `0023_placement.sql`, `PlacementRepo` in the
    store with the rules, the port `Placement`, and the dispatcher's
    side (`place.rs`). The Hub gives its dispatcher no placement yet, so
    nothing of it runs in a Hub. Round b builds: the Hub's
    `placement.rs`, which is the port over `PlacementRepo` for the
    member's id of the moment (it changes at a rejoin);
    `Dispatcher::place_with` at the start; the look for spaces below
    their minimum, handed to `Dispatcher::below_minimum` (answer
    `NoSpec`: the spec is asked from the deployer; answer `Stale`: the
    spec is built anew); `Dispatcher::compare_places` at a join, every
    minute, after adoption and after a rejoin; `wanted` of a spec read
    with `wanted_of` before the settings are read; the documents and
    `cluster_limits.rs`.
*   Round a of 5.2c1 differs from its brief in this: the migration is
    23, not 22; the repository has `declare_place`, `wanted_of`,
    `placement_of`, `bound_instance` and `raise_wanted` beside the
    brief's methods, and only tests call `raise_wanted` until the
    writes that change a spec raise the number in their own
    transaction (5.2c2); an instance adopted at a start whose version
    is not the wanted one holds no place until the next comparison; a
    claim that was given after its 5 s were over leaves an entry
    nothing runs for, which the next comparison subtracts.
*   The minimum the dispatcher hands to a claim (`PlaceLimits.min`) is
    the minimum of the space in the cluster. A node on its own would
    have started that many itself; with a placement it starts none of
    them before it is told the space is short.

## Reviews not yet made

*   Round a of piece 5.2c1 (stage 5).
*   The C130 round (stage 5), which answers the review of the C125
    and C127 rounds.
*   The C161 round (stage 4).
*   Round 5.2b1a of piece 5.2b1.
*   The C128 round, which answers the review of round 5.2b1b
    (stage 5), and its merge with the C125 and C127 rounds: the mark
    of an end and the result are written by the log's one writer.
