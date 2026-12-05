# PostgreSQL

Stage 5 lets the Hub keep its records in PostgreSQL instead of SQLite.
This page says what the server must be, how to prepare it, and what the
Hub requires of the connection.

**State in this release.** The Hub reads and checks the `[database]`
table ([configuration.md](./configuration.md#database)) and the files it
names, and refuses `PG*` variables. It does not run on PostgreSQL yet:
with `database.kind = "postgres"` it refuses to start, after those checks,
with `storage.database_unsupported`. It never uses SQLite in its place. A
later part of stage 5 lets it run on PostgreSQL, and adds the way to move
an installation from SQLite. Until then, leave `[database]` out, and the
Hub uses SQLite in `server.data_dir` as before.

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
