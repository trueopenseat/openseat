# PostgreSQL

Stage 5 lets the Hub keep its records in PostgreSQL instead of SQLite.
This page says what the server must be, how to prepare it, and what the
Hub requires of the connection.

**State in this release.** The Hub runs on PostgreSQL: with
`database.kind = "postgres"` it keeps every record there, takes the `hub`
lease (below), and never uses SQLite in its place. An installation on
SQLite moves with `openseat-hub db copy` ([below](#moving-from-sqlite)),
and `backup` on PostgreSQL writes the keys and prints the `pg_dump`
command ([below](#backup-and-restore)). `db copy` also copies an
installation back to SQLite ([below](#back-to-sqlite)). A data directory
that holds an installation id is refused beside a database of another
installation or a new one, and a data directory with a SQLite database
and no installation id is refused on PostgreSQL (see
[troubleshooting.md](./troubleshooting.md#storageinstallation_mismatch)).
A data directory with a SQLite database is refused on PostgreSQL unless
`database_moved` names that PostgreSQL database (see
[troubleshooting.md](./troubleshooting.md#storagedatabase_moved)).
Without `[database]`, the Hub uses SQLite in `server.data_dir` as before.

## What the server must be

*   PostgreSQL 15 or newer. An older server is refused.
*   A database in UTF-8.
*   A role for the Hub that is **not a superuser**. A superuser is
    refused.
*   One schema that the role owns, and `CONNECT` on the database. The Hub
    needs nothing else: no extension, no right to create databases, roles
    or schemas.
*   The role's `search_path` names that schema and nothing else. The Hub
    checks this on every new connection, and never writes the schema's
    name into SQL.
*   No connection pooler in transaction mode between the Hub and the
    server: PgBouncer in transaction mode, RDS Proxy, Azure's built-in
    PgBouncer and Supabase's pooler are not supported. Each handles
    session settings its own way.

## Preparing the server

As a superuser, with `openseat_hub` and `openseat` as in the defaults:

```sql
CREATE ROLE openseat_hub LOGIN PASSWORD '…';
CREATE DATABASE openseat ENCODING 'UTF8';
\c openseat
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
CREATE SCHEMA openseat AUTHORIZATION openseat_hub;
ALTER ROLE openseat_hub IN DATABASE openseat SET search_path = openseat;
GRANT CONNECT ON DATABASE openseat TO openseat_hub;
```

Write the password in a file on the Hub's host, readable by the Hub's
user alone:

```bash
install -m 600 -o openseat -g openseat /dev/null /etc/openseat/database.password
printf '%s\n' '…' > /etc/openseat/database.password
```

The file holds the password; one line end at its end is removed and
nothing else. Characters that SCRAM's rules (SASLprep) refuse, such as
control characters and emojis, cannot be used in it. The Hub refuses a
file that another user can read or write, or that belongs to another user
than the Hub's or root. A symbolic link is followed and the file it names
is checked.

### Signing in: `pg_hba.conf`

*   Never `trust`: anyone who can reach the server would sign in as the
    Hub.
*   Over the network: `hostssl … scram-sha-256` with the password file, or
    `hostssl … cert` with `database.tls_client_cert` and
    `database.tls_client_key` and no password.
*   On the same host, a Unix socket with `peer` is the simplest: set
    `database.host` to the socket's directory (for example
    `"/run/postgresql"`), `database.tls = "disable"`, and no password. With
    `peer`, `database.user` must be the Hub's Unix user, or the server
    needs a map from that user to the role.

### TLS

`database.tls` is `"verify-full"` by default: the server's certificate must
chain to a trusted CA and name `database.host`. Trusted CAs are the
system's, and the certificates of `database.tls_ca_file` in addition to
them. `"verify-ca"` is meant for a certificate that does not name the host;
in this release the name is checked all the same, so a certificate for
another name is refused in both modes. Every new connection reads the
files of `tls_ca_file`, `tls_client_cert` and `tls_client_key` again, so a
renewed certificate needs no restart. `"disable"` is accepted only for a Unix socket directory. A
client certificate must be X.509 version 3: one made without extensions is
refused by the client before it is sent.

### Connections that go silent

The Hub's client cannot set TCP keepalive. A connection whose network
drops packets without closing is ended by the Hub's own limit on each call
(`database.statement_timeout` and 5 seconds). So that the server also
notices such connections, set its keepalive, for example in
`postgresql.conf`:

```text
tcp_keepalives_idle = 60
tcp_keepalives_interval = 10
tcp_keepalives_count = 6
```

### Connections and the pool

`database.pool_size` (16 by default, at least 3) is split: three quarters
for requests, a fifth (at least one) for background work and the
readiness ping, and one connection of its own for the `hub` lease. Every
call ends at `database.statement_timeout` and 5 seconds at the latest; a
write whose answer is lost then (the server committed, the answer did not
arrive) is read again: a run's end every 5 seconds for as long as the
Hub runs, also while the database is away; a run's output, a
deployment's lock, its activation and its end for up to a minute.
Other writes give `503` `storage.database_unavailable`, and whether they
took effect is not known. Only a create under a name the caller chose (a
user, a group, a space) is refused as a duplicate when it is sent again
after it took effect; a create whose identifier the Hub makes (a token, a
deployment, a run request, a session) is not recognised, and sent again
makes a second one.

## Two Hubs on one database

Several Hubs may serve one PostgreSQL database. Each Hub joins the
database as a *member* when it starts: a row in the table `nodes`, with
the node's name, the Hub's process and a mark of its host. While it runs
it sends a heartbeat every 5 seconds, timed by the database's own clock
so that the hosts' clocks do not matter. [cluster.md](./cluster.md) says
what a member is and what an operator sees of it.

*   **A second Hub** of another node, started while the first runs,
    joins as a further member beside it (see [cluster.md](./cluster.md)).
    A second Hub of the same node name waits until the first's row is
    ended or its heartbeat has run out.
*   **A second Hub with the same runtime directory**, so on the same
    host with the same configuration, is refused at once with
    `node.name_taken`: every Hub holds a lock on `member.lock` in its
    runtime directory for its life.
*   **A Hub stopped cleanly** ends its member's row itself: the next one
    starts at once.
*   **A Hub killed** (`SIGKILL`, a crash) and started again on the same
    host takes over at once: the lock in its runtime directory proves
    that the earlier process has ended. It does not wait for anything.
    Before stage 5.2 it waited up to 30 seconds for its old lease.
*   **A Hub whose host went away**, and that is started on another host
    or after a restart of its host, waits until the heartbeat of its
    earlier row is older than `cluster.node_timeout` (30 seconds), and
    then joins.
*   **The leases.** The lease `hub` is now the lease of the commands
    alone: a Hub does not hold it, and a Hub does not join while a
    command holds it. The work that one Hub at a time does (firing the
    schedules, following sources, sending mail) is under the lease
    `scheduler`, which a member holds and renews.
*   **Every write checks the member on the server.** Each transaction
    that changes data, the migrations' included, ends by reading the
    member's row, locked for sharing, and asks that it is still not
    ended and that its heartbeat is fresh by the server's own clock. Only then is the commit sent; otherwise the
    transaction is rolled back and answers `503`
    `storage.database_unavailable`. Whoever ends a member changes
    that row, so it waits for such a transaction to end, and every later
    one of that member finds itself ended. A lost fail-over, a
    stepped clock on the server or a paused machine therefore cost
    refused writes, never two Hubs that both commit.
*   **A writer that stalls after that read** holds the lease row for at
    most 2 seconds: the read sets `idle_in_transaction_session_timeout`
    for its transaction, and the server ends a session that sends
    nothing for that long. A take or a renewal waiting behind it is
    then answered and, when it was cut off, tried again within its own
    wait.
*   **Every session of the Hub's pool is read-only**
    (`default_transaction_read_only = on`). The store's own writing
    transactions, the migrations and the lease's begin with
    `BEGIN READ WRITE`; a write sent any other way is refused by the
    server with SQLSTATE `25006`. The check above is in the store's
    code; this one is the server's, and catches a write that bypasses
    the store.
*   **A Hub cut off from its database** whose heartbeat was not answered
    for 20 seconds sends no write any more: it starts no run, fires no
    schedule, starts no instance and builds no held environment again,
    and answers writes with `503`
    `storage.database_unavailable`. Its apps keep
    serving, sessions hold until `access.max_stale`, running jobs keep
    running and their ends are recorded when the database is back;
    `/.openseat-hub/live` and `/.openseat-hub/ready` stay `200` until
    `access.max_stale` has passed. It keeps asking, and once the database
    answers and nobody ended its member meanwhile, it carries on as the
    same member. If its member was declared gone, it joins again as a
    new member and keeps what it runs; its readiness does not change
    meanwhile.
*   **No step on a backend begins while the Hub may not work.** Before
    each step that changes something on a backend (a start, a build, a
    resolution, the preparation of a space's data, each step of a move,
    the finish of a run, a removal, a heal, a backend's housekeeping)
    the Hub asks whether it may work. When it may not, the step does not
    begin and what was under way stops where it is, for the next holder
    of the lease to recover. A run that ended is not finished: its
    output is not taken and its trees stay, until this Hub may work again
    or the next holder finishes it. A heal that was skipped is said as
    skipped, and the start's recovery stops there. A step already handed to a backend ends, and ends before
    the Hub stops; what the Hub would write of it is refused. No mail is
    sent while writes are refused. Stops, reads and probes still run.
*   **A Hub that is refused when it joins again** stops its instances
    and leaves with the refusal's code. The sessions of a Hub that was
    succeeded are ended by the Hub that took over. This is help, not the
    guarantee, which is the check above: it
    needs the Hub's role to be a member of the role of those sessions,
    which the same role is, or to have `pg_signal_backend`. Each session
    not ended is named in the log with its process id and state, and
    whether the role may not end it or it did not end within 5 seconds.
*   **Commands that write** take the lease `hub`, renew it while they
    work, and refuse with `storage.database_in_use` while a member is
    not ended and its heartbeat is fresh, so while a Hub runs:
    `init-admin`, `rotate-keys`, `backend open` and `backend assign`, and
    `db copy` on its target. Stop the Hub first. After a Hub that was
    killed, or whose host went away, a command ends its member as silent
    once its heartbeat is 30 seconds old, and is then still refused until
    5 minutes and 40 seconds after that last heartbeat: what the Hub ran
    may still run until then. The message says how long is left. (The
    release before waited the 30 seconds of the lease.) A Hub stopped in
    an orderly way holds no command up, and a Hub started again on the
    same host takes over at once. Like a starting Hub, a
    command asks again for up to 5 seconds when the take cannot be
    answered (a writer that stalled, a connection lost); a refusal of the
    role's sign-in or of TLS is said at once.
*   **What a command prints** of a database error is the store's own
    words: the kind of failure and the database's code (`SQLSTATE 28P01`,
    `SQLite code 5`), never the server's, the driver's or SQLite's text.
    The whole text goes to the Hub's log. `admin status` says the same of
    a run whose record could not be read.
*   **Migrations.** A new, empty schema is migrated when the first Hub
    starts. A schema that has tables is migrated only by a Hub that
    has joined, or, for a schema from before stage 5.2, by the Hub that
    holds the lease `hub`: a newer release started beside a running Hub
    waits, and never changes the schema under it. An empty schema is looked at
    again under the migration lock: when another Hub migrated it in the
    meantime, nothing is applied before the lease is held.

## Moving from SQLite

With the Hub stopped:

```bash
sudo systemctl stop openseat-hub
sudo -u openseat openseat-hub db copy --config /etc/openseat/hub.toml \
    --to /etc/openseat/hub-postgres.toml
```

`--config` is the configuration of the installation as it is, on SQLite;
`--to` is the same configuration with a `[database]` table of
`kind = "postgres"`. The password stays in the file `password_file`
names; nothing secret is on the command line. [upgrade.md](./upgrade.md#moving-to-postgresql)
gives the whole move step by step. The copy:

1.  takes the lock a Hub takes on the SQLite file, and refuses with
    `storage.database_in_use` while a Hub has it open; it reads the file
    read-only, in one transaction, and hashes the main file and the
    write-ahead log;
2.  makes the PostgreSQL schema when it has no table, and takes its `hub`
    lease with the holder `db-copy`, without waiting: it refuses with
    `storage.database_in_use` while a Hub holds it, and a Hub started on
    the schema during the copy waits for it. It renews the lease as a Hub
    does, and gives it up at the end. When the lease cannot be taken
    because a writer stalled, it asks again for up to 5 seconds;
3.  refuses a source or a target at another schema version than the
    release's, a target with rows (the two counters at their first value,
    the schema's own installation id and its lease aside), and tables or
    columns other than those the release copies;
4.  copies every table but `leases` and `schema_migrations`, by column
    name, in one PostgreSQL transaction with no statement timeout and its
    references checked at the end. Ids, revisions, times and sealed
    secrets are kept as they are, so the same keys must be used. A text
    with U+0000, a text longer than 1024 bytes in an indexed column, and
    a flag that is not 0 or 1 are refused, naming the table, the column
    and the row's id; nothing is written;
5.  reads every table back from both sides, in the order of its key, and
    compares the number of rows and a SHA-256 over the values. The
    transaction has no idle limit while the source's side of a large
    table is read;
6.  hashes the SQLite files again: they must not have changed;
7.  writes `<data_dir>/database_moved` (mode 0600) with `state =
    "pending"`, the time, the schema version, the installation's id and
    the target's host, port, database and schema. Then it commits, only
    when every count and digest is equal, and only while it holds the
    lease. Then it makes the marker `state = "final"`;
8.  only then gives up the lock on the SQLite file and the target's
    lease.

So from before the commit on, a Hub with the old configuration refuses
to start, and `backup` and `rotate-keys` with it refuse, with
`storage.database_moved`; `check` reports it. A Hub on SQLite looks at
the marker again once it holds the lock on the file. A marker that
cannot be read, or anything but a plain file in its place (a dangling
link, a directory), is refused in the same way, with the reason.

The installation's id moves with the data: a Hub on PostgreSQL with the
same data directory finds the id it knows. A copy that fails before its
commit commits nothing, removes the pending marker, says why, and can be
run again; it has written nothing to the SQLite file.

**A pending marker** is left when the command stopped between the
marker and the end (a kill, a lost power supply, a full disk), and when
the answer to the commit was lost. In the second case the command says
that the copy may have committed, or not; it never says that nothing was
committed. A pending marker is settled by reading the target, under its
lease:

*   run the same `db copy` again. When the target holds this
    installation, the marker is made final and nothing is copied again.
    Otherwise the marker is removed and the copy is made;
*   or start the Hub with the PostgreSQL configuration and the same data
    directory: it settles the marker the same way before it migrates.

Until it is settled, a Hub with the old configuration refuses to start.

**A Hub started with a data directory of another installation** is
refused by a read made before it takes the lease, so it does not end the
sessions of the Hub that holds it, also when that Hub's lease ran out.
Only while the lease's holder is a `db copy` does a Hub whose
installation's id differs wait for the lease, and compare the ids again
once it holds it.

Runs and deployments in progress when the Hub stopped are copied as they
are, and the first start on PostgreSQL treats them as any start treats
work a restart interrupted.

## Back to SQLite

The same command copies the other way, with the Hub stopped:

```bash
sudo systemctl stop openseat-hub
sudo -u openseat mv /var/lib/openseat/hub.db /var/lib/openseat/hub.db.before-postgres
sudo -u openseat openseat-hub db copy --config /etc/openseat/hub.toml \
    --to /etc/openseat/hub-sqlite.toml
```

`--config` is the configuration on PostgreSQL; `--to` is the same
configuration on SQLite, with the same `server.data_dir`: the bundles and
outputs the database refers to are there. The copy back goes into a new
SQLite file only. The old one, from before the move, is no longer the
installation's: move it aside with its side files (`hub.db-wal`,
`hub.db-shm`) if they are there. The copy back:

1.  takes the lock a Hub takes on the SQLite file's place, and the `hub`
    lease of the PostgreSQL schema with the holder `db-copy`, without
    waiting: it refuses with `storage.database_in_use` while a Hub holds
    either;
2.  refuses a schema at another version than the release's, a schema of
    another installation than the data directory's
    (`storage.installation_mismatch`), a marker that names another
    PostgreSQL database, and a file or a side file at the SQLite
    database's place;
3.  reads every table but `leases` and `schema_migrations` in one
    `REPEATABLE READ` transaction that writes nothing, so all of them are
    read at one moment;
4.  makes the new database beside its place (`hub.db.copying`) by the
    release's migrations, and writes every table into it, by column name,
    in one transaction. Every value of PostgreSQL can be stored in SQLite,
    so no value is refused. Ids, revisions, times and sealed secrets are
    kept as they are, so the same keys must be used;
5.  reads every table back from both sides and compares the number of
    rows and the same SHA-256 as the copy to PostgreSQL; then checks the
    references and commits the new file. The file is made with mode 0600
    and given to the owner of the data directory, whoever runs the
    command; a user who can do neither (not root, and not that owner) is
    refused. The lock file at the place (`hub.db.lock`) and the marker are
    made with mode 0600 and given to that owner too. A lock file that is
    there already is set to mode 0600; when it cannot be given to the
    owner, the log says so;
6.  looks once more for a file at the SQLite database's place; writes
    `database_moved` with `state = "pending"` and `to = "sqlite"`, naming
    the PostgreSQL database, a random id of this copy (`copy_id`) and the
    SHA-256 of the new file (`sqlite_sha256`); looks at its lease again;
    writes a mark into the PostgreSQL database (below), in a transaction
    its lease fences, with the same id and SHA-256; renames the new file
    to `hub.db` with a rename that fails when a file is there; and removes
    the marker. Only then does it
    give up the lock and the lease. When its lease was not renewed in time
    before the mark, it stops, puts nothing in place, and the marker says
    again what it said. When the mark is refused (the lease passed to
    another holder, a Hub with any data directory) or cannot be written,
    it stops with nothing in place, leaves the new file beside its place,
    and leaves the marker pending, for the settling below. So does a copy
    that finds a file at the place after its mark: it replaces nothing.

**The mark.** Before the new file is put in place, the copy back writes
a row named `database-left` into the schema's `leases` table, which never
runs out and says which installation went, to the SQLite database of which
data directory on which host, and when. The mark also names its copy: it
carries the random id of that copy and the SHA-256 of the SQLite file it
made, the same two as `copy_id` and `sqlite_sha256` in the copy's pending
marker. A pending marker is settled by a mark only when both name the
same id and the same digest. The digest proves the file; the id tells two
copies apart also when their files are equal. A marker or a mark without
an id, as earlier builds wrote them, is another copy's. The write is refused
unless the copy still holds the schema's lease, so a Hub that took the
lease (one with another data directory too, which finds no marker) has
its writes kept: the copy then puts nothing in place. The lease is
checked by the server in the mark's own transaction, so a copy that
stalled and did not notice that its lease ran out is refused too. Once
the mark is written, a
Hub, `backup` and `rotate-keys` with any configuration that names this
PostgreSQL database refuse with `storage.database_moved`, and `check`
reports it as MOVED, from any host and any data directory; so nothing is
written to the database between the mark and the rename. The mark is
never taken back. It goes only with the schema: a copy to PostgreSQL
needs a new or emptied schema, and refuses a schema with such a row. Drop
the schema, or keep it as a copy of the installation at the moment of the
copy back; it is not used again.

From then on a Hub on SQLite with that data directory starts on the new
file. A Hub on PostgreSQL also refuses, with `storage.database_moved`, a
data directory that holds a SQLite database and no `database_moved` that
says the installation moved to PostgreSQL: that refusal is read from the
data directory alone, and the mark from the database.

A final `database_moved` is right for the PostgreSQL database that holds
the installation it names. The host, port, database name and schema in
it are for the operator's reading and are not compared, so a marker of
an earlier build without a port, a changed address, a fail-over and a
restore under another database name all start. A marker naming another
installation is refused.

A copy back that fails before its mark puts nothing in place, says why,
and leaves the marker as it was, or pending: the installation stays on
PostgreSQL. A pending marker with `to = "sqlite"` is left when the
command stopped between the marker and its end. Until it is settled,
both configurations refuse to start; `check` says so, and `backup`,
`rotate-keys`, `init-admin` and the `backend` commands refuse it rather
than settle it. Their message, and the line of `check`, name the two
things that settle it, also when the database is marked already. Only
these two settle it, each under the schema's lease and the lock at the
SQLite database's place, so never while the copy that wrote it still
runs:

*   run the same command again;
*   or start the Hub with the PostgreSQL configuration. While a process
    still holds the lock at the SQLite place, the Hub refuses with
    `storage.database_in_use`; start it again once the copy has ended.

Either reads the mark, and looks at the SQLite database's place:

*   **The database is marked by another copy**: the mark's id or its
    SHA-256 is not the marker's, or one of the two names no id (earlier
    builds wrote such marks and markers). A copy back from another data
    directory left this database
    after the copy of this data directory stopped. Refused with
    `storage.database_moved`, whatever is at the place. The message
    prints what the mark says: the data directory and host the
    installation went to. This data directory does not hold the
    installation's database, and its file beside the place
    (`hub.db.copying`) is stale: it lacks what was written to PostgreSQL
    after it was made. Nothing is renamed and nothing is removed, and no
    dump is offered: the PostgreSQL database is no longer the
    installation's. Use the SQLite database the mark names, with its own
    data directory, and do not start a Hub from this one as it is.

    To give this data directory up, nothing more is needed. To use it
    again (it may be the one that holds the installation's bundles and
    outputs): first see that the installation's database is where the mark
    says. Stop the Hub that uses that SQLite database. Remove
    `database_moved` and `hub.db.copying` here. Put that database's
    `hub.db` in place here before any start, and start no Hub on the other
    copy of it again. Removing only the marker is not enough: this data
    directory would then hold no database of the installation.

    A mark without an id may be the mark of this very copy, when a build
    before the id made the copy and stopped: the mark's words then name
    this data directory on this host. Finish such a copy back with the
    build that began it.
*   **The PostgreSQL database is not marked, and there is no file at the
    place**: the copy back did not get as far as its mark. The marker says
    again that the installation is on PostgreSQL, and the new file beside
    the place (`hub.db.copying`), if any, is removed; the command then
    makes the copy back, and the Hub starts.

    When that file or one of its side files cannot be read or removed, the
    Hub starts all the same: the installation is whole on PostgreSQL, and
    the file belongs to a copy that did not commit. The Hub leaves the
    file and the pending marker, and says so in its log at each start.
    `check` and the commands that refuse a pending marker name the file.
    Remove `hub.db.copying` and its side files (`-journal`, `-wal`,
    `-shm`), or what keeps them from being removed; the next start then
    settles the marker. Until then a Hub with the SQLite configuration
    still refuses.

    A Hub that runs with the marker pending settles it only when it
    starts. Removing the file while the Hub runs is therefore not enough:
    restart the Hub afterwards. Until the marker is settled, `rotate-keys`
    and the backend commands refuse, and while such a Hub runs their
    refusal says that it must be restarted.
*   **The database is marked by this copy, and there is no file at the
    place**: the copy back stopped between its mark and its rename, or was
    told that its mark failed although it was written. When the new file
    beside the place is the one the copy made (its SHA-256 is the
    marker's), it is renamed into place and the marker removed: the copy
    back committed, the command copies nothing again, and the Hub refuses.
    A side file at the place (`hub.db-wal`, `hub.db-shm`, `hub.db-journal`)
    stops the rename: move it away, and settle again.
*   **The database is marked by this copy, and the copy's file is neither
    in place nor beside it** (it was lost, or another file is there):
    refused with `storage.database_moved`, and the marker stays pending.
    The message prints what the mark says. The database still holds the
    installation as the copy read it, since nothing was written to it
    after its mark. Make the copy again from it, in two steps:

    1.  **Dump.** Run the `pg_dump` command the message prints. It is the
        one `backup` prints: it writes `backup.dump` into the current
        directory and leaves out the rows of `leases`, and so the mark.
        Check the dump before anything is dropped: `pg_restore -l
        ./backup.dump` must list the tables and their data.
    2.  **Restore.** With no Hub running, do steps 1 and 2 of [Backup and
        restore](#backup-and-restore): drop the schema and make it again,
        then restore the dump into it. Do not do step 3, and do not start
        the Hub.

    Then run the same `db copy` again: it finds no mark and no file, and
    copies. It first removes any file at `hub.db.copying`: move a file you
    want to keep away from there before.
*   **The copy's file is at the place** (its SHA-256 is the marker's): the
    copy back committed when the database is marked by this copy. A
    second name of the database that a rename by a hard link left at
    `hub.db.copying` is removed first, then the marker. The settling looks
    at what is at `hub.db.copying` before it removes it, here and in the
    first unmarked case above: it removes only the file its copy made
    (the SHA-256 is the marker's), and leaves any other file there, with a
    line in the log. Side files there without a database
    (`hub.db.copying-journal`, `-wal`, `-shm`) are removed too. This holds
    for the settling only. A rerun of `db copy` that goes on to make a new
    copy removes whatever is at `hub.db.copying`, with its side files,
    before it begins, without looking at it: move a file you want to keep
    away from there before you run it again. When the database is not marked, it is
    refused: a copy back marks its source before its file is put in place,
    so the source may have been written to since. Move the file aside and
    run the copy back again, which copies what the database holds now.
*   **Any other file at the place** is refused: move it aside, and run the
    copy back again.

**A file system without a safe rename.** The copy back puts its file in
place only where nothing is: with a rename that replaces nothing, or, on
a file system without one, with a hard link, whose other name
(`hub.db.copying`) it then removes. When that name cannot be removed, the
copy says that its database is in place and leaves the marker pending;
the settling removes the name, then the marker.

A side file beside the place (`hub.db.copying-journal`, `-wal`, `-shm`)
that cannot be removed does not stop a copy back that committed, nor its
settling: it is no name of the database. It is left, and the log names
it. Remove it when you can.

Some network and FUSE file systems make neither the rename nor a hard
link. There the copy back fails after its mark, and so does every
settling; the marker stays pending with the file beside its place. The
message gives the system's error. When that error is "operation not
permitted", it has two possible causes, and the message names both: the
file system makes no hard links, or the host does not let this user link
the file (a file of another owner, or one marked immutable).

*   If the host refuses the link: run the same `db copy` again as the
    owner of the file, or as root. A file marked immutable or append-only
    can be linked by no one: clear the mark first (`chattr -i -a`).
*   If the file system makes no such rename: move the data directory,
    with `database_moved` and `hub.db.copying` in it, to a file system
    that does (any local Linux file system does). Move it, and keep no
    second copy of the directory: a copy left behind holds the same marker
    and the same file. Make `server.data_dir` in both configurations name
    the new place, or mount the new file system at the old place. Then run
    the same `db copy` again, or start the Hub with the PostgreSQL
    configuration: either puts the file in place.

If the file was lost on the way, make the copy again with the two steps
above, with the data directory on such a file system.

To move to PostgreSQL again later, copy into a new schema with `db
copy`, as the first time.

## Backup and restore

```bash
sudo -u openseat openseat-hub backup --config /etc/openseat/hub.toml /var/backups/openseat/2026-12-01
```

On PostgreSQL `backup` writes, into an empty or absent directory, the
key files (`keys/`), `layout_version`, and `database.toml`: the
`[database]` table of the configuration, which holds no secret. Every
file has mode 0600. The database itself is the server's to copy: the
command prints the `pg_dump` command that writes `backup.dump` beside
them, with the server, port, role, database and schema of the
configuration and no password. Run it as the operator; `pg_dump` asks for
the role's password, or reads it from the operator's own password file.
Its version must be the server's or newer. The dump is consistent while
the Hub runs.

The printed command runs `pg_dump` under `umask 077`, so `backup.dump`
has mode 0600 too, whatever the shell's mask: it holds every user's data,
the sealed secrets and the values the Hub made for spaces, which are sealed
too. Keep it as private as the keys beside it. The command leaves out the
rows of `leases`: a dump made while the Hub runs would otherwise hold that
Hub's lease, and a restored Hub would wait for a holder that is gone.

To restore, with the Hub stopped:

1.  Make the schema again, empty and owned by the Hub's role, as when the
    server was [prepared](#preparing-the-server):

    ```sql
    DROP SCHEMA openseat CASCADE;
    CREATE SCHEMA openseat AUTHORIZATION openseat_hub;
    ```

2.  Restore everything but the schema itself, which now exists, as the
    Hub's role:

    ```bash
    pg_restore -l backup.dump | grep -v ' SCHEMA - ' > list
    pg_restore --no-owner --no-privileges --exit-on-error -L list \
        --host=<host> --username=openseat_hub --dbname=<database> backup.dump
    ```

3.  Put the key files back into `keys_dir` and `layout_version` into the
    data directory, as on SQLite ([upgrade.md](./upgrade.md#restore)), and
    start the Hub.

`tests/db_copy.rs` takes a backup of a Hub on PostgreSQL, restores it this
way into a new schema, and starts a Hub that serves its space as before.

## Managed services

A managed PostgreSQL service is expected to work when it offers version 15
or newer, a role that is not a superuser and owns the schema, and TLS that
`"verify-full"` accepts with the provider's CA in `database.tls_ca_file`.
No service has been tried, so none is named as supported. Its own
connection pooler must not be used in transaction mode.

## What the Hub keeps to

*   **The password comes from `database.password_file` only**: not from
    the configuration, a URL, the environment, `~/.pgpass` or the command
    line. `password = "…"` in `[database]` is refused, naming the key and
    not the value.
*   **No setting from the environment, with one exception.** The
    system's trusted CAs are read as the TLS library finds them, which
    honours `SSL_CERT_FILE` and `SSL_CERT_DIR`: a Hub whose environment
    sets them trusts those CAs for the database as for everything else
    it connects to. They are documented, not refused; `database.tls_ca_file`
    adds a CA without changing them.
*   **No `PG*` variable.** A Hub configured for PostgreSQL refuses to
    start, and every command that opens the database refuses to run
    (`serve`, `check`, `init-admin`, `backup`, `rotate-keys`,
    `backend open`, `backend assign`, `db copy`), while any of `PGHOST`,
    `PGHOSTADDR`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGPASSFILE`,
    `PGDATABASE`, `PGSSLMODE`, `PGSSLROOTCERT`, `PGSSLCERT`, `PGSSLKEY`,
    `PGAPPNAME` or `PGOPTIONS` is set, naming it and never its value. The
    client reads them even when every setting is given, and `PGOPTIONS`
    changes the schema and the timeouts of the session. The variables are
    refused only with `kind = "postgres"`: a Hub on SQLite never reads
    them, and starts as before when one is set.
*   **Least privilege.** Not a superuser; the owner of one schema.
*   **No SQL from outside.** Every value is a bound parameter; the schema
    is chosen by the role's `search_path`, never written into SQL.
*   **No secrets in errors and logs.** The connection's settings are never
    printed; the log names host, port, database, role, schema and TLS
    mode only. A database error does not carry the server's detail, which
    can hold a row's values.
*   **Text both databases store.** U+0000 (NUL) in a text, and a name of
    more than 1024 bytes, are refused when they come in, on both
    databases, with `request.invalid` (`400`), or with the sign-in
    refusal of a provider for the subject and the email address it sends.
    PostgreSQL stores neither, and SQLite now refuses them too, so that
    the Hub answers the same on both. What a provider sends and the Hub
    does not keep as it comes is not refused: a group is only compared
    with `group_map`, and a long or odd one matches nothing; the user name
    becomes an account name of at most 64 characters, as before. What an
    installation already holds is still read and served.

## Content can read the password file on the `process` backend

Content on the `process` backend runs as the Hub's own user, with no
sandbox. It can read `database.password_file` and the client key, as it
can read `hub.db` on SQLite. The `process` backend is for tests on one
machine; [configuration.md](./configuration.md#what-a-hub-with-the-testing-backend-refuses)
says what such a Hub withholds. Content on the other backends runs as
other users and cannot read these files.
