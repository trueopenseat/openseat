# Nodes and members

A *node* is one host that runs `openseat-hub serve`. Every Hub joins its
database as a *member* when it starts. This page says what that means for
an installation today, and what an operator sees of it.

**This release serves a database with one node.** The Hub records itself
as a member, proves at a start that the Hub before it on the same host
has ended, and sends a heartbeat on PostgreSQL. Serving one database from
several nodes at one time is being built in stage 5.2 and is not in any
release: a second node that is started beside a running one waits 35
seconds and stops with
[`storage.database_in_use`](./troubleshooting.md#storagedatabase_in_use).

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
| `gone` | `silent` | Its heartbeat stopped for longer than `cluster.node_timeout`, and a start, or a command, declared it gone. In this release any start does so, whatever its node's name: it serves a database with one node. |

A Hub that is killed leaves its row as it was. The next start decides
what becomes of it.

Rows of ended members are kept. A later release removes them a day
after they ended.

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
    earlier member left unfinished, and keeps what it runs. A deployment
    whose version had become active is recorded as succeeded; any other
    fails with `deploy.interrupted`, and its space can be deployed again
    at once;
4.  is `active` again.

The readiness address `/.openseat-hub/ready` answers as it did before
throughout: a balancer does not take the node out for a rejoin. A Hub
that is refused when it rejoins stops its instances and leaves.

## Stopping a Hub

A Hub that gets the stop signal ends its member's row itself, as `left`.
The next start does not wait for it. A Hub stopped while a job runs
leaves the row as `stopped_running`, and the next start on the host
takes over from it.

## Looking at the members

`openseat admin nodes` lists each member that is not ended, and those
that ended within a day:

```text
NODE     STATE   ID          PID   HEARTBEAT  RELEASE  PLATFORM             STARTED
hub-1 *  active  01a2…e734   4711  2s         0.1.0    ubuntu 24.04 x86_64  2026-05-04T09:12:44.120Z
```

`*` marks the node that answered. `HEARTBEAT` is the age of the last
heartbeat by the database's clock; `-` on SQLite. The same list is
`GET /api/v1/admin/nodes`, for an administrator's token with the `admin`
scope.

`openseat-hub check` prints, under `node:`, the node's name, the runtime
directory and what is wrong with it, which process last took the lock,
and on PostgreSQL the members, the difference between this host's clock
and the database's, and whether a Hub started here now could join. It
warns on a host that was suspended since it booted.

## `[cluster]`

Three keys set how nodes watch each other. They are used only with
PostgreSQL, and every node of one database must have the same values.
See [`[cluster]`](./configuration.md#cluster). With one node only
`node_timeout` matters: it is the age at which a start of the same name
on another boot, or a command, declares a silent member gone.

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

These parts of stage 5.2 are not built yet:

*   several nodes serving one database at one time;
*   the janitor that declares a silent member gone without a start or a
    command, and that cleans up what it left;
*   moving a lost run to another node;
*   placing instances among nodes, and a browser's session on another
    node ([`node.session_elsewhere`](./troubleshooting.md#nodesession_elsewhere));
*   the checks of the shared data directory
    ([`node.filesystem`](./troubleshooting.md#nodefilesystem)).
