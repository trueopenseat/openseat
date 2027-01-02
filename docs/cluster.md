# Nodes and members

A *node* is one host that runs `openseat-hub serve`. Every Hub joins its
database as a *member* when it starts. This page says what that means for
an installation today, and what an operator sees of it.

**A database on PostgreSQL can be served by several nodes at one time.**
The Hub records itself as a member, proves at a start that the Hub before
it on the same host has ended, and sends a heartbeat on PostgreSQL. A
node that is started beside a running one of another name joins as a
further member; there is no feature to turn on and no limit of two. A
SQLite installation has one node: a second Hub on the same database is
refused with `node.name_taken` (the same runtime directory) or
`storage.database_unavailable` (the same file).
Several nodes were tried on one machine only.

Nothing has to be configured. A Hub with the configuration of the
releases before starts and is the one member.

## The node's name

A node has a name: 1 to 40 lower-case letters, digits and `-`.

*   The name is `node.name` from the configuration when the key is set.
    It is checked as it is written.
*   Without the key, on SQLite the name is `local`.
*   Without the key, on PostgreSQL the name is made from the host's own
    name: letters in lower case, `-` in place of every character that is
    not `a` to `z`, `0` to `9` or `-`, cut to 40 characters. The host
    `Hub_1.example.com` is the node `hub-1-example-com`. Two hosts whose
    names give the same node name cannot both join; the second is
    refused with `node.name_taken` and sets `node.name`.

A name belongs to one host. `openseat admin nodes` and the messages show
it. See [`[node]`](./configuration.md#node).

## A member

Each start of a node's Hub is a new member, with an id of its own. The
table `nodes` of the database has one row for each. A member is
`joining` while its Hub starts, then `active`. It ends in one of these
ways:

| State | Why | When |
| --- | --- | --- |
| `left` | `stopped` | The Hub was stopped by the stop signal, and nothing it started went on running. |
| `left` | `stopped_running` | The Hub was stopped by the stop signal, and instances or runs went on without it. |
| `gone` | `succeeded` | A later start on the same host took over from it. |
| `gone` | `silent` | Its heartbeat stopped for longer than `cluster.node_timeout`, and the janitor of another member, a start, or a command declared it gone. On PostgreSQL the janitor of another member does so, or a start of the same node name; a start of another name leaves the row to the janitor. On SQLite, where there is no janitor, a start does so whatever its node's name. |

A Hub that is killed leaves its row as it was. The next start decides
what becomes of it.

Rows of ended members are kept for a day after they ended, and longer
while a command still waits for them; then [the janitor](#the-janitor)
removes them.

## The lock in the runtime directory

Every Hub, before anything else at its start, takes an exclusive lock on
the file `member.lock` in its runtime directory, and holds it for its
life. The runtime directory is `/run/openseat` for a packaged Hub, and
`run` inside the data directory for an unprivileged Hub that runs the
testing backend. The key [`node.runtime_dir`](./configuration.md#node)
names another directory for the lock; nothing else moves with it.

The lock is what proves, at the next start, that the earlier Hub of this
node has ended. A process number proves nothing: the number of a process
that ended is given to another one.

*   A Hub that cannot make the directory, or open or lock the file,
    refuses to start with
    [`node.runtime_dir`](./troubleshooting.md#noderuntime_dir), and
    names the directory.
*   The directory must be on the node's own machine. Nodes that share
    a data directory must each set `node.runtime_dir`: with the default
    inside the data directory they would share one lock, and only one of
    them could run.
*   The runtime directory must be local storage in memory (`tmpfs`), as
    `/run` is. `openseat-hub check` fails a runtime directory on a disk
    or a network file system.
*   The service manager must not remove the directory when the Hub
    stops. The packaged unit has `RuntimeDirectoryPreserve=yes`. `check`
    warns when the installed unit does not. Without it the lock file is a
    new file at every start, and a start never takes over at once.
*   `check` and the commands (`init-admin`, `rotate-keys`, `db copy` and
    the others) do not take the lock. They can run beside a serving Hub
    as far as each of them allows.

## What a start does

A starting Hub reads the rows of its own name and compares them with its
host:

| The earlier row | What the start does |
| --- | --- |
| There is none, or all are ended | It joins as a new member. |
| Not ended, or `left` as `stopped_running`, and this Hub holds the lock that the row names, in the same boot of the host | It takes over at once. The earlier row becomes `gone` with `succeeded`. The start takes up the instances and runs it finds on the host, as a restart always did. It does not wait for anything. |
| Not ended, same boot of the host, and another process holds the lock | It refuses with [`node.name_taken`](./troubleshooting.md#nodename_taken): two Hubs with one name on one host. |
| Not ended, and written by another boot of the host or with another lock file | It cannot know whether that process lives. When the row's heartbeat is older than `cluster.node_timeout`, the start declares the row gone and joins. While the heartbeat is fresh it waits, and after the wait it refuses. |

So a Hub that crashed or was killed, and that the service manager starts
again, serves again within a few seconds. Before this release a Hub on
PostgreSQL that was killed waited up to 30 seconds for its old lease.

A host that was restarted has a new boot and an empty `/run`. The Hub
then waits until the heartbeat of its earlier row is 30 seconds old,
which it usually is by the time the host is up.

On SQLite the lock on the database file already proves that no other Hub
runs. A start there takes over from every row that is not ended.

## The heartbeat, and a Hub that is cut off

On PostgreSQL a member sends a heartbeat every 5 seconds. Times are the
database's own, so the hosts' clocks do not matter. On SQLite no
heartbeat is written: a Hub that is left alone writes nothing for its
membership.

A Hub that cannot reach its database:

*   keeps serving its apps and its signed-in sessions, and its jobs keep
    running;
*   from 20 seconds after its last answered heartbeat starts no run,
    fires no schedule, starts no instance, and answers writes with
    [`storage.database_unavailable`](./troubleshooting.md#storagedatabase_unavailable);
*   carries on as the same member once the database answers again, if
    nobody declared it gone meanwhile.

Every write is checked on the server against the member's row before it
commits. A Hub whose member was ended commits nothing more as that
member.

## Rejoining

A Hub whose heartbeat is answered "gone" was declared gone while it was
cut off. It is the same process, and what it runs is still there. It:

1.  cancels the work of the earlier member that was under way;
2.  joins as a new member;
3.  ends, as the new member, the deployments and changes that the
    earlier member left unfinished. A deployment whose version had
    become active is recorded as succeeded; any other fails with
    `deploy.interrupted`, and its space can be deployed again at once.
    It takes its runs back. A run of a deployment or a rollback is
    ended, because that deployment ended with the earlier member. A
    job's run that was going and still names the earlier member is
    moved to the new member and goes on, and ends as any run does,
    with its mail, its retry and its output.
    A run that is no longer its own, because it was recorded `lost`
    meanwhile, is stopped at once and what is left of it on the host is
    removed; its record is not changed;
4.  is `active` again.

The readiness address `/.openseat-hub/ready` answers as it did before
throughout: a balancer does not take the node out for a rejoin.

A Hub that is refused when it rejoins stops its instances and leaves.
If it was refused before it had a new member row, it also stops every
run it was running and removes what is left of each; it writes nothing
to their records, and the janitor records them `lost` after the wait
below. If it was refused later, the runs it had already taken back are
left running. They belong to its new member: the next start of the
node on the same boot takes them back, and otherwise the janitor
records them `lost` after the wait.

## The janitor

On PostgreSQL one member at a time is the *janitor*: the one that holds
the lease `janitor`. Every 10 seconds it looks at the members and:

1.  declares `gone`, as `silent`, each other member whose heartbeat is
    older than `cluster.node_timeout` by the database's clock;
2.  cleans up after each member that is `gone`, and after each member
    that `left` as `stopped_running` and whose heartbeat is older than
    `cluster.node_timeout`: the deployments it left under way fail with
    `deploy.interrupted`, its leases end, and the event `node.gone` is
    written once for it. Its spaces can be deployed again at once. A
    cleaning fails deployments only. A change of settings that was
    under way names no node, and the janitor does not touch it;
3.  writes the rest of the end of each deployment that a cleaning
    failed, as for any other interrupted deployment: the event
    `deployment.failed` and, in the deployment's log, the phase that
    failed and the result;
4.  records as `lost` each run that a member left going, once the wait
    is over for that member (see below), and ends the waiting run of a
    deployment whose member is ended: no other node has the version it
    was to render. Other waiting runs are started by any node;
5.  removes the rows that ended more than a day ago, once none of
    their runs is still recorded as going.

The event `deployment.failed` of such a deployment is written once,
whichever node writes it and however often it tries: the database takes
one event of an end for each deployment. The event stands in the list of
events at the time it was written, after every event stored before it,
so a follower of the list gets it. The failed try of a followed commit
is recorded by the writer whose event the database took, and by no
other. The janitor writes the log only where the log's file is in its
node's data directory. With the shared data directory that every node
of a cluster mounts, that is every log that was begun. Two writers of
one log, a start of the node and the janitor of another node, take a
lock on the file in turn: the second finds what the first wrote and adds
nothing. A janitor that stops after a cleaning loses nothing: the next
pass, of this janitor or another, asks the database which ends are still
owed and writes them.

A node that was declared gone while it lived may still drive a
deployment. When that deployment's task ends and finds the deployment
ended by the cleaning, it writes no event of its own, and the log gets
the result of the end that the row has.

A node judges the others only while its own heartbeats cover
`cluster.node_timeout`: they were written one after the other, no two
of them further apart than 10 seconds, from `cluster.node_timeout` ago
until now, and there are 6 of them at least. A database that is slow
for every node therefore declares nobody, and a node whose own way to
the database is slow is declared by the others. A node that was paused,
for example while its machine was moved or a snapshot was taken, judges
nobody until its heartbeats cover the timeout again: another node that
was paused with it gets the time to write its own heartbeat first. The
heartbeats are timed by the database's clock, the clock by which the
other nodes are judged, and not by the node's own: the clock of a
virtual machine stands still while the machine is paused. When a node's
heartbeats covered the timeout and then one was late or was not
accepted, the node writes a line to its log that says that it judges no
other node until they cover the timeout again.

### The runs of a member that is gone

A run is ended by the node that holds it, and by no other. When that
node is declared gone, or left with runs going on, nobody can see how
its runs are doing: the node may be cut off and still running them. So
the janitor waits: `cluster.run_grace`, plus 10 seconds, plus a tenth
of `cluster.run_grace` or 30 seconds, whichever is longer, after the
member's last heartbeat by the database's clock, and as long again on
its own clock since it first saw the member ended. With the default
`run_grace` of 5 minutes that is 6 minutes.

*   A node that comes back within the wait takes its runs back, as
    described under [Rejoining](#rejoining) and below. Nothing of them
    is lost.
*   After the wait, each run that still names the ended member is
    recorded `lost` with `run.lost`. The event `run.lost` has
    `"detail": "may_still_run"` and names the member in `node`. The
    mail of a failed run is sent. **Such a run is not started again by
    itself, whatever `retries` says:** it may still be going on its
    node, and a second copy must not start beside it. Look at what the
    run changed, then start it again with `openseat run <space>`.
*   A node that comes back after the wait stops the run at once, before
    it is `active`, and removes what is left of it. It does not change
    the run's record, and an output the run stored late is not
    published.

Until its runs are decided, an ended member's row is kept, and a job
with `concurrency = "skip"` refuses new runs with `run.already_active`
while its run is still recorded as going.

On SQLite there is no janitor: the one Hub's start takes over from every
row that is not ended.

A start that finds earlier rows of its own node ended while the host
lived (declared gone while it was cut off, or left with runs going on)
takes back what those rows still run, and says so in its log. (The spaces
on one node that they hold: see
[A space on one node](#a-space-on-one-node).) It does
so before it takes up any other run and before it starts a new one:
each run that is going and names such a row is moved to the new member
and looked after again. On the `process` backend, which is for testing
only, a run whose Hub was killed leaves no result for the next Hub: it
is taken back all the same, and recorded `lost` when it is over.

Among several nodes each node removes the working directories of its
own runs. The directory of a run of another node is left to that node.
Once that node's member is ended, the node of its name removes the
directory with what the run left on the host, and any other node
removes the directory alone. A directory under `runs/` that no run's
record names is left alone unless a file in it says that the run was
started.

## Commands that need the database alone

`rotate-keys`, `init-admin`, `backend open`, `backend assign` and
`db copy` run only while no Hub uses the database. On PostgreSQL every
member counts:

*   a member whose heartbeat is younger than `cluster.node_timeout`
    keeps the command out, and the refusal names its node;
*   a member whose heartbeat stopped may still serve sessions and run
    jobs where nobody can see it, cut off from the database. The command
    waits for it: `cluster.run_grace`, plus 10 seconds, plus a tenth of
    `cluster.run_grace` or 30 seconds, whichever is longer, after its
    last heartbeat. With the default `run_grace` of 5 minutes that is 6
    minutes and 10 seconds. The refusal names the node and says how many
    seconds are left, and the node is declared gone;
*   a member that `left` while its runs went on does not keep the
    command out. The command names those runs on its standard error and
    leaves them running.

The refusal is
[`storage.database_in_use`](./troubleshooting.md#storagedatabase_in_use).
Stop the Hub on every node of the database, then run the command.

A command declares a silent member gone as the janitor's first step
does: when the member's heartbeat is older than `cluster.node_timeout`
by the database's clock. It does so also when it is refused. A command
sends no heartbeat, so the janitor's rule about its own heartbeats does
not hold for it: while the database is slow for every node, a command
finds every heartbeat old and declares every member. Each of those Hubs
joins again as a new member when the database answers, and its
deployments under way fail with `deploy.interrupted`. Run these commands
when the Hubs are stopped, not while the database is slow. The command
uses the `[cluster]` times of the configuration file it is given: give
it the file that the Hubs use.

## Stopping a Hub

A Hub that gets the stop signal ends its member's row itself, as `left`.
The next start does not wait for it. A Hub stopped while a job runs
leaves the row as `stopped_running`, and the next start on the host
takes over from it.

## Draining a node

`openseat admin nodes drain <node> [--deadline 30s]` takes a node out of
service without breaking what its visitors are doing. It is for an
upgrade, a reboot or a removal. It needs `server.nodes.manage` and
a database server (a Hub on SQLite has one node and refuses it with
`node.not_drainable`), and the node must be `active`; a node that is
`joining`, `gone` or `left`, the only active node, and a name that is no
node, are refused (`409 node.not_drainable`, `404`). That a node is the
only active one is read by the database in the transaction that drains it,
under the lock that a join and an activation take: of two drains of the
last two active nodes at once, one is refused. The command asks
before it drains, since a drain is not undone; `--yes` does not ask. `POST /api/v1/admin/nodes/{name}/drain`
takes the same, with an optional `deadline` as text such as `"30s"`, and
answers the node as `admin nodes` shows it. Asked again for a node that
already drains, it answers the same and keeps the first deadline.

The dashboard's Nodes screen drains a node too (`dashboard.md`): its
**Drain** button prepares a strong review of the kind `node_drain`, with the
deadline or none, that makes this same drain as the administrator after the
password and the node's name, with the guards above and their words. The
screen shows a node that drains with `drained_at` and its deadline, and the
versions a node lists and cannot start. A node that drains already is
refused when the review is prepared (`node.not_drainable`, with the time it
began); the drain is not
undone from the screen either.

Within one heartbeat (5 seconds) the node is `draining`, and from then on
it:

*   answers `404` on `/.openseat-hub/ready` and `200` on
    `/.openseat-hub/serving`;
*   starts no instance, run or build: a request that
    needs an instance it does not have gets `space.at_capacity` with a
    message that says the node is draining, and a build it is asked for
    fails with [`node.draining`](./troubleshooting.md#nodedraining). A
    deployment or rollback whose run waits for this node, and that no
    other node takes (its version is in this node's memory alone, or the
    space has no other holder), fails with `node.draining` too, when the
    node looks at it, and nothing was activated; deploy again, and another
    node takes it. A run whose version is stored while another node holds
    the space is left to that holder;
*   gives up the leases it holds (the scheduler's, the janitor's and the
    retention's) and takes none: the database refuses a lease to a member
    that drains and renews none for it, and the node asks again at every
    look until it has given each up; another node takes them within one
    lease period. The state of the member is read under the member's own
    lock, so that a drain cannot commit between that read and the commit
    of a lease, a run or a place that read the member as active;
*   is never named the holder of a space on one node, takes no run and no
    place, and counts for no space's minimum, so the other nodes start
    what its instances were making up. A node that holds a space kept on
    one node gives up its places once they are idle, though no other node
    holds a place yet: the space has no instance until another node
    claims it, which it can do from the moment the last place is given
    up (the holder is freed in the same step);
*   stops an instance of its own when the instance is idle (no request,
    no WebSocket) and the other members hold the space's minimum without
    it; an instance that is in use stays, with its visitors, until it is
    idle;
*   reports `empty`, which `admin nodes` shows as `draining (empty)`, when
    it has no instance, run or build. A node that is empty may be stopped
    without losing anything; its one-node spaces are then free for
    another node to take. A node that may run something it cannot see is
    not empty: a backend has not answered since the Hub started, or
    instances run whose space it cannot read. `admin nodes` (as a warning of
    the node), the dashboard and the Hub's log say which, and what to do.

A space that already has its `max_instances`, as one with a minimum equal
to its maximum has, is replaced all the same: the other nodes start up to
its minimum beside the instances of the draining node, so for a while more
than the maximum run, and never more than twice the maximum.

While twice the maximum run, no further instance starts. For a space with
a minimum and a maximum of 1 that is so from the moment its replacement
runs until the instance of the draining node has ended, and one open
WebSocket is enough to keep that one. Until then every deployment, every
restart, and every change of settings or secrets without `--force` that
starts a new instance is refused with
[`node.at_capacity`](./troubleshooting.md#nodeat_capacity); what ran
before goes on. Make the change again once the old instance has ended. A
drain without a deadline waits for as long as that takes, and a deadline
cannot be added later: asked again, the drain keeps the first one, or none.
So drain a node with such spaces with `--deadline`.

An instance of the space's current version that is in use on the draining
node also counts against the maximum when another node wants to start one
for a visitor. With a minimum of 0 and a maximum of 1, the other nodes
have no replacement and may not start one: they refuse new visitors with
`node.at_capacity` until that instance is idle and has stopped.

With `--deadline`, what is left at the deadline is stopped: the
instances, with their WebSockets, and the runs of this node; the stops are
asked again at every look until nothing is left. Without a deadline the
drain waits for ever. What the node cannot see it cannot stop: after the
deadline it still is not `empty`, and the warning says that the deadline is
over. Make the backend answer, and the node adopts and stops what it finds. Or
stop the Hub: its instances go on, the node leaves as `stopped_running`, and
[volumes](#who-may-still-use-a-volume) wait for it; then switch the host off.
Until then the node's one-node spaces are not free either. An instance that crashed counts as left until its
stop is confirmed, and a held space is freed only when the node has
nothing of it counted.

A node of the release before galaxies leaves a run of a galaxy's space that
it found at its start as it is: the node can be `empty` while the run goes
on, and the deadline does not stop it. Such a node must not run beside
galaxies at all. See
[Galaxies in a cluster](./upgrade.md#galaxies-in-a-cluster).

A drain is one way. A node does not become `active` again; stop it. A
node that was declared gone while it drained, and rejoins, is `draining`
from the write that activates it, with the deadline it had, and the row is
never `active` in between. The database carries it: at the join, the new
row copies when the node was drained (`drained_at`) and its deadline from
the newest row of the node's name that was drained. The copy survives a row that crashed while it joined, and the
cleaning of a gone row keeps the last drained row of a name until a newer
row carries it. So a host that reuses the name of a drained node comes
back draining, until the node is stopped in an orderly way. That stop ends
the drain, also when instances or runs go on without the Hub: it clears the
drain on every row of the name, and the next start is a new, `active`
member. The drain is not carried when no other member
is active when the node activates (it would leave the cluster with no
member that works): the node then comes back `active`, the Hub logs a
warning and records the event `node.drain_dropped`. That drain is over too,
and does not come back at a later start.

The check that a node is not the last active one counts members by their
state, not by the freshness of their heartbeat: a member that has gone
silent counts as active until it is declared gone, which takes up to a
minute, so a drain in that time may leave no member that works. Drain a
cluster whose members beat.

A joining node does not listen yet, so it answers neither address; a node
that was declared gone answers `503` on both until it has rejoined. A Hub
that stops with nothing left writes `left`, and its next start is a new
member that is `active`, as after any stop.

### What a balancer reads

| Address | `active` | `draining` | not `active` (a `joining` node does not listen yet), or the database away longer than `access.max_stale` |
| --- | --- | --- | --- |
| `/.openseat-hub/ready` | `200` | `404` | `503` |
| `/.openseat-hub/serving` | `200` | `200` | `503` |

`/.openseat-hub/ready` says whether to send new visitors to the node: a
balancer that reads `404` as "keep the browsers it has, send no new ones"
(the harness's balancer does, as does one that keeps a browser by a
cookie) lets the visitors of a draining node finish. `/.openseat-hub/serving`
says whether the node answers at all, and stays `200` for a node that
drains.

*   **Application Load Balancer.** Use `/.openseat-hub/ready` as the health
    check. An ALB takes `404` as unhealthy, as it takes `503`, and moves even
    sticky browsers away. Its draining node therefore goes in steps: until
    the failed checks have taken the node out (two of them, at the
    interval you set), the ALB still sends it new visitors and keeps the
    ones it has; once the node is out, new visitors go to the other nodes,
    and each visitor the node had is moved to another node at its next
    request, once, with no failed request. A WebSocket that is open is not
    moved: the ALB leaves a connection that is open to a target that fails
    its checks alone (the project's tests show it with the harness's
    ALB-like mode, not with a real ALB), so it stays open until its
    instance stops (when it has no more work), or at the latest until the
    node stops. Deregistering the target is another matter: its connections
    end after the deregistration delay. The Hub does not keep a
    visitor on a draining node behind an ALB, as it does behind a
    balancer that reads `404` as "keep the browsers"; use a deadline that
    gives a drain the time that the checks and the moving take.
*   **Traefik.** Use `/.openseat-hub/serving` as the health check of the
    service. It stays `200` while the node drains, so Traefik, which knows
    only up and down, sends the node new visitors and keeps its sticky ones
    until the node is out of its file: the drain does not change what
    Traefik does. To take the node out, delete its `url` line from the
    file after you have drained it (the file is watched). From then on new
    visitors go to the other nodes and each visitor the node had is moved
    to another node at its next request, once, with no failed request; a
    WebSocket that is open stays open until its instance stops or the node
    stops. Hub replicas on Kubernetes have no such file: there a draining
    replica sends new browsers to an active one itself (see [Several
    replicas behind Traefik](./kubernetes.md#several-replicas-behind-traefik)).

## Looking at the members

`openseat admin nodes` lists each member that is not ended, and those
that ended within a day:

```text
NODE     STATE   ID          PID   HEARTBEAT  STORAGE  RELEASE  PLATFORM             STARTED
hub-1 *  active  01a2…e734   4711  2s         answers  0.1.0    ubuntu 24.04 x86_64  2026-05-04T09:12:44.120Z
```

`*` marks the node that answered. `HEARTBEAT` is the age of the last
heartbeat by the database's clock; `-` on SQLite. `STORAGE` is whether
the node's data directory answers, as the node said with its last
heartbeat: `answers` or `stuck`, and `-` on SQLite. Below the table
there is a line `warning: node <name>: …` for each warning a node has
about its data directory. The same list is
`GET /api/v1/admin/nodes`, for an administrator's token with the `admin`
scope.

`openseat-hub check` prints, under `node:`, the node's name, the runtime
directory and what is wrong with it, which process last took the lock,
and on PostgreSQL the members, the difference between this host's clock
and the database's, and whether a Hub started here now could join. It
warns on a host that was suspended since it booted. Under `filesystem:`
it prints the mount of the data directory and what the checks of [The
data directory of a member](#the-data-directory-of-a-member) find
there: a problem on PostgreSQL, a warning on SQLite, where they stop no
start. It writes and syncs a file, and reads the files of the active
members. With a backend of the kind `systemd` it asks the helper for
the trial as root (the check `root is root` below) and prints whether
it passed; without one, or with a helper that cannot be asked, it says
that the trial is not tried, and why.

## Nodes must be alike

Each member records a fingerprint of each item below: for a key a
hash of the key with a fixed label, and for any other value a keyed
hash of the value under the cluster's secret key, so that a secret
written inline in the configuration cannot be guessed from the
members' rows. A fingerprint shows nothing of a key or of a value. The
keys are read after the join, so a start whose keys cannot be read
joins, ends what the earlier member left, and is refused by the start
itself; such a node records no fingerprints. A write of the
fingerprints that the database does not take is tried again for as long
as a join waits for a database that does not answer; then the start is
refused with
[`storage.database_unavailable`](./troubleshooting.md#storagedatabase_unavailable)
and the cause. A joining node compares its fingerprints with those of
the active member that has been a member longest among those that
record fingerprints. That member is the reference; when it ends, the
next oldest active member that records fingerprints becomes the
reference, without a line in the log, and a node that was compared may
then be the reference. A member of a release before this piece recorded
none: it is not compared, and the log and `openseat admin nodes` say
so. The first node has none to compare with, and its values become the
cluster's; two nodes that join while no member is active are both
first, and a difference between them is only shown. These items must
be equal:

*   the signing key, and the key that seals new secrets;
*   the platform (for example `ubuntu 24.04 x86_64`);
*   the path of the data directory;
*   the content mode, and the content domain and host;
*   `cluster.node_timeout` and `cluster.run_grace`;
*   for each backend, its name, its kind and the id range that owns a
    space's files (`isolation.uid_range`, or `space_uids` and
    `build_uids` of a `podman` backend);
*   the table `[rust]`, when it is not the default: a node that takes
    uploaded programs, or takes them up to another size, is not like one
    without the table. To change it, see [below](#changing-the-table-rust);
*   the keys of [`[galaxies]`](./configuration.md#galaxies) and
    [`[storage]`](./configuration.md#storage), `isolation.volume_gids` and the
    `volume_gids` of a `podman` backend;
*   the kind of the shared file system and, for NFS, its major version.

A joining node runs the checks of its own data directory first (see
below) and is compared with the cluster after them. A node that differs in one of them stays `joining` and is refused with
[`node.mismatch`](./troubleshooting.md#nodemismatch), which names the
items. A node that rejoins is compared again. These are only shown:
the interpreters, the tools, the mount's options, the images of the
backends that run content in images, whether each backend can set a
deadline for a run, and a fingerprint of the rest of the configuration
(`server.hub_host` is part of it). `openseat admin nodes` prints a
line under the table for each item in which a node differs from the
cluster, and `GET /api/v1/admin/nodes` lists them in `differences`. A
node with an extra R version still joins. `openseat-hub check` shows the
same: which node's values are the cluster's, what each other member
differs in, and what this host's own configuration differs in. It
reads the keys of this host and makes none; a Hub that starts makes
them where they are absent.

The key that seals new secrets is compared by its id and its value. A
node whose newest key differs from the cluster's missed a key rotation
or reads another keys directory, and it is refused. `rotate-keys` runs
only while every member is ended, and the keys directory is shared, so
no node should be ahead of the others.

`cluster.balancer_cookie` is compared too, and must be equal on every node:
a node that names another cookie than the others would send a browser to a
node the balancer does not read it for.

`strategy` of [`[cache]`](./configuration.md#cache) is compared when it is not
`none`. Change it as [the table `[rust]`](#changing-the-table-rust). `max_size`
is only shown when it differs.

### Changing the table `[rust]`

The nodes cannot take a changed `[rust]` one after the other: a node with
the new table is refused with `node.mismatch` while a member with the other
value is `active`. So the cluster is down for the change:

1.  Write the same `[rust]` into the configuration of every node.
2.  Stop the Hub on every node. A Hub that is stopped by its signal leaves
    by itself. A node that went down without one stays `active` until
    another node declares it [gone](#the-janitor), so wait for that before
    you stop the last Hub. `openseat admin nodes` shows it.
3.  Start one node and wait until it is `active`: its values are then the
    cluster's. Start the others.

A node that keeps the older table is refused from then on. `strategy` of
`[cache]` is changed in the same way.

## Galaxies

Every node serves the spaces of a [galaxy](./galaxies.md) as any other space.
A change on one node counts there at once and on the others soon:

*   a member added, changed or removed: within `access.cache_ttl` (30 seconds
    by default);
*   a galaxy role changed: within five seconds.

While a node of a release that does not know galaxies is in the cluster, no
galaxy is made and no space goes into one (`galaxy.cluster_mixed`). Do not
start such a node when there are galaxies: see
[the upgrade guide](./upgrade.md#galaxies-in-a-cluster).

The keys of `[galaxies]` and `[storage]` and the groups of volumes must be
equal on every node: one that differs is refused with `node.mismatch` (see
[Nodes must be alike](#nodes-must-be-alike)). To change one, stop the Hub on
every node, as for [the table `[rust]`](#changing-the-table-rust).

### Who may still use a volume

A volume whose writers are not shared has one space that writes. When that
space unmounts the volume, moves out or is deleted, instances and runs of
before may still have it: they end on their own time, on whichever node they
run. The Hub remembers the space until nothing of it can be left, and until
then no other space mounts the volume to write
([`volume.writer_taken`](./troubleshooting.md#volumewriter_taken)) and the
volume is not removed. The message says what is waited for:

*   an instance, a run, a deployment or a change that still goes on: until it
    has ended;
*   a space that was deleted: for one hour, since its places went with it;
*   a node that was declared gone: for one hour. A Hub that is cut off keeps
    serving, so its instances may still write;
*   another node that has just joined: for one hour from its start, because it
    may be ending instances of before. The Hub does not always know whether a
    node was there before, so a new node costs this hour too;
*   another node that says that it may run something it cannot count: for as long
    as it says so. That is a node with a backend that has not answered since the
    Hub started, or with instances whose space it cannot read. Stopping the Hub
    does not help: the instances go on, and the node then counts as one that
    left them running. Make the backend answer (for `systemd`, start the helper;
    the Hub's log names the backend and the reason), and make the space
    readable again by a new deployment. When that cannot be done, switch the
    host off: the node is then declared gone, and counts for one hour;
*   a node that stopped and left its instances running, or whose start was
    refused before it had taken them over: until it has been back for one hour,
    and for 24 hours at most;
*   everything, after `openseat-hub db copy`: for one hour from the copy.

A node does not wait for its own earlier start: a Hub knows what it runs as soon
as it has taken over the instances of before, a few moments after its start. So
on a single node a restart makes no volume wait. In a cluster the node must be
the same host, not started again since: a new host that takes the name of
another one waits an hour for that one, and so does a host for itself after a
reboot.

The same holds for turning shared writers off: it is refused while two spaces
write, or while one does and another one of before may still.

After that the Hub allows the next writer, whatever the node does. It cannot
see a host that it does not reach, so some things are yours to do:

*   Before a node stays away for longer than that, stop its instances with
    `openseat admin nodes drain` before you stop its Hub, or switch the host off.
*   A node that is cut off from the database for more than an hour goes on
    serving, and its instances go on writing. End the cut, or switch the host
    off, before another space writes to a volume that they use.
*   A space with a `drain_timeout` above 30 minutes can have instances that
    write for longer than the hour. Stop them before another space takes the
    volume over.
*   Keep the hosts' clocks together. The Hub allows a clock that is up to 60
    seconds ahead of another one. With more, a run or a deployment that began
    just before the unmount can be missed, and the next writer comes too early.

## The data directory of a member

With PostgreSQL, every Hub checks its data directory before it becomes
`active`. The checks are made for several nodes that share one
directory, and a single node passes them on a local disk without any
setting.

**What must be true of a shared directory.** Root on each node must be
root on the directory: a storage that maps root to another user ("root
squash") cannot be used, because the helper could not give a space's
files to the space's user. The export must be open to the nodes only,
because whoever can mount it as root can read every space's files and
secrets.

**What a Hub checks**, each with the name that the message gives:

| Check | What is refused |
| --- | --- |
| `mount options` | A network file system mounted with `soft` or `softerr`, with `nolock`, with `local_lock` other than `none`, or read-only. |
| `sockets` | The instances' sockets on the data directory's network file system. A socket belongs to one machine. Not made for a Hub whose backends are all of the kind `kubernetes`: their sockets are made and used inside one pod each. |
| `runtime directory` | The lock's directory inside the data directory, when that directory is a network mount or when a node of another name uses it. Set [`node.runtime_dir`](./configuration.md#node) to a directory on the node's own machine. |
| `write and sync` | The member's file cannot be written and synced under `members/` in the data directory, or the directory does not answer within 5 s. |
| `root is root` | The helper, as root, cannot do in the data directory what the Hub needs of it: make a directory, give it to a space's user and to an id that has no account, write into it again, take it back, and put a tree and a file in place without replacing anything. It tries all of that in a directory of its own under `probes/` and removes it. Only where a backend of the kind `systemd` is configured. A helper that answers that it is busy is asked again, five times at most, 2 s apart. Only a step of the trial that failed refuses the node; a helper that stays busy, or a fault of the helper itself, is a warning that the trial was not made. |
| `member's file` | The file of the oldest active member is missing here, or holds something else than its row says. |
| `not seen by another member` | No active member has read this node's file. |

A Hub that fails one of the first six stops with
[`node.filesystem`](./troubleshooting.md#nodefilesystem), which names
the check. Its row stays `joining`, with the message, for `admin nodes`
to show; a later start of the node takes the row over.

**Warned about, not refused:** `noac`, `actimeo=0` or `acregmax=0`
(attributes of files are then asked from the server every time, which
is slow, not wrong), and a network file system other than NFS 3, NFS 4
and GlusterFS ("not tried"). The warnings are logged at each start and
shown by `check` and by `admin nodes`. A FUSE file system that the
Hub does not know is taken for a network one and gets the same
warning. A trial as root that could not be made is a warning too: the
helper does not answer, or it is of an earlier release and does not
know the trial (upgrade the helper together with the Hub).

**Recommended, and not checked**, because nothing on one node shows
them: mount with `hard`; use one protocol version on all nodes; make the
export with `sync`. An application that passes files between its
instances sees a new file only when the attribute time of the directory
has passed; give such a mount a short one for directories (`acdirmax`).
The Hub itself needs none of these to see new files.

**Each member proves that it sees the directory the others see.** A
member writes the file `members/<its id>` in the data directory. The
file holds a random value that is also in the member's row. A joining
node reads the file of the oldest active member and compares it with
that member's row. Then it waits: every active member looks every 5 s
for joining rows that nobody has seen, reads the joining member's file
in its own directory, and records itself in the row when the content
is right. Only then does the node become `active`. A node on a copy of
the directory, even one made a moment ago, is never seen. After 15 s
it logs that, and `admin nodes` shows the same text as a warning on
its row. After 60 s without being seen, while another active member
says that its directory answers, the start ends with
[`node.filesystem`](./troubleshooting.md#nodefilesystem) and its row
stays `joining`: start it again with the real directory. While no
other member's directory answers it keeps waiting, because then nobody
could have seen it. A Hub that rejoins is never ended for this: it
waits, and asks again every 5 s, for up to an hour. The first node of
a database has nobody to wait for. An active member that cannot read
the file of a joining one says so once in its log. The files of ended
members stay for now.

**A directory that stands still.** A network file system that is not
reachable makes whoever calls it wait, sometimes without end. The Hub
makes its calls on the data directory in a set of at most sixteen
threads of their own, gives each call 5 s on PostgreSQL, and lets go
of a call that takes longer; the thread goes back to the set when the
call returns. A call that its caller gave up before the 5 s, as when
a download is cancelled, is not a call that was not answered. Long
work on the directory, such as removing or measuring a tree, has no
limit of time; at most eight of the sixteen threads do long work at
one time, and no long work is begun while a call waits for an answer
longer than 5 s. When no call was answered in time for 30 s, the node
is *stuck*:

*   it logs that and records the event `node.storage_stuck`;
*   it starts no instance, run or build, and its heartbeat goes on, so
    it is not declared gone;
*   `admin nodes` shows `stuck` in the column `STORAGE`;
*   it answers `404` on `/.openseat-hub/ready` while another active
    member said, in a heartbeat written at least 10 s after this node
    became stuck and not older than three heartbeats, that its
    directory answers. A balancer that reads `404` as "keep its
    browsers, send no new ones" then sends new browsers elsewhere.
    When the directory is stuck for every node, each answers `200`;
*   it tries a small write with a sync every 10 s, to a file of its own
    (`members/<its id>.try`), and takes work again when one is
    answered. A read alone could be answered from the node's memory
    while the server is away.

While the directory does not answer, a request for a space's published
output gets `503` with `Retry-After` within about 5 s, and a request
to an instance, the API and the heartbeat do not touch the directory
at all. A deployment is not held by its log: the lines go to a queue,
and one writer for each log puts them in the file. While a write of a
log is not answered, the lines that follow are not written to that
file; whoever follows the deployment still gets them. The result of
the deployment waits up to 5 s for such a write. If it still cannot
be written, the log has no result. The task notes that end in a file
in the node's runtime directory, not in the directory of the logs,
which may be the directory that refused the result. The next start of
the Hub writes the result into the log and writes no second event,
whichever way the deployment ended. The runtime directory does not
outlive a reboot of the host: a note is lost with it. The next start
still writes the result of that deployment from its stored record. What
is lost is only what the task noted: its message and its phase. The
note is in the runtime directory of the node whose task wrote it, even
when the data directory is shared. Only that node can read it. If
another node takes the work, it writes the result from the stored
record, and the note stays unread. An end is never written to
a log whose end could not be read, because that log may hold its
result already.

On SQLite a call has no time limit, nothing of this runs, and the
state of the directory never stops the node's work.

**What goes through these threads.** The checks, the member's file
and the small write; published output; the logs of instances, builds,
runs and deployments, read and written; putting an output or a bundle
in place and removing it; the record of a finished environment. Still
outside them, on the Hub's ordinary threads for slow work: unpacking
an upload while it arrives, and the trees of builds, runs and
instances that the backends make. On a directory that stands still
such a step waits until the directory answers. The next pieces of
stage 5.2 bring them in.

**The tree of an environment (piece 5.2b2).** An environment's tree has a
name for each build, `<key>.<claim number>`; the row of the environment
records the name (a tree built before claims is `<key>`). A deployment
that needs a build takes a *claim* on the environment in the database
first; a member that finds the claim held waits and does not look at the
directory. The build writes into a tree no one else uses. A rebuild, or
the repair of a tree that is not whole, is a new build under a new claim:
a tree is never built again in its place, so the instances that run from
the old tree go on. The tree that a rebuild replaces is the one the row
records when the build ends, read by the store in the same transaction
that records the new tree. It is an *old tree*; the holder of the lease
`retention` removes it a day later, once nothing holds it: no version
that uses the environment has an entry of a member that is not ended, no
run of such a version is unfinished, and nothing on the node of the
holder names it. A tree is held by every spec the node's dispatcher has
that names it, also for a space that has no instance (the default), and by
every instance of the node that runs from it. That is what holds the tree
where the Hub keeps no entries (SQLite).

A tree is *proved* when a deployment that ran from it has succeeded; the
database records the proved tree of the environment in the same
transaction that ends that deployment as succeeded. Until a new tree is
proved, only the space whose deployment builds it names it. Every other
space of the environment, on every node and after a restart of the Hub,
gets the last proved tree in its spec, and that tree is held, never an
old tree to remove, while it is the last proved one. An environment with
no proved tree gives its current tree. A rebuild raises the `wanted`
number of no space when it ends. The number of the other spaces that use
the environment is raised when the new tree is proved, so that every node
with a place of theirs gives the spec anew, built from the proved tree. If
the deployment fails, nothing moves: the other spaces keep the tree they
run from, which stays held, also after a restart of the Hub.

A proof never goes back. The end of a deployment proves its tree only when
that is the current tree of the environment or has a greater claim number
than the proved one; the end of a deployment that ran from an older tree and
comes after a newer proof is written alone and raises nothing. A succeeded
end that is written late, after a crash, follows the same rule, and proves the
current tree only when the environment was not built again after the
version was made (a rebuild since then made a tree the deployment never ran
from); otherwise it is written without a proof. The tree that
stops being the proved one counts its day before removal from the moment of
the proof, not from the rebuild that made it old; that day is longer than
the period of the clean-up pass, because specs on other nodes may name the
tree until that pass has moved them. The proof raises the `wanted` number of
the other spaces that use the environment except one that has a deployment
under way: its candidate was numbered with the old value, and that space is
moved by the end of its own deployment and by the clean-up. A spec is built
by reading the space's `wanted` number first and the tree after, so that a
proof between the two reads leaves a spec that is stale and is given again.

Nothing gives a space its spec anew while the space has a deployment of
this node or a change under way, or a giving of this node in flight (a
deployment on another node does not count: the space may need a place here
while it lasts): the check and the
giving are not split (the giving holds the space's gate until the spec is
handed over), and it holds for the Hub's own answer to a stale placement
as well. A giving that waits for its candidate is not superseded by the
next pass. The clean-up, on every node and with no lease, moves each space
that is not busy and names another tree than the proved one. What is owed is
read from the database each time; nothing is remembered between passes,
and a pass whose reading fails gives nothing and loses nothing. An instance of a spec that its space no
longer wants, found again at a start, names no tree and holds every old
tree of its environment. The holder asks again, under the lock of the
tree's key, right before it removes a tree. The same holder removes a tree
under the environments' directory that no row records, no claim is making
and no old-tree row names, and the note of a build beside it, when it is a
day old by the pass's clock. That day is its own and is not the grace of
an unused bundle.

**What a start touches.** A start removes no tree under the
environments' directory except the trees of the claims it lets go: those
of the members whose work it takes. It takes over the member it succeeds,
the ended members of its own name, and work that names no member row at all (rows of a
release before the members name `local`). It reads the unfinished work
and the logs that have no result before it reads the members, so a member
that joins in between has none of it, and writes owed ends only for what it
read; it reads the members again before the branch that is taken only when
no other member lives, so a member that joined meanwhile does not lose its
work. The store lets a claim go only for its holder or when its holder's
row is ended. A build of a member that lives, and the build of an
ended member of another name, are left as they are; the first is its
builder's, the second is the janitor's, and a tree no one owns is removed
by the pass above. The one note a start puts right is one an earlier
release left under a bare name, with no claim number (`.building-<key>`,
`.replaced-<key>`, `.removing-<key>`): no member builds under such a name
any more, so it is nobody's build, also on a shared directory. The
housekeeping of the Podman kind leaves the note of every claimed tree
alone, since it may be another member's build. A row that is `building` and that no claim holds is
judged by the tree it records (`ready` again when that tree is whole);
a row with no recorded tree is marked `failed` only where no ended member
of another name may have made the build. A cache's claim is released only
by the janitor, after the wait; no part of the Hub takes one yet.

**Logs across nodes.** A file that one node writes is on the file
server only once it is synced. On PostgreSQL each Hub therefore syncs,
once a second, the logs that are being written on its node: those of
its instances, and those of builds and runs written in the last 30 s.
It does so only where a Hub on another node can read them: where
another member exists, or the data directory is on a network file
system. A single node on a local disk syncs nothing, and says so once
in its log; it begins to sync within about 5 s after another member
has joined. The look for the logs of builds and runs reads at most
4096 names of a directory at a time, and a new look waits until the
one before has returned.
A reader opens a log again each time it looks, so a run's log can be
followed through any node, at most about a second behind. Nothing is
sent from node to node. On SQLite nothing is synced: one node reads
its own files.

**Putting a tree in place.** When the helper moves a space's data, it
never replaces what is at the target. Where the file system does not
know the rename that refuses to replace (some network file systems),
the helper opens the target's directory, sees that the name is free,
and renames; a single file is put in place by a hard link. A target
that holds something is an error, and nothing is removed.

**How slow a network file system is.** These are measurements on one
machine with an added delay, not a promise. With the client's caches
filled, an instance started from NFS as fast as from a local disk. The
first start on a node after a mount took about 3 s more for a Python
environment at a round trip of 0.6 ms and about 10 s more at 2 ms, and
about 1 s and 3 s for an R library. Building an environment there took
five to seven times as long as on a local disk.

**What was tried.** Several nodes were tried on one machine only: one
PostgreSQL server, one directory, a small balancer. No shared file
system and no cloud file service is named as supported.

**A single Hub on SQLite** keeps its database file in the data
directory. On a network mount a lock is all that keeps a second Hub
on another machine off that file. A Hub on SQLite refuses to start
with
[`storage.database_unsupported`](./troubleshooting.md#storagedatabase_unsupported)
when the mount keeps locks on each machine alone (`nolock`, or
`local_lock` other than `none`), and warns at each start on any other
network mount. `openseat-hub check` reports both as a problem.

## Where instances run

On PostgreSQL a space's limits hold for the cluster as a whole. Before a
node starts an instance it asks the database for a place, and gives the
place back when the instance ends. The database decides with the space's
`max_instances` and `min_instances`; a node that is refused starts
nothing, as a host without room, and visitors are served by the
instances there are. On SQLite the Hub is alone and decides by itself.

*   **The maximum.** At most `max_instances` of the space's current
    version run among the members. While a change replaces the version,
    the new version's first instance may bring the total up to twice the
    maximum, and never further: see **A change** below. So may a
    [drain](#draining-a-node), up to the minimum beside the instances of
    the draining node.
*   **The minimum.** A node does not keep a minimum of its own: the
    minimum is the cluster's. Every few seconds each node looks for the
    spaces that have fewer instances than their minimum, waits half a
    second for each instance of the space it has (at most ten seconds)
    and up to half a second more, at random, and then asks for a place.
    The nodes' looks are not aligned, so that a node cannot take more
    places of a minimum than the others while they are not yet asked: for
    the first 30 seconds that a space is below its minimum (counted by the
    node, from its first look that found it so, and again after a break of
    more than two looks), a node that holds more of the space's instances
    than an active member that can start instances, and is not draining,
    is refused. A member can start instances when its heartbeat says so
    and does not name the space's version as one it cannot start; whether
    it already has the space's spec does not matter, since a node gets
    the spec only when it looks or is asked. After the 30 seconds any node
    may take a place, so a node that cannot take its place delays the
    minimum by 30 seconds at most.
    After a node is lost, the other nodes make up the number within
    about a minute. A member that is `draining` does not count towards
    the minimum, so that others start before it stops.
*   **An instance that is not busy** is stopped to scale down only after
    the database has said yes, and never below the minimum. It goes on
    taking work while the question is open.
*   **After a start or a rejoin** a node compares the places it holds
    with what it runs, and then every minute. An instance it runs
    without a place is given one if there is room; otherwise the newest
    are stopped, and the event `space.over_limit` names them. An
    instance of an earlier version of a space, found at a start, has no
    place and drains.
*   **A change.** Every write that changes what an instance's
    specification is built from raises the space's number in the
    database, in the same transaction: a version made active, a change
    of settings, a secret set or removed, an attachment or an
    integration changed, a backend assigned. Each node reads the numbers
    of the spaces it has instances of every `cluster.poll_interval`
    (2 seconds by default) and builds the specification again when the
    number moved. It then replaces its own instances as a single node
    does: a new instance is ready before the old ones are drained. The
    old instances keep their places at the old number until they end,
    the new ones are counted at the new number. So the total never
    passes twice the maximum, and is back at the maximum when the change
    is over. A node with no instance of the space does nothing until it
    needs one. The write that raised the number also writes the space's
    minimum, once for the cluster, when the space's own settings set
    one.
*   **A node that lacks what the version needs** keeps the instances it
    runs, records the event `node.version_unavailable` once for the
    version, and publishes the version among those it cannot start. The
    other nodes serve the space. It builds the specification again when
    it finds that it can start the version.
*   **A node that is cut off** keeps running the old version, and an old
    secret, until it returns: for at most `access.max_stale`, after
    which it serves nothing that needs authorisation.
*   **What each node publishes.** With every heartbeat a node publishes,
    for each space it has instances of, the instances counted per
    version and the free slots of its ready instances; whether it can
    still start an instance within its host limits; and the versions it
    cannot start. A published value is at most 256 KB: a node with more
    to say leaves its spaces out. Readers ignore a value older than three
    heartbeats, and a member that is not `active`. It is used for
    `spare_slots` and for display, and by nothing that must be exact.
*   **Spare slots.** When the free slots the nodes publish for a space
    sum to less than its `spare_slots`, a node may add an instance, as
    for a request that waits. What is published is a few seconds old, so
    the cluster may briefly have an instance more than it needs, which
    scaling down removes.
*   **Where the instances run** is shown on the space's page, under "On
    the nodes", and in the `nodes` field of the space in the API: per
    node, the instances of each version, the free slots, whether the node
    can start more, and whether it cannot start the active version.
    Only collaborators and owners of the space see it.
    `openseat admin nodes` shows, per node, the number of instances it
    published.
*   **A user's own instance** (`identity = "start"`) runs on one node.
    The node writes the user's row in the database in the same
    transaction as the place, before it starts the instance, and deletes
    it when the instance has stopped or failed to start. A node that
    receives a request for a user whose row names another member starts
    nothing for that user and answers `503` with
    [`node.session_elsewhere`](./troubleshooting.md#nodesession_elsewhere);
    nobody else is affected. With a balancer that keeps browsers on their
    node this happens when the same user arrives a second way, from
    another device. When the member that holds the row is declared gone,
    its rows go with it: if its instance is in fact still running, the
    user may get a second one on another node, and the first node stops
    its own when it comes back and finds that the row is another's. The
    limits per user, the waiting limit and the back-off after crashes
    are counted by each node for itself: with N nodes the effective limit
    is up to N times the setting.
*   **Two nodes with different settings** of one space build different
    specifications, and each node's claims write the minimum of the
    specification it was built from. Keep the settings alike on every
    node.
*   A node that cannot reach the database starts no instance, counts
    no crash, and serves the sessions it has.

### Instances in pods: what a gone member leaves

With a backend that runs its instances elsewhere (the `kubernetes`
kind), a gone member's instances keep running in their pods. They are
not stopped by a timer. The janitor's cleaning gives their rows to the
member that cleans, which adopts exactly those (again every 30 seconds
while it cannot); its placement keeps those that have places and stops
the newest of the rest (`space.over_limit`). A running run there is
taken over by the same member, and its end is recorded there; the
janitor records it lost only when it cannot be moved. A new member of the gone member's own node name takes
its rows at once, without waiting for the cleaning. The backend's
`max_instances` and `max_memory` are counted from the pods' rows of every
member, in the transaction that writes a new pod's row: see [the
Kubernetes guide](./kubernetes.md#several-hub-replicas).

## The moving deadline of a run

Each run on a backend that can arm one has a deadline. The node that
holds the run moves it on while the node is well: the new deadline is
the time of the last good heartbeat plus `cluster.run_grace`, on the
boot clock of the host (a clock that does not follow changes of the wall
clock). The Hub does not keep the deadline: the helper arms a timer of
systemd bound to the run's unit, a podman run's supervisor reads a
file, and on `kubernetes` the agent in the run's pod is sent what is
left and counts it on its node's boot clock. The host stops the run at
the deadline also when the Hub is dead, stopped or cut off from the
database.

*   The helper reads the boot clock itself and arms the timer for what is
    left, so a difference between the Hub's clock and the helper's does
    no harm.
*   A run stopped at its deadline says `deadline` in its result, and is
    recorded `lost` with `"detail": "deadline"` after the janitor's wait
    (see [The runs of a member that is gone](#the-runs-of-a-member-that-is-gone)).
    Because it is known to be stopped, **`retries` starts it again**,
    also on another node.
*   A run that ends by itself between the deadline's mark and the stop
    keeps its own end.
*   A run is recorded as having a deadline only after the first one is
    armed. A Hub that dies before that leaves a run without one, which is
    not started again.
*   Whether a node's backends can arm a deadline is one of the items in
    which nodes are compared (see [Nodes must be alike](#nodes-must-be-alike)).

## A space on one node

A space whose data cannot be shared by two nodes (a SQLite file of its own,
a counter in memory, a lock file) is kept on one node with
`capacity.nodes = "one"` (see [project-file.md](./project-file.md#capacity)).
The default is `"any"`, and with one node the setting does nothing.

*   **The holder.** The first node that takes an instance or a run of the
    space writes its name into the space's row in the database as the
    holder. Every instance and run of the space is on the holder. Another
    node that is asked for one answers `node.space_elsewhere` (the holder's
    name is in the event `space.held_elsewhere`), and stops what it still
    runs of the space.
*   **Changing a space to `"one"`.** Where the space has instances on
    several nodes, the holder becomes the node with the most instances, the
    lowest node id when they are equal; a member that is draining is never
    named. The instances of the others end within the poll of the nodes (a
    few seconds, two minutes at most) and are not started again. A change
    of the space itself back to `"any"`, a succession, and freeing the
    space clear or move the holder. A claim of a node that does not ask for
    one node never clears it.
*   **Alike on every node.** Whether a space is limited to one node is
    decided the same way everywhere: `defaults.capacity.nodes` and the
    `nodes` that the operator's content types give are compared when a node
    joins, and a node whose values differ stays `joining` with
    `node.mismatch`. The operator's content type definitions are compared
    as a whole: the name and a digest of each file's text (the files are not
    evaluated at the join, and a setting made by an expression counts as
    much as one made by a text). Definition files must be identical on every
    node. A `content-types reload` compares the files on disk with those the
    other active nodes recorded: it goes on when at least one of them has
    the same, or when no other records any (a node that is alone), and is
    refused with `node.mismatch` otherwise. The operator who changes the
    files in a cluster changes them on every node, reloads the first node
    with `openseat content-types reload --first` (which goes on although no
    other node has the new files yet, and records the event
    `content_types.reload_first`), and then reloads each of the others with a
    plain reload, which matches the first. Until the last node has reloaded,
    the nodes differ in their definitions. A node records its files only
    once they are loaded (and not when a file was skipped); if the record
    cannot be written the reload says that the definitions are in use but
    not recorded, writes no `content_types.reload_first`, and is to be made
    again. A start
    or a join is compared with the oldest active member as before, and not
    with every active member, which would refuse each node restarted in a
    rolling change. A member
    that crashed and is still `active` counts with the files it recorded
    until it is declared gone; a plain reload needs another with the new
    files, and `--first` goes past it. An installation that sets these
    defaults sets them on every node before it joins another.
*   **A draining node.** A member that is draining is never named holder, and
    takes no run of a space that has no holder. The run of a space kept on
    one node waits (it stays queued) while no member may hold the space: no
    holder because the members are draining, have left, or are gone. A Hub
    on SQLite is its own member and holds its spaces.
*   **A holder that is gone.** The janitor frees the space of a holder that
    is gone (declared gone, or ended) after the same wait that it keeps
    before it records the runs of the member (see
    [The runs of a member that is gone](#the-runs-of-a-member-that-is-gone)):
    the wait is counted on the database's clock since the last heartbeat
    and on the janitor's own since it first saw the member ended, and the
    space is freed when both have passed. It writes the event
    `space.holder_freed` (with the node and the space). The next node that
    is asked for an instance or a run of the space becomes the holder, so no
    other node starts the space before the wait has passed. With
    `min_instances` above 0 a node starts it within the poll after the
    holder is freed; with `min_instances` 0 the space stays without a holder
    and without instances until a request or a run asks for it. A holder
    that left with nothing running is freed at once, as there is nothing to
    wait for. The administrator no
    longer frees a space by a change of `capacity.nodes`.
*   **The deadline of an instance.** What keeps two nodes from running the
    space while the old holder's Hub is dead or frozen is the same moving
    deadline as a run's (see
    [The moving deadline of a run](#the-moving-deadline-of-a-run)): an
    instance of a space whose settings say `"one"` is given a deadline as
    soon as it starts, on a backend that can arm one, and its node moves it
    on in the round it makes for runs. The host stops the instance at the
    deadline, which is before the wait of the janitor has passed. A holder
    that is frozen beyond the wait and wakes stops its instances of the
    space within seconds and before it is `active` again: while it joins
    as a new member it reads the holder of every space it has an instance
    of, and stops, with no grace (as a crash does), each instance of a
    space that another member holds. Where nobody holds the space it reads
    the space's own `nodes` setting from the database, not its own possibly
    stale copy of the spec, and stops the instances when that setting is
    `"one"` or cannot be read. From the moment it knows that it was
    declared gone until this is over it takes no place for any instance, so
    that it does not become the holder of an empty space by what it still
    runs. It then waits up to 30 seconds until each
    of them is retired (gone from the node's books, its stop confirmed; an
    instance that crashed is not gone until then); if they are not, the
    node does not become active and leaves. An instance of a
    space of `"any"` has no deadline.
*   **A node that comes back before its spaces are freed.** A Hub that was
    declared gone, and wakes or is started again on the same boot, takes
    back the spaces that its earlier member still holds. So does a Hub that
    was stopped in order with instances running, and is started again after
    the janitor cleaned its member: a slow upgrade is no worse than a crash
    of the same length. It keeps their
    instances, and moves their deadlines on as the new member's, when that
    member's last heartbeat is less than `cluster.run_grace` old. When it is
    older the instances' deadline has passed: the Hub stops what it still
    finds of them, takes the spaces back after that, and starts them anew
    when they are asked for. Once the whole wait is over nothing is taken
    back, also where the janitor has not freed the space yet. The database
    decides between the node and the janitor: whichever comes first has the
    space, and the other changes nothing. A member that left with
    nothing running gives nothing back. A space with an instance in a pod,
    which the janitor's member was given and stops, is not taken back; it
    is freed after the wait as before.
*   **A Hub that is started again.** An ordinary restart or an upgrade keeps
    the instances of the space: the new process succeeds the earlier member
    and gets its spaces and its places. Where that member ended
    and its spaces were freed meanwhile, the new process is a new member
    that has none. It then stops, with no grace, each instance of a
    space on one node that it finds on the host, before it takes a place
    for anything and before it serves; the next request, run or poll starts
    the space at the node that takes it. If the instances are not gone
    after 30 seconds, or the database does not say whether a space is on one
    node, the start fails, and the next start tries again. A backend that
    cannot list its instances at the start is looked at by the same rule
    when it lists them. The Hub starts no waiting run until this is over,
    but for the backends that cannot list: a run of a space on such a
    backend makes the node the space's holder, and should the Hub end just
    then, its next start keeps an instance from before.
*   **A backend that cannot arm a deadline cannot serve a space on one node
    in a cluster.** Where nodes share a database, an instance of a space on
    one node that has no deadline could run on after another node took the
    space, so the node fails closed: on a backend that cannot stop an
    instance at a deadline (the `process` kind, a `systemd` host whose
    helper does not say it can arm one, a podman container made without a
    Hub socket directory) no instance of such a space is started and no
    place is claimed, so the node does not hold the space; an instance whose
    first deadline is not armed is stopped at once, with no grace, and
    counted a failed start (if that stop fails the instance stays on the
    books, and so does its place, and it is stopped again); an instance
    found without one (adopted, or started before the node had a
    heartbeat) is stopped, with no grace, in the Hub's next round of
    deadlines, before that round reads the runs, so a store that cannot be
    read does not delay it. The same round stops an instance that was never
    armed when the backend answers that it has no deadline to give, or
    refuses one; one that was armed before is left to run when a later
    extension fails, and is stopped by its deadline. The deadline
    of a podman instance is written before its container is made. On
    systemd the helper arms the timer in a request after the unit starts:
    for the moment between the start and the answer, normally under a
    second, the unit has no timer, and a Hub that dies exactly then leaves
    the unit without one until the janitor's wait has passed and another node
    claims the space; this window is not closed in this release. On SQLite
    (one Hub) nothing of this applies. An instance that ran before the space
    was set to `"one"` is given one in the next round. One that has been
    given a deadline keeps being extended until it ends, also when the
    space is set back to `"any"`. A Hub that is started again adopts its
    instances without knowing whether one was armed, so an instance of a
    space that went from `"one"` to `"any"` while the Hub was down is
    stopped at its old deadline, at most `cluster.run_grace` later, and the
    scaler starts it again. Only a cluster on PostgreSQL arms them.
*   **A succession.** When a member is replaced by a start of the same name,
    the spaces it held pass to the successor.
*   **A deployment** is made by the node that receives it, and its run (the
    render of a project, a build) goes to the holder of the space: the
    holder runs it, and the node that took the command waits for it.
*   **A browser that reaches another node.** With `content.mode =
    "subdomain"` and a request for a page (a `GET` that accepts HTML), the
    node does not answer `503`. It sends the browser to the same address
    with a cookie that names the holder, and a balancer that keeps a
    browser on a node by that cookie sends the second request to the
    holder. A node that has not been told within the last two seconds who
    holds the space holds the first page request while the claim of a start
    is in flight, a second at most, so that the holder is reached by the
    second request. It waits only for a claim that is under way: a start
    that is held back, a claim that failed, or a node that is the holder
    answers the starting page at once, as does a node that has not yet built
    the space's specification (it builds it within the poll of the nodes,
    two minutes at most, and until then answers the starting page). A space
    of a user's own instances kept on one node says where the session is by
    the arrival of the request (`node.session_elsewhere`) and does not
    hold the page. The cookie is named by `cluster.balancer_cookie`; it has no
    domain, the path `/`, and is `Secure`, `HttpOnly` and `SameSite=Lax`
    (without `Secure` only where `server.allow_insecure_cookies` is on).
    The address is the one the node routed the request by, never a
    forwarded header. Without the key, or in the `host` and `same-origin`
    modes, or for a request that is not a page, the answer is `503` with
    the code
    [`node.space_elsewhere`](./troubleshooting.md#nodespace_elsewhere), the
    holder's name in the header `X-Openseat-Held-By`, and `Retry-After: 10`:
    a client may ask again after ten seconds.
*   **The holder's name may be two seconds old.** A node that was told who
    holds a space believes it for two seconds before it asks the database
    again. When the holder is freed, or the space passes to a third node,
    within that time, the answer (and the redirect) may still name the
    earlier holder. The node that takes the space over itself forgets the
    earlier holder as soon as it has its place.
*   **A balancer that does not read the cookie.** The redirect sets a second
    cookie, `openseat_elsewhere`, for ten seconds. It is a cookie of the
    host of the space that was asked for (it has no `Domain`), so a
    browser sends it back to that space's address only, and the cookies of
    other spaces are not touched. A browser that arrives again with it gets
    `503`, not another redirect, so that the redirects do not loop.
*   **The application's own cookie of that name.** A `Set-Cookie` of the
    application that names the balancer cookie is removed from its
    response in both content modes: an application cannot move its
    viewers between nodes.

`openseat-hub check` warns of such a space when content is addressed by
path (`host` or `same-origin`) and more than one node is a member; a space
that sets nothing counts as one when `defaults.capacity.nodes` is `"one"`.

**Where it is supported.** The redirect works behind a balancer whose
cookie the Hub may set, and the Hub's tests run it against the harness's
balancer only. It is **not supported behind AWS Elastic Load Balancing or
Traefik**, whose cookies are their own: use `capacity.nodes = "any"`, and put
work that must happen once for the cluster in a scheduled job (see [Sticky
sessions and scheduled jobs](#sticky-sessions-and-scheduled-jobs)).
`openseat-hub check` warns of such a space in a cluster. The one exception
is Hub replicas on Kubernetes behind Traefik with
`cluster.balancer_cookie_value = "traefik"`: there the Hub computes the
value of Traefik's cookie for the holder's replica (see [Several replicas
behind Traefik](./kubernetes.md#several-replicas-behind-traefik)).
HAProxy and nginx are not tested: a balancer set up for the cookie should
be tried before a space depends on it.

### The confirmation of a second node

A space that keeps data a second node cannot share, and sets no `capacity.nodes`, would run on two
nodes at once when a second node joins. The second member therefore stays
`joining`, with the cause `node.unconfirmed`, until an administrator
confirms once for the installation:

    openseat admin nodes confirm          # lists the spaces with data that set no value
    openseat admin nodes confirm --yes    # confirms

`openseat admin nodes` shows the state. The confirmation is recorded in
the database (`GET` and `POST /api/v1/admin/nodes/confirmation`) and is
asked once; a third node is not asked. Every member that still runs
instances counts as another node here, a draining one too. Set `capacity.nodes` on the spaces it
names first, or confirm knowing that they will run on every node.

## `[cluster]`

Four keys set how nodes watch each other. They are used only with
PostgreSQL, and every node of one database must have the same values.
See [`[cluster]`](./configuration.md#cluster). `node_timeout` is the
age of a heartbeat at which the janitor, or a start of the same name on
another boot, declares a silent member gone. `run_grace` sets how long a
command that needs the database alone waits after the last heartbeat of
a member that went silent, and how long the janitor waits before it
records that member's runs as `lost`. `balancer_cookie` (optional) names
the cookie the balancer in front of the nodes keeps a browser on a node by;
see [A space on one node](#a-space-on-one-node).

## The supported balancers

A cluster is reached through a balancer that keeps each browser on one
node. Two are supported, and the project's tests run its cluster lines
behind both. The tests do not run a real AWS balancer: they run the nodes
behind an ALB-like mode of the test harness's own balancer, and a real
Traefik.

1.  **AWS Elastic Load Balancing, an Application Load Balancer** (first):
    [Behind AWS Elastic Load Balancing](#behind-aws-elastic-load-balancing).
    The tests run the nodes behind the harness's ALB-like mode, not a real
    ALB: it has its own opaque cookie, a health check on
    `/.openseat-hub/ready` that takes a node out for a `404` or a `503`, and
    an ALB's forwarded headers (it passes a client's own `X-Forwarded-Host`
    on).
2.  **Traefik v3**: [Behind Traefik](#behind-traefik). The tests run a real
    Traefik with the files quoted below in front of real nodes.

[HAProxy and nginx](#haproxy-and-nginx-examples-not-tested) have example
configurations here and are not tested.

What every balancer must do:

*   keep a browser on a node with a cookie of its own, so that a browser's
    session stays on one node ([Sticky sessions and scheduled
    jobs](#sticky-sessions-and-scheduled-jobs));
*   ask a node's readiness address and send nothing to a node that fails
    it: `/.openseat-hub/ready` answers `200` on a node that serves, `503`
    on one that is not active or whose database was not reached within
    `access.max_stale`, and `404` on one that is draining; these answer on
    any host name and need no sign-in. An ALB counts a `404` as down, like a
    `503`; Traefik reads `/.openseat-hub/serving`, where a draining node
    answers `200` ([What a balancer reads](#what-a-balancer-reads));
*   send `X-Forwarded-For` and `X-Forwarded-Proto`, and have its address in
    `server.trusted_proxies`, which takes addresses and ranges
    (`10.0.1.0/24`): a peer inside any entry is believed for those headers.
    Without that the Hub takes the request for plain HTTP although TLS ended
    at the balancer: it refuses the `POST` for its origin rule, sets cookies
    without `Secure`, and reports the balancer's address as the client's.
    `X-Forwarded-Host` differs: an ALB passes a client's own on and sets
    none, so behind an ALB set `server.forwarded_host = false` and the Hub
    routes by `Host` alone; Traefik drops the client's and sets its own, so
    the default (`true`) is safe there;
*   pass WebSockets (`Upgrade: websocket`) with HTTP/1.1 to the node and
    keep the connection to it.

## Sticky sessions and scheduled jobs

Behind AWS Elastic Load Balancing and Traefik **interactive content runs
on any node**. The balancer's own cookie keeps each browser, and so its
session, on one member, and each member runs its own instances of a space.
Nothing is forwarded between members, and the Hub does not choose a
browser's node: neither balancer lets it.

What this means for an application:

*   What an instance keeps in its memory or in files of its own is the state
    of the browsers that are on its node. A browser that moves (its node is
    taken out or stopped, its cookie expires or is deleted) meets another
    instance, which does not have it. Keep what must survive in a database.
*   There are as many instances as nodes (at least `min_instances` on each).
    An instance cannot count on being the only one, so a background thread
    in it, a refresh of a cache, a cleanup or a report is made once for each
    node.
*   **Work that must happen once for the whole cluster belongs in a scheduled
    job or script, not in an instance.** A schedule fires once for the
    cluster (a firing is one database update that succeeds once), and a run
    is taken by one member at a time. See [schedules.md](./schedules.md) and
    [jobs.md](./jobs.md#the-operators-limits).
*   A space with `capacity.nodes = "one"` is **not supported** behind either
    balancer: it asks the Hub to send a browser to the node that holds the
    space by moving the balancer's cookie (see [A space on one
    node](#a-space-on-one-node)), and these balancers' cookies are not the
    Hub's to move. `openseat-hub check` warns when a cluster has such a
    space (or `defaults.capacity.nodes = "one"`) and points here. The
    warning reads the setting of each space and of `[defaults]`; a content
    type that sets `nodes` itself in the capacity its plan gives is not read
    by `check`.

## Behind AWS Elastic Load Balancing

An Application Load Balancer changes its addresses within its subnets, so
single addresses in `server.trusted_proxies` stop matching. List the
subnets of the balancer as ranges instead, for example
`trusted_proxies = ["10.0.1.0/24", "10.0.2.0/24"]` (example private
addresses; use your own). Without that the Hub takes the request for plain
HTTP although TLS ended at the balancer (see above).

**Set `server.forwarded_host = false` behind an ALB.** An ALB passes the
`X-Forwarded-Host` a client sends on untouched, and a Hub that believes it
(the default, from a trusted peer) would route the request by the client's
choice of host. With `false` the Hub ignores that header and routes by
`Host`, which the ALB keeps. `openseat-hub check` shows the setting next to
the trusted proxies.

The reference configuration is the file
`tests/cluster/alb/openseat-alb.json`, quoted here exactly (a test keeps the
two identical, and checks its health check against the address the Hub
answers). Its names are those of the Elastic Load Balancing v2 API; the
host names, the subnets and the certificate are examples.

<!-- file: tests/cluster/alb/openseat-alb.json -->
```json
{
  "Description": "Reference settings of an AWS Application Load Balancer in front of the nodes of an Open Seat cluster. The names are those of the Elastic Load Balancing v2 API (create-target-group, modify-target-group-attributes, modify-load-balancer-attributes, create-listener, create-rule); the host names, the subnets and the certificate are examples, and every key whose name begins with Note is for the reader.",
  "TargetGroup": {
    "Name": "openseat-hub",
    "Protocol": "HTTP",
    "ProtocolVersion": "HTTP1",
    "Port": 8080,
    "TargetType": "instance",
    "HealthCheckProtocol": "HTTP",
    "HealthCheckPort": "traffic-port",
    "HealthCheckPath": "/.openseat-hub/ready",
    "HealthCheckIntervalSeconds": 10,
    "HealthCheckTimeoutSeconds": 5,
    "HealthyThresholdCount": 2,
    "UnhealthyThresholdCount": 2,
    "Matcher": { "HttpCode": "200" },
    "Note1": "Port is the Hub's `listen` port; the Hub serves plain HTTP there. The version is HTTP/1.1: the Hub's proxy reads HTTP/1, and WebSockets need it.",
    "Note2": "The Hub answers 200 on this address while it is ready. A 404 or a 503 fails the check, and a target that fails it is taken out: its browsers are sent to another target, also those that stickiness keeps on it."
  },
  "TargetGroupAttributes": {
    "stickiness.enabled": "true",
    "stickiness.type": "lb_cookie",
    "stickiness.lb_cookie.duration_seconds": "86400",
    "deregistration_delay.timeout_seconds": "30",
    "load_balancing.algorithm.type": "round_robin",
    "Note": "Duration-based stickiness: the balancer's own cookie, AWSALB, keeps a browser, and so its session, on one node. Application-based stickiness is not needed. Leave `cluster.balancer_cookie` unset."
  },
  "LoadBalancerAttributes": {
    "idle_timeout.timeout_seconds": "300",
    "routing.http.xff_header_processing.mode": "append",
    "routing.http.drop_invalid_header_fields.enabled": "true",
    "Note": "A WebSocket on which nothing passes for the idle timeout is closed by the balancer; the page reconnects. `append` puts the client's address last in X-Forwarded-For, where the Hub reads it."
  },
  "Listeners": [
    {
      "Port": 80,
      "Protocol": "HTTP",
      "DefaultActions": [
        {
          "Type": "redirect",
          "RedirectConfig": {
            "Protocol": "HTTPS",
            "Port": "443",
            "StatusCode": "HTTP_301"
          }
        }
      ]
    },
    {
      "Port": 443,
      "Protocol": "HTTPS",
      "SslPolicy": "ELBSecurityPolicy-TLS13-1-2-2021-06",
      "Certificates": [
        { "CertificateArn": "arn:aws:acm:region:111122223333:certificate/example" }
      ],
      "DefaultActions": [
        {
          "Type": "fixed-response",
          "FixedResponseConfig": {
            "StatusCode": "404",
            "ContentType": "text/plain",
            "MessageBody": "no such host"
          }
        }
      ],
      "Rules": [
        {
          "Priority": 10,
          "Conditions": [
            {
              "Field": "host-header",
              "HostHeaderConfig": {
                "Values": ["hub.example.com", "*.apps.example.com"]
              }
            }
          ],
          "Actions": [
            { "Type": "forward", "TargetGroupName": "openseat-hub" }
          ],
          "Note": "The Hub's own host name (`server.hub_host`) and every space's (`content.domain`) go to the one target group. Each space is its own host name; no rule is made per space. A custom domain adds its name to this list; for its certificate see `content.tls_terminated_upstream` in docs/custom-domains.md."
        }
      ],
      "Note": "TLS ends here. The Hub believes X-Forwarded-Proto: https only from an address in `server.trusted_proxies`: list the subnets of the balancer. An ALB passes a client's own X-Forwarded-Host on and sets none, so set `server.forwarded_host = false`: the Hub then routes by Host alone."
    }
  ]
}
```

*   **Target group:** protocol HTTP, protocol version HTTP/1.1, the Hub's
    `listen` port (the Hub serves plain HTTP when it has no `tls_cert`).
    The Hub's own host name and every space's go to one target group; no
    rule is made per space.
*   **Health check:** `/.openseat-hub/ready`, matcher `200`. The Hub answers
    `200` on a node that serves and `404` (draining) or `503` on one that
    does not.
*   **Stickiness:** duration-based. The balancer keeps a browser on a node
    with its own cookie (`AWSALB`), whose value the balancer makes and
    encrypts. It cannot route by a cookie the Hub writes, so leave
    `cluster.balancer_cookie` unset behind an ALB, and never set it to
    `AWSALB`, `AWSALBCORS` or any other name the balancer uses. Duration-based
    stickiness keeps a session on one node. A space with
    `capacity.nodes = "one"` is not supported behind an ALB (see [Sticky
    sessions and scheduled jobs](#sticky-sessions-and-scheduled-jobs)).
*   **A `404` from the health check:** an ALB takes a target whose health
    check answers `404` as unhealthy and moves even sticky browsers away from
    it, so the meaning of `404` from `/.openseat-hub/ready` that keeps the
    current browsers on a node does not hold on an ALB.
*   **WebSockets** need nothing more than HTTP/1.1 on the target group. A
    WebSocket on which nothing passes for the load balancer's idle timeout
    is closed by it (the file sets 300 seconds).

## Behind Traefik

Traefik v3 with the file provider: two files, quoted here exactly (a test
keeps them identical to the files `tests/cluster/traefik/traefik.yml` and
`dynamic.yml`, and runs a real Traefik on them in front of real nodes when a
`traefik` binary is at hand). The addresses `10.0.1.11` to `10.0.1.13` are
example private addresses of nodes. The `web` entry point only redirects to
`websecure`, and the sticky cookie is `secure`.

<!-- file: tests/cluster/traefik/traefik.yml -->
```yaml
# Traefik v3: the static configuration for a cluster of Open Seat Hubs.
#
# The addresses in the dynamic file name the example nodes of the guide
# (example private addresses); replace them with your nodes' own.

entryPoints:
  # Plain HTTP: every request is sent on to the HTTPS entry point.
  web:
    address: ":80"
    http:
      redirections:
        entryPoint:
          to: websecure
          scheme: https
  # TLS ends here, at Traefik. Traefik tells the Hub with X-Forwarded-Proto:
  # https, which the Hub believes only from an address in
  # `server.trusted_proxies`. Traefik itself believes a client's own
  # X-Forwarded-* headers only from `forwardedHeaders.trustedIPs` of this
  # entry point, which is empty here: it drops them and sets its own. Add
  # the range of a proxy in front of Traefik there, if you have one.
  websecure:
    address: ":443"

providers:
  file:
    filename: /etc/traefik/dynamic.yml
    watch: true

# A request with Upgrade: websocket needs nothing here: Traefik passes it on
# and keeps the connection to the node it chose.
```

<!-- file: tests/cluster/traefik/dynamic.yml -->
```yaml
# Traefik v3: the dynamic configuration (file provider) in front of the nodes
# of an Open Seat cluster. Every space is one more host name; one router for
# every host sends all of them to the nodes.
#
# To take a node out on purpose, delete its `url` line: Traefik, which knows
# only up and down, keeps no browser on a node that is not in its file.

http:
  routers:
    openseat:
      rule: "PathPrefix(`/`)"
      entryPoints:
        - websecure
      service: openseat
      tls: {}

  services:
    openseat:
      loadBalancer:
        # The Hub tells the spaces apart by the Host header.
        passHostHeader: true
        # Stickiness: Traefik keeps a browser on a node with a cookie of its
        # own, which the Hub cannot set or read. Interactive content keeps
        # its session on that node.
        sticky:
          cookie:
            name: openseat_lb
            httpOnly: true
            secure: true
            sameSite: lax
        # A node that does not answer 200 here is taken out, and its browsers
        # are sent to another node. `/serving` answers 200 while the node
        # serves its sessions, also while it drains.
        healthCheck:
          path: /.openseat-hub/serving
          interval: 2s
          timeout: 1s
        servers:
          - url: "http://10.0.1.11:8080"
          - url: "http://10.0.1.12:8080"
          - url: "http://10.0.1.13:8080"
```

*   **Stickiness:** Traefik's own cookie, `openseat_lb`. Like the ALB's it is
    not the Hub's to set or read: leave `cluster.balancer_cookie` unset. A
    node that fails its health check, or whose line is taken out of the file,
    loses its browsers to the other nodes.
*   **Health check:** `/.openseat-hub/serving`, which answers `200` while the
    node serves its sessions. Traefik knows only up and down, so it is
    drained by the operator taking the node's `url` line out of the file (the
    file is watched). A `404` or a `503` there counts as down.
*   **Forwarded headers:** Traefik sets `X-Forwarded-For`, `-Proto`, `-Host`
    and `-Port` itself, and drops what a browser sent of them (its entry
    points trust no client's headers unless `forwardedHeaders.trustedIPs`
    says so), so `server.forwarded_host` can stay `true`. List Traefik's
    address or subnet in `server.trusted_proxies`.
*   **WebSockets** need no setting: Traefik passes `Upgrade: websocket` on
    and keeps the connection to the node it chose.
*   **TLS** ends at the `websecure` entry point; the file's `tls: {}` takes
    Traefik's default certificate, so give it yours (`tls.certificates` of
    the file provider, or a certificate resolver).

## HAProxy and nginx: examples, not tested

These two are not supported balancers: the project's tests do not run them,
and these examples are given as a starting point. Both keep a browser on a
node, check `/.openseat-hub/ready`, and must have their address in
`server.trusted_proxies`. Where a balancer's cookie may be the Hub's to set,
HAProxy's `cookie` line can name `cluster.balancer_cookie` (see [A space on
one node](#a-space-on-one-node)); behind the others it is not.

HAProxy:

```
backend openseat
    balance roundrobin
    cookie SERVERID insert indirect nocache httponly secure
    option httpchk
    http-check send meth GET uri /.openseat-hub/ready
    http-check expect status 200
    server n1 10.0.1.11:8080 check cookie n1
    server n2 10.0.1.12:8080 check cookie n2
    server n3 10.0.1.13:8080 check cookie n3
```

Open-source nginx keeps a browser on a node by the client's address only
(`ip_hash`; the cookie-based `sticky` is a feature of the commercial
product), makes no health check of its own, and takes a node out only after
failed requests:

```
upstream openseat {
    ip_hash;
    server 10.0.1.11:8080 max_fails=2 fail_timeout=10s;
    server 10.0.1.12:8080 max_fails=2 fail_timeout=10s;
    server 10.0.1.13:8080 max_fails=2 fail_timeout=10s;
}
server {
    listen 443 ssl;
    location / {
        proxy_pass http://openseat;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
    }
}
```

## What must not be done

*   **Do not clone a running node, and do not restore one from a snapshot
    that holds its memory.** The copy has the same boot identifier, the
    same name and, in its memory, the same lock. Nothing can tell it
    from the original.
*   **Do not suspend or pause a node.** Its clocks do not count the time,
    and the database's clock does. `check` and each start warn when the
    host was suspended since it booted.
*   **Do not start two Hubs with one runtime directory.** The second is
    refused.

## Not in this release

These parts of stage 5.2 are not built yet, or were not run:

*   the lines of the test plan marked "two hosts" (nodes on two machines,
    a real network file system, a cloud provider's balancer) and the
    host-level tests of the release job (`OPENSEAT_SKIP_HOST_TESTS`) were
    not run for this release;
*   tests of the deadline of runs on several nodes on a real backend
    (`systemd` or `podman`): the cluster's test harness runs nodes on the
    `process` backend only, so a run stopped at its deadline and started
    again on another node is tested on one node with the host's units,
    and the whole line is not;
*   a deadline on backends that cannot arm one: the `process` kind, and
    a helper older than this release. A run of such a backend on a node
    that stays away is recorded `lost` with `may_still_run` and left for
    an administrator to start again (see
    [The moving deadline of a run](#the-moving-deadline-of-a-run));
*   a user's own instance on one node, and a browser's session on another
    node ([`node.session_elsewhere`](./troubleshooting.md#nodesession_elsewhere));
*   the trees of builds, runs and instances through the guarded calls
    of [The data directory of a
    member](#the-data-directory-of-a-member): a build or a start on a
    directory that stands still can still wait there;
*   the refusal of a node whose file system is of another kind than
    the other nodes'.
