# PostgreSQL

Stage 5 lets the Hub keep its records in PostgreSQL instead of SQLite.
This page says what the server must be, how to prepare it, and what the
Hub requires of the connection.

**State in this release.** The Hub runs on PostgreSQL: with
`database.kind = "postgres"` it keeps every record there, takes the `hub`
lease (below), and never uses SQLite in its place. Moving an existing
installation from SQLite, and `backup` on PostgreSQL, come in a later part
of stage 5; until then `backup` refuses on PostgreSQL and names
`pg_dump`. A data directory that holds an installation id is refused
beside a database of another installation or a new one, and a data
directory with a SQLite database and no installation id is refused on
PostgreSQL (see [troubleshooting.md](./troubleshooting.md#storageinstallation_mismatch)).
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
nothing else. The Hub refuses a file that another user can read or write,
or that belongs to another user than the Hub's or root. A symbolic link is
followed and the file it names is checked.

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
with the client library of this release (sqlx 0.8.6 with rustls) the name
is checked all the same, so a certificate for another name is refused in
both modes. `"disable"` is accepted only for a Unix socket directory. A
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

One Hub at a time uses a database. A Hub takes the `hub` lease when it
starts, timed by the database's own clock so that the hosts' clocks do
not matter, and renews it every 10 seconds for 30, from the moment it is
taken. The lease names the Hub's process by a random identity made at its
start, beside its pid and host, so that two processes with the same pid
and host name are never taken for one another; every connection of the
Hub carries the identity in its `application_name`.

*   **A second Hub** started while the first runs waits up to 35 seconds
    for the lease and then refuses to start with
    `storage.database_in_use`, naming the holder (`hub pid … on …`).
*   **A Hub stopped cleanly** gives the lease up: the next one starts at
    once.
*   **A Hub killed** (`SIGKILL`, a crash, a host that went away) keeps the
    lease until it runs out: a Hub started again within 30 seconds waits
    for that.
*   **Every write checks the lease on the server.** Each transaction
    that changes data, the migrations' included, ends by reading the
    lease row, locked for sharing, and asks that it still names this Hub
    and its fencing number and runs out later than the server's own clock
    plus a margin. Only then is the commit sent; otherwise the
    transaction is rolled back and answers `503`
    `storage.database_unavailable`. A Hub that takes the lease changes
    that row, so it waits for such a transaction to end, and every later
    one of the Hub before finds another holder. A renewal waits only for
    the transactions already at that read: one that comes later waits
    behind the renewal, so a busy Hub still renews in time. A lost fail-over, a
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
*   **A Hub cut off from its database** that has not renewed the lease
    for 20 seconds sends no write any more: it starts no run, fires no
    schedule, starts no instance and builds no held environment again,
    and answers writes with `503`
    `storage.database_unavailable`. Its apps keep
    serving, sessions hold until `access.max_stale`, running jobs keep
    running and their ends are recorded when the database is back;
    `/.openseat-hub/live` and `/.openseat-hub/ready` stay `200` until
    `access.max_stale` has passed. It keeps asking, and once the database
    answers and the lease still carries its fencing number, it renews
    the lease, also after it ran out, and carries on.
*   **No step on a backend begins while the Hub may not work.** Before
    each step that changes something on a backend (a start, a build, a
    resolution, the preparation of a space's data, each step of a move,
    a removal, a heal, a backend's housekeeping) the Hub asks whether it
    may work. When it may not, the step does not begin and what was
    under way stops where it is, for the next holder of the lease to
    recover. A step already handed to a backend ends, and ends before
    the Hub stops; what the Hub would write of it is refused. No mail is
    sent while writes are refused. Stops, reads and probes still run.
*   **A Hub that finds another holder** leaves at once with
    `storage.database_in_use`, and leaves its runs and instances as they
    are: it lets go of its runs first, as at a stop, and stops or removes
    none of them. A second Hub takes the lease only once it has run out by the
    database's clock, and then ends the sessions of the Hub that held it
    before. This is help, not the guarantee, which is the check above: it
    needs the Hub's role to be a member of the role of those sessions,
    which the same role is, or to have `pg_signal_backend`. Each session
    not ended is named in the log with its process id and state, and
    whether the role may not end it or it did not end within 5 seconds.
    A job
    of a Hub that was cut off can then run a second time on another host
    until stage 5.2 bounds it.
*   **Commands that write** take the lease too, renew it while they
    work, and refuse with `storage.database_in_use` while a Hub runs:
    `init-admin`, `rotate-keys`, `backend open` and `backend assign`.
    Stop the Hub first.
*   **Migrations.** A new, empty schema is migrated when the first Hub
    starts. A schema that has tables is migrated only by the Hub that
    holds the lease: a newer release started beside a running Hub waits,
    and never changes the schema under it. An empty schema is looked at
    again under the migration lock: when another Hub migrated it in the
    meantime, nothing is applied before the lease is held.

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
    `backend open`, `backend assign`), while any of `PGHOST`,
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
