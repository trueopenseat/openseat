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
    synced and written past the cap), is built with the C125 round;
    its review is not yet made. Left: a Hub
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
    is built; its review is not yet made.
    The take-back at a start (C100) calls the deployer's
    `take_back_member`, which moves nothing until piece 5.2d1. The
    janitor ends a member and fails its deployments; the runs of an
    ended member are left as they are until piece 5.2d1.
    Left by the C125 round:
    *   A Hub that is cut off and still runs writes the end of its own
        deployment when its task ends, with an event of its own. When
        the janitor of another node wrote that end before, the
        deployment has two events `deployment.failed`, and with a
        shared log two results. Only an end written by the one writer
        (`write_end`, the recovery, the janitor) has the id that makes
        it one.
    *   The event of an end written by that writer has an id made from
        the time the row was ended. It stands at that time in the list
        of events. A client that follows a space's events and has
        read past that time does not get it from the follow; the list
        has it.
    *   A deployment that a cleaning recorded as succeeded, because
        its version was active, gets its late end from its node's next
        start only, and only when its log has a file.
    *   An end that a Hub of an earlier build wrote has an event with
        another id. Where its log is not on the janitor's node, the
        janitor of this build writes a second event for it while the
        ended member's row is kept (a day).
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

*   The C125 round of piece 5.2a3 and the C127 round of piece 5.2a2
    (stage 5), built together.
*   The C161 round (stage 4).
*   Round 5.2b1a of piece 5.2b1.
