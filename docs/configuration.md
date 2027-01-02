# Configuration: `hub.toml`

The Hub reads one file. Its default path is `/etc/openseat/hub.toml`; every
command of `openseat-hub` that reads it takes `--config <FILE>`.

An example with every key at its default is in
`crates/openseat-types/hub.example.toml`. `packaging/hub.toml.example` is a
copy of it.

Check a file without starting the server:

```bash
openseat-hub check --config /etc/openseat/hub.toml
```

## Rules for the whole file

*   The format is TOML.
*   An unknown key or table is an error. The message names the line.
*   Three things are required: `server.hub_host`, `content.mode`, and at
    least one interpreter. In `subdomain` mode `content.domain` is required
    too, and in `host` mode `content.host`.
*   An error names the key and says what to change.

Value types used below:

| Type | Written as |
| --- | --- |
| duration | A whole number and a unit, in quotes: `"500ms"`, `"30s"`, `"5m"`, `"2h"`, `"30d"`. |
| size | A whole number and a binary unit, in quotes: `"512B"`, `"3KiB"`, `"64MiB"`, `"2GiB"`, `"1TiB"`. `"4GB"`, `"1.5GiB"` and `"4 GiB"` are refused. |
| number | An integer or a decimal: `1`, `0.5`. |
| path | An absolute path, in quotes. |

## `[server]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `hub_host` | text | none, required | The Hub's own host name, in lower case, without scheme, port or path. The API and the sign-in pages are served on this name only. |
| `listen` | address and port | `"0.0.0.0:443"` | Where the Hub listens. One listener serves the Hub host and every space. |
| `tls_cert` | path | unset | The certificate for the Hub host. Give `tls_cert` and `tls_key` together, or neither. Without them the Hub serves plain HTTP, for a reverse proxy that terminates TLS. |
| `tls_key` | path | unset | The key of `tls_cert`. |
| `trusted_proxies` | list of IP addresses or ranges | `[]` | Peers whose forwarded headers (`X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Host`) are believed. Each entry is an address (`"10.0.0.5"`) or a range in CIDR form (`"10.0.0.0/20"`, `"2001:db8:1::/48"`); an address is a range of one. A peer inside any entry is trusted. An IPv4-mapped IPv6 peer matches the IPv4 entries. The length is digits only, with no sign and no leading zero. A range with host bits set (`10.0.1.17/24`) is refused, with the two entries it may have meant. A range wider than `/8` for IPv4 or `/32` for IPv6 is refused, and so is an IPv6 entry that lies inside or contains Teredo (`2001::/32`), 6to4 (`2002::/16`) or NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`), which carry IPv4 or arbitrary hosts. All of this is checked when the file is read, and the message names the key and the entry as written. `openseat-hub check` lists the entries. |
| `forwarded_host` | true or false | `true` | Whether a peer in `trusted_proxies` is believed about the host the client asked for (`X-Forwarded-Host`). With `false` the Hub routes by the `Host` header alone and ignores `X-Forwarded-Host`; `X-Forwarded-For` and `X-Forwarded-Proto` still count. **Set it to `false` behind AWS Elastic Load Balancing:** an ALB passes the client's own `X-Forwarded-Host` on, so with `true` any client can choose the host (a space, the dashboard, a custom domain) its request is routed by. Traefik drops what a client sent of it and sets its own, so `true` is safe behind Traefik. `openseat-hub check` shows the value beside the trusted proxies. |
| `data_dir` | path | `"/var/lib/openseat"` | The database, bundles, environments, logs and each space's data directory. The Hub creates it with mode 0700 if it is absent. |
| `state_dir` | path | `data_dir` | Where the SQLite file `hub.db` is kept. On Kubernetes it is the Hub's own block volume, since the database is never on the shared volume ([kubernetes.md](./kubernetes.md)). Nothing else moves. |
| `keys_dir` | path | `"/etc/openseat/keys"` | The key files. The Hub creates the keys at first start if there are none. |
| `outbound_proxy` | URL | unset | An `http://` or `https://` proxy for the Hub's own calls to external services ([integrations.md](./integrations.md)). Unset: they go out directly; a proxy from the environment is never used. The Hub checks the private-address rule against its own resolution of a name, not against the address the proxy connects to: the proxy must refuse loopback, link-local and private addresses itself. `openseat-hub check` warns when this is set. |
| `allow_insecure_cookies` | true or false | `false` | For development only. Cookies are set over plain HTTP, and the addresses the Hub prints are `http://` with the listener's port. The Hub warns at start when it is `true`. |

How the Hub decides its public address:

| `tls_cert` set | `allow_insecure_cookies` | Addresses printed |
| --- | --- | --- |
| yes | any | `https://<host>`, with the port if it is not 443 |
| no | `false` | `https://<host>` without a port: a reverse proxy on port 443 is assumed |
| no | `true` | `http://<host>`, with the port if it is not 80 |

## `[database]`

Where the Hub keeps its records. Without this table the Hub uses one
SQLite file in `server.data_dir`, as before stage 5, and nothing changes.

With `kind = "postgres"` the Hub keeps its records in PostgreSQL. Every
command that opens the database (`serve`, `check`, `init-admin`,
`backup`, `rotate-keys`, `backend open`, `backend assign`) makes the
checks below first; it never falls back to SQLite. One Hub at a time uses
a database: [postgres.md](./postgres.md#two-hubs-on-one-database) says
what a second Hub, and a command that writes while a Hub runs, do. An
installation on SQLite moves with `db copy`, and `backup` on PostgreSQL
prints the `pg_dump` command for the database
([postgres.md](./postgres.md#moving-from-sqlite)); `db copy` also copies
an installation back to SQLite
([postgres.md](./postgres.md#back-to-sqlite)). [postgres.md](./postgres.md)
says how to prepare a server.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `kind` | `"sqlite"` or `"postgres"` | `"sqlite"` | The database. With `"sqlite"` no other key of the table may be written, so that a half-made move is not ignored. |
| `host` | text | none, required for PostgreSQL | A host name or address, or the absolute path of the directory of the server's Unix socket. |
| `port` | number | `5432` | The server's port. |
| `name` | text | `"openseat"` | The database. |
| `user` | text | `"openseat_hub"` | The role the Hub signs in as. It owns the schema and is not a superuser. |
| `schema` | text | `"openseat"` | The schema of the Hub's tables: lower-case letters, digits and `_`. The role's `search_path` must name this schema and nothing else. The Hub never writes it into SQL. |
| `password_file` | path | unset | The file that holds the role's password. Unset for sign-in by client certificate, or over a socket with `peer`. See below. |
| `tls` | `"verify-full"`, `"verify-ca"` or `"disable"` | `"verify-full"` | How the connection is protected. `"verify-full"`: the server's certificate must chain to a trusted CA and name `host`. `"verify-ca"`: written for a certificate that does not name the host; the client of this release checks the name all the same, so it behaves as `"verify-full"`. `"disable"`: no TLS, accepted only when `host` is a socket directory. |
| `tls_ca_file` | path | unset | CA certificates in PEM to trust for the server. They are trusted in addition to the system's CAs, not in their place. The system's CAs are read from the files that `SSL_CERT_FILE` and `SSL_CERT_DIR` in the Hub's environment name when either is set, as OpenSSL does, and from the system's store otherwise. |
| `tls_client_cert` | path | unset | A client certificate in PEM, X.509 version 3. Give it with `tls_client_key`, or neither. |
| `tls_client_key` | path | unset | The key of `tls_client_cert`. The file is checked as the password file is. |
| `pool_size` | number | `16` | Connections in all, from 3 to 1000, the Hub's lease of the database included: one for the lease, and of the rest a fifth (at least one) for background work and readiness and the others for requests (12, 3 and 1 of 16). |
| `connect_timeout` | duration | `"5s"` | How long to wait to connect, and for a free connection. From `"1s"` to `"1h"`, as are the two below. |
| `statement_timeout` | duration | `"30s"` | Sent to the server at connection. The Hub's own limit on one call is this and 5 seconds. |
| `lock_timeout` | duration | `"5s"` | Sent to the server at connection: how long a write waits for a lock. |

There is no `password` key: a password written in the table is refused,
naming the key and not the value. Nor is a URL or a list of connection
options: `host`, `name` and `user` are refused when they hold a scheme
(`://`), an `@`, an `=` or white space, since such a value may carry a
password, and `check` and the log print them only once they passed. No
setting of the table is read from
the environment, with one exception: `SSL_CERT_FILE` and `SSL_CERT_DIR`,
which choose the system's trusted CAs (see `tls_ca_file`), are honoured
and not refused. There is no key for a connection
pooler: poolers in transaction mode are not supported.

**The password file** holds the password and nothing else. One line end
(`\n` or `\r\n`) at its end is removed; nothing else is changed, so spaces
are part of the password. The file must belong to the Hub's user or to
root, and no other user may read or write it: mode `0600` or `0400`. A
symbolic link is followed, and the file it names is checked, so a secret
that Kubernetes mounts as a link works. A file that others can read is
refused at start, naming `database.password_file`. The password is never
written to a log line, an error, the output of `check` or the API. A new
password takes a restart.

**No `PG*` variables.** A Hub configured for PostgreSQL refuses to start,
and every command above refuses to run, while any of `PGHOST`,
`PGHOSTADDR`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGPASSFILE`, `PGDATABASE`,
`PGSSLMODE`, `PGSSLROOTCERT`, `PGSSLCERT`, `PGSSLKEY`, `PGAPPNAME` or
`PGOPTIONS` is set in its environment. The message names the variable,
never its value. The PostgreSQL client would read these even with every
setting written here, and `PGOPTIONS` would change the schema the Hub
uses. `~/.pgpass` is never read. The variables are refused only with
`kind = "postgres"`: a Hub on SQLite never reads them, and ignores them.

An example, with a password file:

```toml
[database]
kind = "postgres"
host = "db.example.com"
password_file = "/etc/openseat/database.password"
tls_ca_file = "/etc/openseat/tls/database-ca.pem"
```

## `[node]`

The node's name among the Hubs that share one PostgreSQL database, and
where the node keeps its lock. See [cluster.md](./cluster.md).

| Key | Default | Meaning |
| --- | --- | --- |
| `name` | made from the host's own name on PostgreSQL; `local` on SQLite | 1 to 40 lower-case letters, digits and `-`. A name belongs to one host. A name written here is checked as it is written. |
| `runtime_dir` | `/run/openseat` where a backend uses the helper; else `<data_dir>/run` | An absolute path: the directory of the lock file `member.lock`, which a Hub holds for its life. Only the lock is there; sockets and every other runtime file stay where they were. |

The default name is the host's name in lower case, with `-` in place of
every character that is not `a` to `z`, `0` to `9` or `-`, cut to 40
characters: the host `Hub_1.example.com` is the node
`hub-1-example-com`. Two hosts whose names give the same node name
cannot both join: the second is refused with
[`node.name_taken`](./troubleshooting.md#nodename_taken), and needs a
`name` of its own.

`runtime_dir` must be on the node's own machine, and in memory (`tmpfs`)
as `/run` is; `openseat-hub check` says whether it is. A Hub whose data
directory is shared between nodes must set it: the default inside the
data directory would be one lock for all of them. On PostgreSQL a Hub
whose lock would be inside a data directory on a network mount, or
inside one that a node of another name uses, refuses to become active
with [`node.filesystem`](./troubleshooting.md#nodefilesystem). A Hub that cannot make
the directory or lock the file refuses to start with
[`node.runtime_dir`](./troubleshooting.md#noderuntime_dir).

On PostgreSQL several nodes may serve one database, each with a name of
its own; on SQLite the Hub is the only node. The name is what
`openseat admin nodes`, `openseat admin status` and the messages show.

## `[cluster]`

How the nodes of one PostgreSQL database watch each other. The table is
refused with SQLite, naming the key: an installation on SQLite has one
node. Every key must be equal on every node.

| Key | Default | Bounds | Meaning |
| --- | --- | --- | --- |
| `node_timeout` | `30s` | `25s` to `1h` | Silence after which a node may be declared gone. |
| `run_grace` | `5m` | `2m` to `24h` | How long a run goes on without its Hub confirming it. |
| `poll_interval` | `2s` | `500ms` to `1m` | How often a node looks for changes and queued runs. |
| `balancer_cookie` | unset | 1 to 64 letters, digits, `-`, `_`; begins with a letter | The cookie the balancer in front of the nodes keeps a browser on a node by, whose value is the node's name. With `content.mode = "subdomain"` a node that does not hold a space sends a browser to the holder by it; see [A space on one node](./cluster.md#a-space-on-one-node). Leave it unset behind AWS Elastic Load Balancing or Traefik, whose cookie the Hub cannot set. Compared between nodes. |

On SQLite, with one node, only `node_timeout` has an effect: a Hub that
starts with a name whose row was written in another boot of the host
waits until that row's heartbeat is this old.

## `[kubernetes]`

The Hub as a pod of a Kubernetes cluster (see
[kubernetes.md](./kubernetes.md)). It has an effect only on a Hub on SQLite
whose pod the variables of the downward API name, as the chart sets them.

| Key | Default | Meaning |
| --- | --- | --- |
| `accept_shared_volume_risk` | `false` | `true` lets a Hub on SQLite start in a pod whose database file is on a volume that another pod could mount: a claim whose access is not `ReadWriteOncePod`, or a volume the Hub could not read from the cluster's API. Two Hub pods could then open one SQLite file, and keeping a second Hub off it is the operator's. The Hub warns at each start, and `openseat-hub check` names the risk. Without it such a start is refused with [`storage.database_unsupported`](./troubleshooting.md#storagedatabase_unsupported). See [The Hub's own volume](./kubernetes.md#the-hubs-own-volume). |

## `[content]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `mode` | `"subdomain"`, `"host"` or `"same-origin"` | none, required | How spaces are addressed. `"subdomain"`: each space at `<space>.<domain>`; the mode that protects spaces from each other. `"host"`: each space under `/s/<space>/` on the one host `content.host`; spaces are not protected from each other, see [below](#host-mode). `"same-origin"`: each space under `/s/<space>/` on `server.hub_host`; for a development machine only, see [below](#same-origin-mode). |
| `domain` | text | unset; required in `subdomain` mode | Spaces are served at `<space>.<domain>`. It must differ from `server.hub_host` and must not be a name under it, so that a space never shares an origin with the Hub. `server.hub_host` in turn must not be `domain` or a name under it. The Hub warns when the two share a parent domain, because a space could then set cookies that reach the Hub; use a separate domain for content. |
| `host` | text | unset; required in `host` mode | The one host of all spaces in `host` mode. It must differ from `server.hub_host`, must not be a name under it, and `server.hub_host` must not be a name under it. Not accepted in the other modes. |
| `tls_cert` | path | unset | A wildcard certificate for the content domain; in `host` mode, the certificate of `content.host`. Give it with `tls_key`, or neither. |
| `tls_key` | path | unset | The key of `tls_cert`. |
| `allow_insecure_same_origin` | true or false | `false` | Must be `true` for `mode = "same-origin"` to be accepted. |
| `custom_domains` | `"off"`, `"admin"`, or a list of suffixes | `"off"` | Who may attach a custom domain to a space. `"admin"`: who holds `server.domains.attach` (an administrator does), any name. A list such as `["apps.example.com"]`: the owner of a space, a name under a listed suffix. Not accepted in `same-origin` mode. A suffix must not be `server.hub_host`, a name under it, or the content domain or host; the Hub warns when `server.hub_host` is under a listed suffix, because a page there could set cookies that reach the Hub. List a suffix used for nothing else. See [custom-domains.md](./custom-domains.md). |
| `certificates` | list of `{ cert, key }` | `[]` | Certificates and keys for custom domains, as absolute paths. Read at start; a file that cannot be used is reported and left out, and the Hub starts. Needs `server.tls_cert`. |
| `tls_terminated_upstream` | true or false | `false` | `true` when a proxy in front ends TLS for custom domains. Every attached domain is then served, to peers in `server.trusted_proxies` only, which must not be empty. |
| `reserved_labels` | list of labels | `["www", "mail", "login", "auth", "sso", "api", "admin", "hub"]` | First labels that cannot be attached under a suffix. |

### Host mode

`mode = "host"` with `host = "<name>"` serves every space on one content
host: a space at `https://<host>/s/<space>/` and an alias at
`https://<host>/<alias>/`. It needs one DNS name and one ordinary
certificate for content. `content.domain` is not used.

**Spaces are not protected from each other.** They share one browser
origin: a page of one space can read and change, as its viewer, every space
that viewer may open, and can set cookies for the whole host. Use it only
where every publisher is trusted with every other publisher's viewers. The
Hub's own host stays a separate origin and keeps its protection. The Hub
states the warning at every start, in `openseat-hub check` and in `openseat
admin status`.

How requests, cookies and redirects are treated is described in
[addresses.md](./addresses.md#the-host-mode).

### Same-origin mode

`mode = "same-origin"` with `allow_insecure_same_origin = true` serves every
space on the Hub's own host, at `<hub origin>/s/<space>/`. It needs no
wildcard DNS record and no second certificate, which is why it exists: to
try the Hub on a laptop. `content.domain` is not used.

**It is not a production mode.** The page of any space runs in the same
browser origin as the Hub's sign-in pages and as every other space. A hostile
application can read every space its viewer may open, and can drive the
sign-in pages in the viewer's name. Use it only where every publisher is
trusted. The Hub says so at every start, in `openseat-hub check` and in
`openseat admin status`.

What the Hub does in this mode:

*   A request for `/s/<space>/...` on the Hub's host goes to the space. The
    application is asked for the path without the prefix, and receives the
    prefix in the `X-Forwarded-Prefix` header, in `OPENSEAT_BASE_PATH`, and
    as `{base_path}` in its launch command. `/s/<space>` redirects to
    `/s/<space>/`. Every other path is the Hub's. No other host is served.
*   The reserved path of a space is `/s/<space>/.openseat/`.
*   The Hub's cookies for a space (content session, routing, sign-in state)
    have `Path=/s/<space>/`, so a browser does not send them to another
    space. Over HTTPS their names begin with `__Secure-` instead of
    `__Host-`, because a `__Host-` cookie cannot have such a path. The path
    is no protection against another space's page.
*   `Set-Cookie` of an application: a `Path` outside `/s/<space>` gets the
    prefix put in front. `Service-Worker-Allowed` and `Clear-Site-Data` are
    removed. `Location`, `Content-Location`, the address in `Refresh` and
    the targets in `Link` that are a path of the application's own, not
    under the prefix, get the prefix put in front.
*   An application that sets a cookie with the `__Host-` prefix loses it:
    a browser accepts such a cookie only for the whole host, so the Hub
    leaves it out and says so in its log once for each space.
*   The details, and the same rules for `host` mode, are in
    [addresses.md](./addresses.md#the-host-mode).

## `[dashboard]`

The dashboard is a web application that the Hub serves on a host name of its
own, a different browser origin from the Hub's. A configuration with no
`[dashboard]` table keeps it off. The file written for a new installation
([`packaging/hub.toml.example`](../packaging/hub.toml.example)) has the table
with `enabled = true` and `host = "dashboard.hub.example.com"`: change the
name together with `server.hub_host`, give it a DNS record of its own, and
use a certificate that names it. Set `enabled = false` for a Hub without the
dashboard. The container image and the Kubernetes chart keep it off; see
[install.md](install.md) and [upgrade.md](upgrade.md).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `enabled` | true or false | `false` | Whether the Hub serves the dashboard. With `false`, nothing is served on the host, the Hub answers `421` for it, and the API sends no cross-origin header. |
| `host` | text | unset; required when `enabled` is `true` | The dashboard's host name, in lower case, without scheme, port or path. |

The Hub refuses to start, and `openseat-hub check` reports, when `host`:

*   is `server.hub_host`;
*   is `content.domain` or a name under it (`subdomain` mode), or is
    `content.host` or a name under it (`host` mode);
*   is already an address of a space, such as a custom domain. While the
    dashboard is on, the API also refuses to attach that name to a space;
*   is set with `enabled = true` in `content.mode = "same-origin"`, where
    spaces share the Hub's host.

The Hub warns when `host` is a name under `server.hub_host`, except
`dashboard.<server.hub_host>` itself when cookies are not set over plain HTTP
(`server.allow_insecure_cookies` is `false`): the cookies are then `__Host-`
cookies, which a name above them cannot set or read. Over plain HTTP that name
is warned of too. It also warns when the dashboard is on, `host` is still a
name under `example.com` and `server.hub_host` is not: the example's name was
not changed. `openseat-hub check` warns when the certificate in
`server.tls_cert` does not name `host`.

What you provide: a DNS name that reaches the Hub, and a certificate. The
Hub serves the dashboard with its own certificate (`server.tls_cert`), which
must name the host; `check` warns when it does not. Behind a proxy that
ends TLS, send the name to the Hub as for any other.

What the Hub does for the host:

*   It serves one page at `/`, and its files under names that hold a hash of
    their content, at `/assets/`, kept by browsers for a year. The page is
    never kept. Both are part of the Hub's binary. Nothing else is served
    there: no API, no sign-in, no cookie.
*   The page carries a policy that loads nothing but its own files, runs no
    inline script, and connects only to the Hub's origin. Browsers report
    violations of it to `/csp-report`; the Hub counts them by rule and
    blocked origin, in memory and bounded, and does not write them to the
    event log.
*   The Hub's API (`/api/...` on the Hub's host) tells a browser that this
    one origin may call it, without cookies: `Access-Control-Allow-Origin`
    names the dashboard's origin exactly, never `*`, and
    `Access-Control-Allow-Credentials` is never sent. A preflight from any
    other origin is refused with `auth.origin_refused`. The Hub's pages get
    no such header.

A `[dashboard]` table with `enabled = false` is still checked for form: a
`host` that is not a host name, or that is the Hub's host or under the
content domain, is refused even though nothing is served. The rule for
changes on the Hub's own pages is not part of this table; it holds with the
dashboard on or off, see [addresses.md](./addresses.md#changes-on-the-hubs-own-pages).

## `[isolation]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `uid_range` | two integers | `[61184, 65519]` | The first and the last user id the helper may give to spaces and builds. The first must be lower than the last and at least 1000. The range must not include 65534, 65535 or 4294967295. The default is also systemd's range for `DynamicUser=` services: the helper never chooses an id that systemd gave out, that has an account it did not make, or that a process holds, and writes its accounts early in the boot so that systemd sees them. For a new installation, choose a range outside systemd's and outside every account, for example `[200000, 299999]`, so that no dynamic user can ever be given a space's id; why, and what the helper does not see (a name service that asks a server itself), is in [platforms.md](platforms.md#differences-found-and-what-the-helper-does). An existing installation keeps its range. |
| `require` | list of protections | all six | The protections the backend must report. If one is missing, the Hub starts, serves its API, and refuses every deployment with `isolation.protection_missing`. No name may appear twice. |
| `namespace` | string | absent | For tests, beside an installation: 1 to 8 small letters or digits, starting with a letter. Absent, every name of the `systemd` kind is `openseat...` as it always was. With it, the prefix is `openseat-ns-<namespace>` and every name derives from it: units `<prefix>-i-`, `-r-`, `-b-`, `-p-`, `-n-` and `-v-`, deadline timers `dl-<prefix>-...`, unit users `<prefix>-u<id>`, groups of volumes `<prefix>-v<gid>`, the runtime directory `/run/<prefix>`, the directory of network namespaces `/run/<prefix>-netns` and the helper's socket `/run/<prefix>-helper/helper.sock` (the socket is derived, not configured, and the helper refuses to serve another). A helper and a Hub that read the same file agree on the names without any message between them. The helper owns that one prefix: it refuses, lists, stops and sweeps no unit of another, and treats another installation's account records as foreign. Not compared between the nodes of a cluster. `/run/userdb` and its lock are shared. The package's units, socket and tmpfiles are those of the default prefix; an AppArmor profile for `pasta` that names `/run/openseat-netns` does not allow `/run/<prefix>-netns`, and the installation's `prerm` stops only `openseat-i-`, `-r-`, `-b-`, `-p-`, `-n-` and `-v-` units, and removes only the records of `openseat-u<id>` and `openseat-v<gid>`. |
| `volume_gids` | two integers | absent | The first and the last group id the helper may give to the volumes of galaxies. There is no default: without it there are no volumes on the `systemd` backend. The first must not be higher than the last and must be at least 1000. The range must not include 65534, 65535 or 4294967295, and must not meet `uid_range`. Choose one outside every group of the host and every range in `/etc/subgid`, for example `[70000, 70999]`: useradd gives subordinate ids from 100000 on. |

The six protections are `fs_isolation`, `distinct_identity`,
`resource_limits`, `peer_isolation`, `network_policy` and
`survives_hub_restart`.

This table applies to the `systemd` backend. For a backend of kind `process`
nothing is required, whatever `require` says, and `uid_range` is not used.

## `[limits]`

The most a space may ask for, and the budget of the host.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `max_instances` | integer | `20` | The highest `max_instances` a space may set. |
| `slots_per_instance` | integer | `200` | The highest `slots_per_instance` a space may set. |
| `cpu` | number | `8` | The highest `[resources] cpu` a space may set. |
| `memory` | size | `"16GiB"` | The highest `[resources] memory` a space may set. |
| `pids` | integer | `512` | The highest `[resources] pids` a space may set. |
| `allow_launch_override` | true or false | `true` | Whether a publisher may replace the launch command with `[launch] command`. |
| `host_instances` | integer | `200` | No instance is started beyond this many on the host. |
| `host_memory` | size | unset | The memory budget of the host. Unset means memory is not counted. |
| `bundle_size` | size | `"1GiB"` | The largest bundle accepted. |
| `bundle_files` | integer | `50000` | The most files in a bundle. |
| `uploads_per_user` | integer | `2` | Uploads of bundles one user sends at once, counted apart for each kind: bundles of this Hub (`openseat deploy`) and archives in another program's format (foreign bundles, the Connect extension). One more is refused with `auth.throttled` (429). At least 1. |
| `concurrent_uploads` | integer | `32` | Uploads the Hub takes at once of each kind, of everyone. One more is refused with `auth.throttled`. Each upload in progress holds a thread that unpacks or checks the archive as it arrives. At least `uploads_per_user`. See [Uploads](#uploads). |
| `upload_time` | duration | `"2h"` | The longest an upload may take, start to end. Beyond it: `request.timeout` (408), and what arrived is removed. From 1 minute to 24 hours. It applies to `openseat deploy` too. The Hub warns at start, and does not refuse, when `bundle_size` divided by `upload_time` is above 1 MiB a second: a bundle of the largest size then needs a faster link than that. |
| `upload_min_per_minute` | size | `"64KiB"` | The least an upload must send in each minute after its first; in the first minute some bytes must come. A slower upload is ended with `request.timeout`, and what arrived is removed. At least 1 byte, at most `bundle_size`. |
| `concurrent_runs` | integer | `4` | Runs of jobs across the server at once. Further runs wait; spaces take turns. With several nodes on one database it is a limit of each node. |
| `runs_per_space` | integer | `2` | Runs of one space at once, for a space with `concurrency = "allow"`. |
| `run_queue` | integer | `10` | Runs of one space that may wait. A request beyond it is refused with `run.queue_full`. |
| `run_timeout` | duration | `"6h"` | The longest `[job] run_timeout` a space may set. |
| `schedule_firings_per_day` | integer | `288` | The most firings a schedule may have on a day without a clock change: its matching minutes times its matching hours. More is refused with `schedule.too_frequent`. From 1 to 1440. See [schedules.md](./schedules.md). |
| `mail_per_space_per_hour` | integer | `200` | Mails one space may cause in a clock hour; the rest are dropped. A mail to the owner about a failure is exempt. At least 1. See [mail.md](./mail.md#limits). |
| `mail_per_hour` | integer | `2000` | Mails the Hub may send in a clock hour. At least 1. |
| `output_size` | size | `"1GiB"` | The largest output of a run that is published. Beyond it: `run.output_too_large`. |
| `output_files` | integer | `50000` | The most files and directories in an output. |
| `aliases_per_space` | integer | `5` | The most aliases one space may have. One more is refused with `conflict.address_limit`. See [addresses.md](./addresses.md). |
| `domains_per_space` | integer | `3` | The most custom domains one space may have, counted apart from aliases. One more is refused with `conflict.address_limit`. See [custom-domains.md](./custom-domains.md). |
| `source_download` | size | `"1GiB"` | The largest repository archive a deployment from a Git source downloads. Beyond it: `source.too_large`. What it unpacks to, the part outside the project's directory included, may be four times this. See [deploy-from-git.md](./deploy-from-git.md). |
| `source_download_time` | duration | `"10m"` | The longest that download may take, start to end, redirects included: a service that sends slowly cannot hold a request. Beyond it: `source.unavailable`. From 10 seconds to 30 minutes; the CLI waits 45 minutes for the answer. |
| `hub_socket_connections` | integer | `4096` | Connections open at once on all the [Hub sockets](./hub-socket.md) together; a connection beyond it is closed at once without an answer. Keep it well under the Hub's `LimitNOFILE` (65536 in the packaged unit). At least 160: 4 times the 40 connections one space may hold, so that a few spaces cannot take them all. |

A space that asks for more than a limit fails with `plan.limit_exceeded`.

### Uploads

The two kinds of upload (bundles, and archives in another program's
format) each have their own `concurrent_uploads` places, so that many
uploads of one kind, such as a fleet of Connect clients, never refuse the
other: the Hub holds at most twice `concurrent_uploads` upload threads.
A place is held until the thread that unpacks the archive has ended, not
only until the answer is sent. The pace rule replaces a bare idle limit:
a client that sends one byte a minute cannot hold a place for
`upload_time`; it must send `upload_min_per_minute` in every minute after
the first. The default, 64 KiB a minute, is about 1 KiB a second, far
below any working link. A client that keeps to exactly that pace still
holds its place until `upload_time` ends (two hours by default); this is
accepted. Raise `upload_min_per_minute` to free places sooner.

## `[defaults.resources]`

Used where a space sets none. Each value must not be greater than the
matching key of `[limits]`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `cpu` | number | `1` | CPUs for each instance. |
| `memory` | size | `"2GiB"` | Memory for each instance. |
| `pids` | integer | `256` | Processes and threads for each instance. |
| `network` | `"allow"` or `"deny"` | `"allow"` | Whether an instance may open outbound connections. |

The `process` backend enforces none of these four. It reports
`resource_limits` and `network_policy` as missing.

What `network` means on the `systemd` backend. Either way an instance has
a network namespace of its own: nothing outside it, not the host and not
another instance, can connect to a TCP port it binds or to an abstract
Unix socket it opens. The Hub reaches it through its Unix socket file
only.

| Value | The instance can | The instance cannot |
| --- | --- | --- |
| `"deny"` | Use Unix sockets and nothing else. | Open any network socket, resolve a name, reach anything. |
| `"allow"` | Open outbound connections, TCP and UDP, over IPv4, and over IPv6 where the host has a default IPv6 route; resolve names through the host's resolver; use its own loopback address, and bind ports there for its own processes. | Reach the host: its loopback address, its other addresses, its abstract Unix sockets. Reach link-local addresses (`169.254.0.0/16`, which holds the metadata service of a cloud, and `fe80::/10`). Accept a connection from outside. |

With `"allow"` an instance can reach other machines the host can reach,
the site's private network included; restrict that at the site's
firewall. Each such instance has one `pasta` process (package `passt`),
about 28 MiB of memory, which is not counted against the instance's
memory limit. The instance sees `nameserver 169.254.1.1` in
`/etc/resolv.conf`, with the host's search list; `pasta` forwards the
queries to the host's first resolver.

## `[defaults.env]`

A table of variables given to every instance, with the lowest precedence: a
space's own `[launch] env` wins. Empty by default. A name must be made of
letters, digits and `_`, must not begin with a digit, and must not be a
reserved name (see [project-file.md](./project-file.md#launch)).

```toml
[defaults.env]
TZ = "UTC"
```

## `[builds]`

Environment builds, which run during the `restore` phase.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `concurrent` | integer | `2` | How many builds run at once. |
| `cpu` | number | `4` | CPUs for one build. |
| `memory` | size | `"8GiB"` | Memory for one build. |
| `timeout` | duration | `"30m"` | A build that takes longer fails with `restore.timeout`. |

The `process` backend does not enforce `cpu` and `memory`.

The log of a build keeps about 16 MiB of output. Of more, the first 14 MiB and the
last 2 MiB are kept, and one line between them says that the rest is left out.
The build goes on. A Rust build that is made a second time without the cache or
the store has this limit for each try; of a build that was cut off, the whole
log is kept within one. The Hub looks at the size four times a second, so for a
moment the file can be larger, by what a build writes in that time. This bounds
what a log takes and is no limit of the disk. No key changes it.

The log of a deployment, which a person who follows it reads, is another one: it
holds 100,000 lines at most, and then a line that says it is full. It has the
build's first 14 MiB as they come and the end once the build has ended, as far
as there is room. The error of a failed deployment has the last lines in every
case.

On a `systemd` backend an environment of any kind may hold 2,000,000 files,
directories and links at most, and 128 levels of directories. No key changes
this. A build that made more fails with `openseat-helper refused (Refused): the
tree has more entries (files, directories and links) than the 2000000 that are
allowed`.

## `[builds.rust]`

The limits of a Rust build, which has two steps: fetching the crates, and
compiling them. A Rust build takes its limits from this table, not from
`[builds]`, except `cpu` and `memory`, which are read from `[builds]` where
this table does not set them.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `timeout` | duration | `"1h"` | How long a build may take: one deadline for the fetch and the compile together, the compile getting what the fetch left; at least `"1m"`. |
| `memory` | size | `[builds] memory` | Memory for one build; at least `"256MiB"`. |
| `cpu` | number | `[builds] cpu` | CPUs for one build. Cargo runs that many jobs, rounded up. |
| `disk` | size | `"20GiB"` | The most a build may write, in its scratch directory and its environment together; at least `"1GiB"`. |
| `concurrent` | integer | `1` | How many Rust builds run at once; at least `1`, and not more than `[builds] concurrent`. |

The restore step of every deployment waits at least as long as `timeout` once
an `[[interpreters.rust]]` entry is listed or a key of this table is set.

With every key at its default a build gets 1 hour, 8 GiB of memory, 4 CPUs,
20 GiB of disk, and runs alone.

`disk` is measured every 15 seconds. It is a soft limit: a build can write
past it for a short time, and is stopped when the next measure finds it.
Whatever the limit, the helper also stops a build when the disk it writes to
has less free space than a reserve of 1 GiB or 5 % of the disk, whichever is
smaller. A directory of the build that cannot be read is counted as over the
limit.

The helper reads this table when it starts, so a change takes effect when the
helper is restarted.

## `[cache]`

What one build may reuse of another. The table is optional and is for the Rust
builds of a `systemd` backend alone: those of Python, R and Elixir, and every
build on a `process` backend, use `none`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `strategy` | `"none"` or `"curated"` | `"none"` | `none`: a build reuses nothing that another one downloaded or compiled. A finished environment is used again when nothing it was built from has changed. `curated`: see below. |
| `max_size` | size | `"20GiB"` | The most that everything kept may take on the disk, the crates and the compiled files of all spaces together. It has no effect with `none`. |

`openseat-hub check` shows the strategy that is in effect, and why it has no
effect on a Hub that has no `systemd` backend: on `process` every build runs as
the Hub's own user, so nothing would keep what one person's build left from
another's.

With `curated` a Rust build uses

*   the crates that any build of the Hub downloaded, each compared with the
    checksum in the lockfile at every use; and
*   what Cargo compiled in the last build of the **same person** in the **same
    space**, with the same toolchain, platform, profile, features and vendored
    crates. The project's own code is compiled again each time.

A finished environment is used again too when nothing it was built from has
changed, but only for the same person, and not after a clearing. So the first
deployment after the change to `curated` builds, and so does the first one of
each further person with the same source.

The person is the one who deploys in a browser or with the token of
`openseat login`. A token made with `openseat tokens create`, a deployment by
following a Git source, and a rebuild by the operator are nobody's builds: they
use the crates and compile everything. So do your own with
`openseat deploy --clean-build`. The log of a deployment that nobody is the
person of says so. A token of `openseat login` from before this release may not
say that a person signed in, for one who signed in through a provider; sign in
once more to use the cache.

`openseat cache clear` removes what is kept for a space, of everybody. It stops
nothing: a build that is running may still go live with what it took from the
cache, and rolling back to an earlier version brings back what was built with the
cache. The same holds after `strategy` was set to `none`. See
[cli.md](./cli.md#openseat-cache).

### The size

The Hub removes what is more than `max_size` before and after each build that
uses the cache, and once an hour: first what was compiled, then the crates, and
of each the longest unused first. When what one build compiled is larger than
`max_size` by itself, it is removed and the deployment's log says so; nothing
else goes in its place, and the next build compiles everything.

*   What was taken out of the cache and could not be removed from the disk yet
    takes room besides. Nothing else is removed for it; each of the three tries it
    again first, and the Hub's log says how much it is.
*   One deployment can go over `max_size` while it runs. What it uses is counted
    only when it is kept: until then its disk is limited by
    [`[builds.rust] disk`](#buildsrust).
*   When the disk of the data directory has less free space than the 1 GiB or 5 %,
    whichever is smaller, at which a build is stopped, each of those three goes on
    until that much is free or the cache is empty. A disk that fills in between is
    not watched for this.
*   What was compiled for a space is not kept beyond the space. It stays when the
    space moves to another node of a cluster, whose members share the directory,
    and when the space comes to a galaxy or leaves one: each part is still only
    for the person whose build made it.
*   With `none`, the hourly clean-up removes what an earlier `curated` left.

Every node of a cluster must have the same `strategy`. Turn `curated` on when
all nodes run this release: one of the release before refuses it at start.

## `[builds.elixir]`

The limits of an Elixir build, which has two steps: fetching the packages,
and compiling them with the project. Elixir projects are built on a `systemd`
or `process` backend; `process` does not enforce `cpu` and `memory`. On
`systemd` the Hub keeps `timeout`, and `openseat-helper` applies the other
limits from its own reading of this file, so restart both after a change. None
of the values is read from `[builds]`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `timeout` | duration | `"30m"` | How long a build may take: one deadline for the fetch and the compile together; at least `"1m"`. |
| `memory` | size | `"4GiB"` | Memory for one build; at least `"256MiB"`. |
| `cpu` | number | `4` | CPUs for one build. |
| `disk` | size | `"10GiB"` | The most a build may write, in its scratch directory and its environment together; at least `"1GiB"`. |
| `concurrent` | integer | `1` | How many Elixir builds run at once; at least `1`, and not more than `[builds] concurrent`. |

The restore step of every deployment waits at least as long as `timeout` once
an `[[interpreters.elixir]]` entry is listed or a key of this table is set.

## `[repositories]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `allowed_hosts` | list of host names | `["pypi.org", "files.pythonhosted.org"]` | The hosts a build may reach. A lockfile that names another host fails with `restore.repository_denied`. A repository may answer with a redirect to a second host, which must be listed too: Posit Package Manager (`packagemanager.posit.co`) redirects some downloads to `rspm-sync.rstudio.com`. |
| `r` | URL | unset | The R package repository. No default: without it an R build fails with `restore.repository_denied`. An `https` URL on port 443 whose host is in `allowed_hosts`. A lockfile's own repositories are not used. |
| `r_platform` | text | `"noble"` | The platform part of a binary repository path. One path segment. It is given to renv, which uses it only for a Posit Package Manager repository. |
| `cargo` | text | `"sparse+https://index.crates.io/"` | The Cargo registry of a Rust build: `sparse+https://` or `registry+https://`, a host name and an optional port, with no user name or password (a `sparse+` URL ends in `/`). For a Rust build that uses crates.io, its host `index.crates.io` and `static.crates.io` must be in `allowed_hosts`. A port other than 443: see below. |
| `hex` | text | `"https://repo.hex.pm"` | The Hex repository of an Elixir build: `https://`, a host name, and an optional port and path, with no user name or password and no `/` at the end. For an Elixir build its host must be in `allowed_hosts`, and `github.com` too for a standard Phoenix project, which has packages from there. A port other than 443: see below. |

A build reaches port 443 only. `cargo`, `hex` and the `index` of a private
registry may name another port, and the Hub starts with it, but a project
that would fetch from there fails with `restore.repository_denied` before
its build. Serve the repository on port 443, for example behind a reverse
proxy. A Rust project with vendored packages fetches nothing and builds.
`openseat-hub check` names each such key, once an interpreter that would use
it is listed.

With the `process` backend a build is asked to use the Hub's build proxy, but
nothing forces it to: the build uses the host's network.

With the `systemd` backend a build has no network at all. Its unit has an
empty network namespace; its programs are pointed at `127.0.0.1:3128`
inside it, where a relay carries each connection to the Unix socket of
the build's proxy. So `allowed_hosts` is everything a build can reach,
on port 443 only.

### `[[repositories.cargo_registries]]`

A private Cargo registry, besides `cargo`. One entry for each registry.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | text | none, required | The name Cargo uses for it: 1 to 64 letters, digits, `_` or `-`, not starting with `-`. Not `crates-io`. Listed once. It must be the same name the project's `Cargo.toml` gives the registry (`registry = "<name>"`): the Hub writes the registry's name from this entry, and a project that uses another name for the same index is not given the token, and Cargo fails with "registry index was not found in any configuration". |
| `index` | text | none, required | `sparse+https://` or `registry+https://`, with a host name and an optional port, and no user name or password (a `sparse+` URL ends in `/`). Listed once, and not the same as `cargo`. A port other than 443: see `[repositories]`. |
| `token_file` | path | unset | The file that holds the registry's token. A plain absolute path. Leave it out for a registry that needs no token. Only a `sparse+` index can have one, and at most 16 entries may. |

```toml
[[repositories.cargo_registries]]
name = "corp"
index = "sparse+https://crates.example.test/index/"
token_file = "/etc/openseat/corp.token"
```

The token file is root's, a regular file (not a link), with mode `0600`.
Its directories, up to `/`, are root's, are not links, and cannot be
written by the group or others. Only the helper reads it: it gives the
token to the fetch step of a build as a systemd credential, never as an
environment variable, and the compile step has none. The helper refuses a
build whose token file is not like that, and says which file and what is
wrong. The index host must be in `allowed_hosts`. A `process` backend
cannot keep the token from the build, and refuses a build that needs one
(from F13).

## `[[interpreters.python]]` and `[[interpreters.r]]`

One entry for each installed interpreter. At least one entry in total is
required. This holds for the four tables together: `[[interpreters.python]]`,
`[[interpreters.r]]`, `[[interpreters.rust]]` and `[[interpreters.elixir]]`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `version` | text | none, required | Numbers separated by dots: `"3.12"` or `"3.13.1"`. A version may be listed once for each language. |
| `path` | path | none, required | The executable. |

```toml
[[interpreters.python]]
version = "3.12"
path = "/usr/bin/python3.12"
```

`openseat-hub check` runs each interpreter and compares what it reports.
`version = "3.13"` fits an interpreter that reports `3.13.1`.

A space that asks for a plain version gets that exact version if it is
listed, otherwise the newest listed patch release of the same minor version.
A constraint such as `>=3.11` gets the newest listed version that satisfies
it. If none fits, the deployment fails with
`restore.interpreter_unavailable`.

Print the installed interpreters as entries to paste:

```bash
openseat-hub detect-interpreters
```

## `[[interpreters.rust]]`

One entry for each installed Rust toolchain. Entries are optional: a Hub
without them builds no Rust. Only a `systemd` or `process` backend builds it.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `version` | text | none, required | `"1.97"`, `"1.97.0"`, `"beta"` or `"nightly-2026-11-01"`. A version may be listed once. |
| `path` | path | none, required | The path of that toolchain's own `cargo`, with `rustc` beside it. A rustup proxy is refused. |

```toml
[[interpreters.rust]]
version = "1.97.0"
path = "/opt/rust/1.97.0/bin/cargo"
```

The operator installs the toolchains, and the C compiler a Rust build links
with. A build sees `/usr` and the toolchain's own directory, so a crate that
binds a C library needs that library's development package. On Ubuntu, as root,
with [rustup](https://rustup.rs):

```bash
apt-get install -y gcc libc6-dev
export RUSTUP_HOME=/opt/rust
rustup toolchain install 1.97.0 --profile minimal --no-self-update
openseat-hub detect-interpreters
```

The last command prints the entry. Install a toolchain where every user can read
it, and not below `/home` or `/root`.

`openseat-hub check` runs each toolchain, compares the release it reports,
looks for the C linker (`cc`), and names the version of the C library.

## `[[interpreters.elixir]]`

One entry for each installed Elixir, with the Erlang, Hex and Rebar it is used
with. The operator installs all four; [phoenix.md](./phoenix.md#on-the-server-once)
shows how on Ubuntu 24.04. Without an entry the Hub builds no Elixir project.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `version` | text | none, required | `"1.18"` or `"1.18.4"`. A version may be listed once; `"1.18"` and `"1.18.0"` count as the same. |
| `path` | path | none, required | The program `elixir` of an installation, with `mix` beside it. It may be a link to it, such as a distribution's `/usr/bin/elixir`. The shim of a version manager is refused. |
| `erlang` | path | none, required | The directory with `bin/erl`. |
| `mix_home` | path | none, required | The `MIX_HOME` with one Hex, and with Rebar, filled by this Elixir itself: where Rebar lies in it differs from one version of Elixir to the next (1.18.3 and 1.18.4, for example). |

Each is a plain absolute path: no `.` or `..` part, no `/` at the end, no `:`
and no control character.

```toml
[[interpreters.elixir]]
version = "1.18.4"
path = "/opt/elixir/1.18.4/bin/elixir"
erlang = "/opt/erlang/27.3.4"
mix_home = "/opt/elixir/mix-1.18"
```

At their real places Elixir and Erlang each have the directories `bin` and
`lib`, and `mix_home` has `archives` and `elixir`; none of these may be a link.
All three lie outside the Hub's own directories. `openseat-hub check` and
`openseat-helper` refuse an entry otherwise. Nobody but root may write in them;
the archives of Erlang need `chmod -R go-w` for that.

Fill `mix_home` once, as root, for each Elixir that uses it:

```bash
export PATH=/opt/elixir/1.18.4/bin:/opt/erlang/27.3.4/bin:$PATH
export MIX_HOME=/opt/elixir/mix-1.18
mix local.hex --force
mix local.rebar --force
```

From Debian's or Ubuntu's packages, install `elixir`, `erlang-nox` and
`erlang-dev`; with `elixir` alone common packages do not compile. The entry then
has `path = "/usr/bin/elixir"` and `erlang = "/usr"`.

`openseat-hub check` runs `elixir --version` and compares the release it
reports, asks that Elixir which Hex and Rebar it finds in `mix_home`, compiles
a small project of its own, and looks for the C compiler (`cc`) that packages
with C code need. It also looks for `openseat-mix` and `git`, which fetch the
packages, and on a `systemd` backend asks the running `openseat-helper`
whether it can build Elixir. See
[cli.md](./cli.md#openseat-hub-check).

A project's `.tool-versions` chooses by major and minor version: `1.18.2-otp-27`
gets the newest listed 1.18. The setting `[runtime] elixir` is matched as a
Python version is, so it can ask for an exact one. Without either, the newest
listed is taken. If none fits, the deployment fails with
`restore.interpreter_unavailable`.

## `[elixir]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `migrate_timeout` | duration | `"10m"` | How long the function that changes a project's database may run; at least `"1s"`. A deployment runs that function once, before the first instance of the new version starts. It never runs longer than `limits.run_timeout`, also when this value is larger; the Hub warns about such a value when it starts. |

### `[[elixir.tools]]`

The programs that build a project's assets. A project would otherwise download
them during its build, which has no network on a `systemd` backend. One table for each version.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | `"esbuild"` or `"tailwind"` | none, required | Which tool it is. |
| `version` | text | none, required | Three numbers: `"4.3.3"`. Listed once for each tool. |
| `path` | path | none, required | The program itself, as a plain absolute path. |

```toml
[[elixir.tools]]
name = "tailwind"
version = "4.3.3"
path = "/opt/elixir/tools/tailwindcss-4.3.3"
```

A build is given every listed `tailwind`, since a project looks for the version
it names, and the newest `esbuild`. The package `tailwind` before 0.5, which
projects of Phoenix 1.7 have, looks for a program without a version in its
name. It gets the only `tailwind` that is listed. With several listed, it gets
the one whose version stands in the project's `config/config.exs` in quotes,
such as `version: "3.4.17"`; if none or more than one does, it finds none.
`openseat-hub check` runs each and compares
the version it reports.

## `[rust]`

Whether a publisher may bring a finished program instead of source. The table
is optional. Such a program runs on a `systemd` or `process` backend only. With
the switch on, the account that deploys it still needs the permission
`space.deploy_binary` in the space, and so does its token.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `allow_binary` | boolean | `false` | Whether a publisher may bring a finished program. With `false` nobody may, whatever their role. It is not about programs the Hub builds from source. |
| `binary_max_size` | size | `"256MiB"` | The largest program that is accepted. When the table is changed from the defaults, it must be from `"1MiB"` to `limits.bundle_size`. |

The switch is about the setting `[runtime] binary` of a project of the built-in
types `rust` and `script-rust`, and about an operator's content type whose plan
brings such a program. A setting of another type that happens to be named
`binary` is not meant. The switch does not search bundles:
it says nothing about a program that a script of a bundle starts, or that a
Python or R package contains.

Turning the switch off stops nothing that runs. A space that serves an uploaded
program goes on. It may be restarted and scaled, and its settings and secrets
may be changed. Deploying, rolling back, rebuilding and moving it are refused.
After an upgrade of the host's system such a space needs a rebuild, so it may
stay down until the switch is on again or its source is deployed.
`openseat-hub check` names these spaces while the switch is off, and so does
`openseat admin status` (`GET /api/v1/admin/status`, in
`uploaded_programs_switched_off`). `openseat admin binaries`
(`GET /api/v1/admin/binaries`) lists every space that serves an uploaded
program, whatever the switch says. Both need `server.status.read` and name only
the spaces that the caller may open.

**Whom to allow.** The Hub cannot know what an uploaded program contains or
does, and cannot tie it to any source. A program built from source is no safer
to run, but its source is in the bundle and the build can be repeated. The
sandbox protects the Hub, the host and other spaces in the same way in both
cases. It does not protect a space's own secrets and data from its own program.
Turn the switch on only if you trust the build process of everyone who may then
upload as you trust their source. That is, at once, every owner of a space in
that space and every administrator, also by the tokens they made before with
the word `deploy`, `deploy:<space>` or `admin`; others need a role with
`space.deploy_binary`. [upgrade.md](./upgrade.md#uploaded-programs-rs6) says how
to narrow this first, and
[security-review.md](./security-review.md#uploaded-programs-rs6) what is
checked.

In a cluster every node must have the same `[rust]` table, unless it is the
default on all of them: see
[Nodes must be alike](./cluster.md#nodes-must-be-alike).

## `[tools]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `uv` | path | `"/usr/lib/openseat/uv"` | The uv binary the Hub runs to build Python environments. Nothing installs uv at this path; set the key to where uv is. |
| `renv_version` | text | `"1.1.5"` | The renv version installed into R build libraries. |

### `[[tools.installed]]`

Tools the operator installed for jobs. One table for each. The `quarto`
content type needs a tool named `quarto`, and `rmarkdown` one named
`pandoc`. See [jobs.md](./jobs.md#tools-the-operator-installs).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | text | required | How content types name the tool, for example `"quarto"`. Also the name of the program. |
| `version` | text | required | The installed version, for example `"1.11.9"`. `openseat-hub check` compares it with what `<path>/<name> --version` prints. |
| `path` | path | required | The directory that holds the program, for example `"/opt/quarto/bin"`. A run sees the directory above `bin` read-only. |

```toml
[[tools.installed]]
name = "quarto"
version = "1.11.9"
path = "/opt/quarto/bin"
```

The helper of the `systemd` backend reads this list too and lets a run see
no other tool. Restart it after a change.

## `[access]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `cache_ttl` | duration | `"30s"` | A revoked session, token or access rule stops working within this time. |
| `max_stale` | duration | `"5m"` | How long cached entries are trusted while the database cannot be reached. Not shorter than `cache_ttl`. While the database is slow beyond `fetch_timeout`, this rule admits an entry younger than `max_stale`: a token revoked through another node can still be admitted here for up to `max_stale` (a change made through this node removes the entry at once). |
| `fetch_timeout` | duration | unset | How long one read of the database for this cache may take before it counts as a database that does not answer (then `max_stale` applies as above, and a token with no entry is refused as unavailable). Unset: `"2s"` when the database is SQLite and its file is under `server.data_dir` (a volume that stalls would hold every request), no limit with PostgreSQL or a file kept elsewhere by `server.state_dir`. `"0s"` sets no limit. Otherwise from `"100ms"` to `"5m"`. |

## `[auth]`

Who may sign in, and how. The guide is [sign-in.md](./sign-in.md).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `local` | text | `"all"` | Who may sign in with a local password. `"all"`: every account that has one. `"admin_only"`: accounts with the `admin` role only; for others a password is refused with `auth.invalid_credentials`. |
| `session_max` | duration | `"7d"` | The longest a sign-in session lasts, counted from the sign-in. Between 5 minutes and 30 days. A session also ends after 12 hours without use, as before. |
| `token_max_lifetime` | duration | `"365d"` | The longest a token created from now on may live, at least one day. A token asked for with a later expiry is refused with `request.invalid`; a default expiry, and the tokens of `openseat login`, are cut to it. Tokens that exist already keep their expiry. |
| `groups_may_hold_admin` | boolean | `false` | Whether a group may hold the server role `admin`. A group's members are set by its provider at each sign-in, so this hands the Hub's highest power to whoever controls that group. Every node must have the same value. |

### `[[auth.providers]]`

One table for each sign-in provider. Without any, the Hub has local
accounts only.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `id` | text | required | The provider's fixed name at the Hub: 1 to 32 lower-case letters, digits and `-`, starting with a letter; not `local`. It is part of the redirect address `https://<hub_host>/auth/callback/<id>` and is recorded with every identity. Never reuse it for another provider. |
| `name` | text | required | Shown on the sign-in page. 1 to 100 characters. |
| `type` | text | required | `"oidc"`, `"oauth2"`, `"saml"` for a SAML identity provider, or `"pam"` for the accounts of the Hub's own host (see below). |
| `issuer` | URL | required for `oidc` | The issuer. The Hub reads `<issuer>/.well-known/openid-configuration`; the issuer named there must be this value exactly. Not used by `oauth2`. |
| `authorize_url`, `token_url`, `userinfo_url` | URL | required for `oauth2` | The three addresses of a service without OIDC. Not used by `oidc`. |
| `client_id` | text | required for `oidc` and `oauth2`; not for `saml` or `pam` | The client id registered at the provider. |
| `client_secret_file` | path | required for `oidc` and `oauth2`; not for `saml` or `pam` | A file with the client secret. Absolute. It must belong to the Hub's user or to root, must not be readable by its group or by others, and holds at most 4096 bytes. |
| `scopes` | list of text | `["openid", "profile", "email"]` | The scopes asked for. Must include `openid` for `oidc`. |
| `subject_claim` | text | `"sub"`; required for `oauth2` | The claim that identifies a user for good. Names of values that can change (`email`, `login`, `name`, `preferred_username` and the like) are refused. |
| `username_claim` | text | `"preferred_username"` | The claim a created account's user name is made from. |
| `email_claim` | text | `"email"` | The claim with the email address. It is stored with a created account and never used to find an account. |
| `groups_claim` | text | `"groups"` | The claim with the list of the user's groups at the provider. |
| `create_accounts` | text or list | `"never"` | `"never"`, `"always"` (not with `oauth2`), or a list of provider groups whose members get an account at their first sign-in. |
| `default_role` | text | `"viewer"` | The name of the server role a created account gets: any server role but `admin`, such as `"publisher"` or a role made with `openseat admin roles`. A name that is no server role makes the account a `viewer`, and `openseat-hub check` reports it. A role named here is neither renamed nor deleted (`role.in_use`). |
| `group_map` | table | empty | Provider group = Hub group. A Hub group may be named by one provider only. Who links an identity of the provider to an account must be able to give what each of these groups gives; see [sign-in.md](./sign-in.md#linking-needs-what-the-groups-give). |
| `fresh_sign_in` | boolean | `false` | `oidc` and `saml` only. Whether the account pages may send a person to this provider to prove who they are again, to make a token (see [account-pages.md](./account-pages.md)). Turn it on only after you tested that the provider signs a person in again when asked (`prompt=login` and `max_age=0`, or `ForceAuthn`) and reports when. Off, an account that signs in only here makes tokens with the command line. Local accounts and `pam` accounts always prove it with their password. |

Addresses must be `https`, without a fragment; `http` is accepted for a
loopback address only, and an `oidc` issuer may publish such addresses only
if it is one itself. Claims are read from the top level of the ID token
(`oidc`) or of the user-info answer (`oauth2`).

A provider whose secret cannot be read, whose issuer differs from the one
recorded for its id (for `oauth2`: whose `token_url` or `userinfo_url`
differs), or whose `group_map` names a Hub group of another
source is not used: the Hub starts without it and logs a warning.
`openseat-hub check` reports each provider.

#### A provider of type `saml`

A SAML identity provider (see [sign-in.md](./sign-in.md#saml)). It takes
`id`, `name`, `create_accounts`, `default_role` and `group_map` as above,
and these keys of its own; the keys of `oidc` and `oauth2` are refused.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `idp_metadata_file` | path | required | The provider's metadata, read at start. It and its directory must belong to root or to the Hub's user and be writable by nobody else. A symbolic link is refused. |
| `subject` | text | `"name_id"` | Where the user's fixed identifier is: `"name_id"`, which must then be persistent, or the name of an attribute that never changes. |
| `username_attribute` | text | none: the subject | The attribute a created account's user name is made from. |
| `email_attribute`, `display_name_attribute`, `groups_attribute` | text | none | Attribute names. |
| `trust_email` | boolean | `false` | Whether the e-mail attribute counts as verified, so that the Hub sends mail to it. |
| `fresh_sign_in` | boolean | `false` | As for `oidc` above. |

The Hub must be served over HTTPS (`tls_cert`, or a proxy that ends TLS
with `allow_insecure_cookies = false`); otherwise the configuration is
refused. Register the Hub at the provider with the metadata it serves at
`https://<hub_host>/auth/saml/<id>/metadata`, which is also its entity id;
the assertion consumer address is `https://<hub_host>/auth/saml/<id>/acs`.
Both change with `hub_host`. `openseat-hub check` prints them.

```toml
[[auth.providers]]
id = "corp"
name = "Corporate sign-in"
type = "saml"
idp_metadata_file = "/etc/openseat/saml/corp-idp.xml"
subject = "http://schemas.microsoft.com/identity/claims/objectidentifier"
username_attribute = "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/name"
email_attribute = "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/emailaddress"
groups_attribute = "http://schemas.microsoft.com/ws/2008/06/identity/claims/groups"
trust_email = true
create_accounts = "always"

[auth.providers.group_map]
"4f1c0000-0000-0000-0000-000000000001" = "analysts"
```

*   **The metadata file** must describe exactly one identity provider,
    with a signing certificate and a single sign-on address with the
    HTTP-Redirect binding. It is read at start: a change takes effect at
    the next restart. A `validUntil` that has passed puts the provider
    out of use, also while the Hub runs.
*   **`subject`** must never change and never pass to another person.
    `check` warns when it names an attribute whose name ends in
    `emailaddress`, `email`, `mail`, `name`, `upn`, `givenname`, `surname`
    or `displayname`, or is `uid`. Attribute names are compared exactly,
    as the provider sends them (`Name`, not `FriendlyName`).
*   **Attributes** are read only from the signed assertion. The subject and
    the user name must have one value; of the e-mail and display name,
    a value is taken only when there is exactly one. Every value of the
    groups attribute counts, also when the provider sends one attribute per
    group. More than 1,000 groups is a refusal.
*   **The provider's entity id** is recorded at the first sign-in, as the
    issuer of an OIDC provider is. Another one under the same `id` puts
    the provider out of use.

Set-up guides for Keycloak, and notes for Entra ID and Okta, are in
[sign-in.md](./sign-in.md#saml).

#### A provider of type `pam`

The accounts of the Hub's host, checked by the separate root program
`openseat-pam` (see [sign-in.md](./sign-in.md#host-accounts) and
[install.md](./install.md#host-accounts)). It takes `id`, `name`,
`create_accounts`, `default_role` and `group_map` as above, and two keys of
its own; every other key is refused.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `socket` | path | `"/run/openseat-pam/pam.sock"` | The program's socket. Absolute. |
| `failure_budget` | number | `200` | Failed sign-ins in an hour, for all names together, before attempts from browsers not known to the account are slowed down: 5 at once, then one every 10 seconds. Successes are not counted. 1 to 100000. |

At most one provider of type `pam` is allowed. Host passwords are never
sent in clear: the Hub refuses the provider unless it serves HTTPS (`tls_cert`,
or a proxy in front with `allow_insecure_cookies = false`), or its
`hub_host` is a loopback name. Its groups are the host's Unix groups. The
recorded issuer is `pam:<machine id>`, from `/etc/machine-id`: a database
moved to another host finds the provider unusable.

The program has its own configuration, `/etc/openseat/pam.toml` (root,
mode 0644). Its keys are listed in [install.md](./install.md#host-accounts):
among them `allowed_groups`, the PAM `service`, and `allow_admin_accounts`
(default false), without which accounts in the groups `sudo`, `wheel`,
`adm`, `admin` and `root` are refused.

## `[dispatch]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `crash_threshold` | integer | `3` | This many crashes within `crash_window` put a space into the state `crash_loop`. |
| `crash_window` | duration | `"5m"` | The window for `crash_threshold`. |

## `[content_types]`

The directory of the operator's content types, and the limits for
evaluating a content type's definition.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `dir` | path | `"/etc/openseat/content-types"` | The directory of the operator's definitions, one `<name>.star` file per type. An absolute path without links. The directory, every directory above it and its files must belong to root or to the Hub's user and be writable by nobody else. A directory that does not exist means no operator types. Read at start and by `openseat content-types reload`. See [content-type-authoring.md](./content-type-authoring.md). |
| `check_without_limits` | boolean | `false` | Whether `openseat content-types check` may evaluate a definition where the Hub cannot limit the memory and processor time of the process that does it. The packaged service can limit them, and the key changes nothing there. |
| `eval_timeout` | duration | `"2s"` | The longest one evaluation may take. Beyond it: `plan.script_limit`. |
| `eval_memory` | size | `"64MiB"` | The most memory one evaluation may use. |
| `max_file` | size | `"1MiB"` | The largest file of a bundle a definition may read. |

A definition that is new to the Hub (the text of `openseat content-types
check`, and each new or changed file of `dir`) is evaluated in a process of
its own with these limits. That process may have 256 MiB of address space
plus twice `eval_memory`, and is ended after four times `eval_timeout` plus
five seconds, whatever it does.

## `[integrations]`

The Hub's calls to external services. See [integrations.md](./integrations.md).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `allow_private_hosts` | list of host names | `[]` | Hosts of external services that may be, or resolve to, loopback, link-local or private addresses, such as a GitLab server on an internal network. Any other such address is refused, at creation and at every call. |
| `ca_file` | path | unset | Certificate authorities, in one PEM file, trusted for calls to external services besides the system's. Read at start. They are trusted for every call to every service, not only for the hosts in `allow_private_hosts`. |
| `download_hosts.github` | list of host names | `["codeload.github.com"]` | Where GitHub's archive answer may redirect a download. |
| `download_hosts.gitlab` | list of host names | `[]` | Where a GitLab server's archive answer may redirect a download, besides the server's own host. |

The Hub socket ([hub-socket.md](./hub-socket.md)) has no key of its own:
each unit's socket lives under the `run_dir` of the helper, in
`/run/openseat/h/`, and its limits (a body of 16 KiB, 10 requests a second
with bursts of 20 per socket, five times that per space) are fixed.

`[integrations.testing]`, with `github_url` and `github_api_url`, replaces
GitHub's addresses for the Hub's own tests. It is not for production, and
`openseat-hub check` warns when it is set.

## `[notifications]`

The signed message the Hub posts to the address a space's owner sets, when a
run or a deployment ends. See [notifications.md](./notifications.md).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `enabled` | boolean | `false` | Whether notifications may be set and are sent. With `false`, setting one is refused with `notify.disabled`, nothing is written to the outbox and nothing is sent; settings that exist are kept and work again when it is `true`. |
| `allow_hosts` | list of host names | `[]` | When not empty, the only hosts a notification may be set to, matched exactly. Empty: any public host. |
| `allow_private_hosts` | list of host names | `[]` | Hosts that a notification may reach although they are, or resolve to, loopback, link-local or private addresses. A list of its own: `integrations.allow_private_hosts` does not count for notifications, because any space's owner chooses the address of a notification and only who holds `server.integrations.manage` chooses an integration's. |

A node of a cluster whose `notifications.enabled`, `notifications.allow_hosts`
or `notifications.allow_private_hosts` differs from the cluster's stays
`joining` with `node.mismatch` naming the key.

## `[sources]`

Following a branch of a space's Git source
([deploy-from-git.md](./deploy-from-git.md#following-a-branch)).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `follow` | boolean | `true` | Whether spaces may follow their source. With `false`, turning following on is refused with `source.follow_disabled`, and nothing is polled or stopped; sources that were followed stay so until it is `true` again. |
| `poll_interval` | duration | `"5m"` | How often each followed source is polled. Less than `"1m"` is refused at start. |
| `follow_max_idle` | duration | `"90d"` | Following stops (`owner_inactive`) when the person who turned it on has not signed in, in person, for longer than this. |

## `[storage]`

Where the volumes of galaxies are kept. The table is optional. See
[Volumes](./galaxies.md#volumes).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `volumes_dir` | path | `volumes` in `server.data_dir` | The directory of every volume. A file system of its own is best, so that a full volume does not stop the Hub. It must not contain `..`, must not be or hold `server.data_dir`, `server.keys_dir` or `server.state_dir`, and must not lie in `server.keys_dir` or, unless that holds `server.data_dir`, in `server.state_dir`. Inside `server.data_dir` it can only be `volumes` or a directory below that. The paths are compared after `..` in the other keys is resolved in the text. The helper follows no link on the way to it: name the directory itself. A `podman` backend has volumes only when this is a directory outside `server.data_dir`, see [podman.md](./podman.md#volumes). |
| `measured_quotas` | boolean | `false` | Whether a volume may be made whose quota is only measured. Such a quota does not stop a program that writes, so the volume can fill its disk. |
| `project_ids` | two integers | absent | The first and the last project id the helper may give to volumes. Quotas that the file system enforces need it, and the package `quota`. An ext4 file system needs the feature `project` (`tune2fs -O project,quota`, unmounted) and the mount option `prjquota`; XFS needs `prjquota` when it is mounted, a remount does not turn it on. The first must not be higher than the last, and the range must not include 0 or 4294967295. No other project on the file system of `volumes_dir` may use an id of the range: the helper sets and removes the limits of these ids. |

Only `volumes_dir` itself may be a mount. A quota is refused for a volume of a
`podman` backend when `podman`, or the backend's directory in it, is a mount of
its own.

## `[galaxies]`

[Galaxies](./galaxies.md): groups of spaces with members and volumes of their
own. The table is optional.
`max`, `reserved_names` and the default bounds count when a galaxy is made. In a
cluster every node needs the same values, as for `[storage]`
([cluster.md](./cluster.md#nodes-must-be-alike)).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `enabled` | boolean | `true` | Whether this Hub has galaxies. With `false` everything about them is refused with `galaxy.turned_off`, and a Hub that still has a galaxy does not start: see [galaxies.md](./galaxies.md#turning-galaxies-off). |
| `max` | integer | `1000` | The most galaxies on this Hub. |
| `reserved_names` | list of names | `[]` | Names no galaxy may take, besides the Hub's own reserved names. Each is a name that a galaxy could have: 3 to 40 lower-case letters, digits and single hyphens, starting with a letter and not ending with a hyphen. Any other is refused at start. |
| `volume_scan_interval` | duration | `"10m"` | How often a volume with a measured quota is counted. Less than `"1m"` is refused at start. |
| `volume_hold` | duration | `"24h"` | How long a deleted volume can be restored. |

`[galaxies.default_bounds]` holds the bounds a new galaxy starts with:

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `max_spaces` | integer | `100` | The most spaces of the galaxy. |
| `max_volumes` | integer | `10` | The most volumes of the galaxy. More than 100 is refused at start. |
| `volume_quota` | size | `"0B"` | The most that the quotas of the galaxy's volumes may add up to. With `"0B"` an administrator decides for each galaxy that it may have storage. |

## `[email]`

The mail server, for mail about runs. Without `host`, mail is off. See
[mail.md](./mail.md).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `host` | host name or IP address | unset | The SMTP server. |
| `port` | integer | 465 with `tls`, 587 with `starttls`, 25 with `none` | Its port. |
| `encryption` | `"tls"`, `"starttls"` or `"none"` | `"starttls"` | TLS from the first byte; STARTTLS, required; or plain text, accepted only for a loopback host. The certificate and its name are always checked. |
| `ca_file` | absolute path | unset | Certificates, in one PEM file, trusted for the server instead of the system's. Read at start. |
| `username` | text | unset | The user to sign in as. Needs `password_file`. |
| `password_file` | absolute path | unset | A file that holds the password on one line, readable by its owner alone (the Hub's user or root). Read at start; never logged. Needs `username`. |
| `from` | address, or `Name <address>` | required with `host` | The sender. |
| `allowed_domains` | list of domains | `[]` | Domains, in lower case, to which mail may go at addresses a space lists. A subdomain is not included. |
| `verified_addresses_only` | boolean | `false` | Whether users are mailed only at addresses their sign-in provider said it verified, or an administrator set. |

A setting that cannot be used (a missing password file, a certificate file
that holds no certificate) means no mail is sent; the Hub starts all the
same and `openseat-hub check` reports it as a problem.

By default a user is mailed at the address of their account, whoever
stated it. An address is verified when the sign-in provider sent
`email_verified: true` with it when the account was made, or when an
administrator set it. Set `verified_addresses_only = true` when the
provider lets people state their own address: an address nobody checked
may be someone else's, and a publisher could point the Hub's mail at it.
Some providers never send that claim (many plain OAuth 2.0 services, and
OIDC providers configured not to); with the rule on, their users get no
mail. `openseat-hub check` says how many enabled accounts have an address
that is not verified.

## `[retention]`

The Hub cleans up once an hour.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `env_unused` | duration | `"30d"` | How long an environment that no version uses is kept. |
| `logs` | duration | `"14d"` | How long log files are kept. |
| `events` | duration | `"90d"` | How long events are kept. |

How many versions of a space are kept is a space setting,
`[retention] versions_kept`. So are the run records and outputs of a job,
`runs_kept` and `outputs_kept`. The log of a run is removed with its record,
or after `logs`, whichever comes first.

## `[extensions.connect]`

The Posit Connect extension: Connect's own clients (RStudio and the
`rsconnect` package, Positron and VS Code with Posit Publisher, and
`rsconnect-python`) register this Hub as a Connect server. The guide is
[from-connect.md](./from-connect.md#publishing-with-connects-clients).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | Serve Connect's API under `/__api__` on the Hub's host, and let users create tokens for Connect's clients. Off: nothing is served there, and creating such a token is refused with `409 connect.disabled`; tokens made before stop working until it is on again. |

The extension acts only through the Hub's own API, with the caller's
token, and only on a fixed list of its routes. `openseat-hub check`
prints whether it is on.

The extension is optional and off by default. It can also be compiled
out: a Hub built without the Cargo feature `connect` (`cargo build -p
openseat-hub --no-default-features`) has no Connect routes and no
converter of Connect bundles, and refuses to start, as `openseat-hub
check` reports, when `enabled = true`. The packages of a release are
built with it.

Whatever this setting, the proxy removes from a request to a space every
`Authorization` header that holds, or looks like, a token of the Hub or a
token for Connect's clients. A space whose application uses
`Authorization` itself has two ways out, which need no setting here: its
callers send their Hub token in `X-OpenSeat-Auth`, or the space sets
`[session] pass_authorization` in its project file
([content-types.md](./content-types.md#calling-a-space-with-a-token)).

## `[telemetry]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `otlp_endpoint` | URL | unset | An OTLP collector, for example `"http://localhost:4317"`. Unset means nothing is exported. The Hub always logs to standard error. |

## `[[backends]]`

How content is run. Without this table there is one backend named `default`
of kind `systemd`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | text | none, required | Lower-case letters, digits and single `-`, starting with a letter and ending with a letter or a digit, at most 63 characters, unique. |
| `kind` | `"systemd"`, `"podman"`, `"kubernetes"` or `"process"` | none, required | See below. At most one entry may be of kind `systemd`, and at most one of kind `podman`. |
| `default` | true or false | `false` | The backend of a space that names none. Exactly one entry must have `default = true`, also when there is only one entry. |
| `require` | list of protections | `[isolation] require` for `systemd`; `fs_isolation`, `peer_isolation`, `network_policy` and `survives_hub_restart` for `kubernetes`; none otherwise | The protections this backend must report, in place of `[isolation] require`. A `systemd` entry may not have it when `[isolation] require` is written too: keep one of the two. In effect from this release. |
| `publishers` | list of group names | empty: everyone who may deploy | The Hub groups whose members may deploy to it. The default backend takes none. A deployment by anyone else, also a later deployment, a rollback or a followed deployment, fails with `403` `backend.not_allowed`. For a deployment by a rebuild, the space's owner is checked. |
| `max_instances`, `max_memory` | integer, size | unset | The capacity of a kind that counts its own. Refused for `systemd`, `podman` and `process`, which count in `[limits]`; required for `kubernetes`, whose quota is the operator's. `max_instances` is at least 1 and `max_memory` more than 0. |
| `podman` | table | the defaults below | Only on an entry of kind `podman`. See [`[backends.podman]`](#backendspodman). |
| `namespace`, `volume_claim`, `agent_image`, `architecture`, `space_uids`, `build_uids`, `image_pull_secrets`, `pod_template_file`, `start_timeout_floor`, `apparmor_profile`, `agent_cpu_limit`, `api_server`, `api_ca_file`, `api_token_file`, `api_kubeconfig`, `api_context`, `agent_route`, `relay_address`, `relay_connect_timeout`, `name_service`, `epoch_floor` | see below | see below | Only on an entry of kind `kubernetes`. See [the keys of a `kubernetes` entry](#the-keys-of-a-kubernetes-entry). |

```toml
[[backends]]
name = "testing"
kind = "process"
default = true
```

Kinds:

*   `systemd`: the root helper starts each instance as a transient systemd
    unit. Written, and never run under systemd. See
    [install.md](./install.md#read-this-first).
*   `process`: the testing backend. Instances are plain processes of the
    Hub's own user, with no sandbox: there is no bubblewrap or other
    confinement around them. For testing only. It provides none of the
    six protections. A `process` backend must be the only backend. Its
    runtime directory is `<data_dir>/run`, not `/run/openseat`. A space on
    it cannot be made `public`. The Hub warns at every start, in
    `openseat-hub check`, and in every deployment log.
*   `podman`: each instance runs in a rootless Podman container, in an
    image the operator configures in `[[images]]`. This release reads and
    checks the configuration of the kind, and `openseat-hub containers
    setup --print` takes its socket and runtime user from it; a Hub with a
    `podman` entry does not start yet, as the kind itself comes in a later
    release of stage 4.3.
*   `kubernetes`: each instance runs in a pod of a Kubernetes cluster
    (stage 6), and so does each run of a script or a document. A Hub
    with a `kubernetes` entry starts inside the cluster only. The Helm chart that installs the Hub and
    the cluster's rules, and what the kind does so far, are described in
    [kubernetes.md](./kubernetes.md).

### The keys of a `kubernetes` entry

The keys sit in the entry itself, as the example shows. A key that is not
listed as optional is required, and any of them on an entry of another kind
is refused.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `namespace` | text | required | The namespace content pods run in. Not the Hub's own. A name the cluster accepts (lower-case letters, digits, `-` and `.`). |
| `volume_claim` | text | required | The claim, in that namespace, of the shared volume. |
| `agent_image` | text | required | The image of the agent and the launcher, by digest: `...@sha256:` and 64 hexadecimal digits. |
| `architecture` | `"amd64"` or `"arm64"` | required | The node architecture of every pod. |
| `space_uids` | two numbers, first and last | `[100000, 165535]` | The user ids of spaces. The same on every `kubernetes` entry of the Hub. |
| `build_uids` | two numbers, first and last | `[170000, 170999]` | The user ids of builds, one for each running build: `[builds] concurrent` may not exceed their number, and they may not overlap `space_uids`. |
| `image_pull_secrets` | list of text | none | Names of pull secrets in the content namespace. |
| `pod_template_file` | absolute path | none | A base pod definition, written as JSON (which a YAML reader also reads), at most 64 KiB: one object. Its labels, annotations, priority class, runtime class, node selection and tolerations are taken; everything the Hub sets itself wins. A file that cannot be read, is larger or is not one JSON object stops the start. |
| `start_timeout_floor` | duration | `"3m"` | The least `startup_timeout` of a space on this backend. |
| `apparmor_profile` | text | `"openseat-content-1"` | The AppArmor profile of content pods: the name of a `Localhost` profile, or `runtime-default` (stage 6, C49). |
| `agent_cpu_limit` | Kubernetes quantity | none | A CPU limit for the agent's container, at least one CPU: `"1"`, `"2"`, `"1500m"` (C50). |
| `max_instances`, `max_memory` | integer, size | required | The most instances (builds and runs among them) and the most memory, as the sum of the pods' limits, this backend may have at once. |
| `api_server` | text | none | **A Hub outside the cluster** (in progress, stage 6, §10): the API's address, `https://<host>:<port>` (a name or an address, of version 6 in brackets; port 443 if none is given; no path). Set: the Hub runs on an ordinary host and reaches the API by the two files below; unset: the Hub runs in the cluster and reaches the API as its pod does. Set (or `api_kubeconfig`) on every `kubernetes` entry of the Hub or on none. With either the Hub serves `kubernetes` entries only: an entry of another kind is refused at the start. A Hub that serves a `kubernetes` entry, outside or inside, takes `hub.lock` at the root of the shared volume and ends if it loses it; outside, the shared volume must be mounted as [kubernetes.md](kubernetes.md#the-hubs-own-mount-of-the-shared-volume) says. |
| `epoch_floor` | ConfigMap name | none; required of a Hub outside (`api_server`) on PostgreSQL | The ConfigMap of the content namespace that holds the epoch floor of the fence at the API (6.4-J). The chart makes it with `epochFence.enabled`. See [several Hubs outside](kubernetes.md#several-hubs-outside-the-cluster-the-fence-at-the-api). |
| `api_ca_file` | file name | required with `api_server` | The authority that signed the API's certificate, under `server.keys_dir` (named relative to it, without `..`). The host in `api_server` must be in the API's certificate. Refused without `api_server`. |
| `api_token_file` | file name | required with `api_server` | A bearer token of the chart's account for a Hub outside, under `server.keys_dir`. It is read again at each request, so a token renamed into place is used from the next request. At each read the file must be a plain file of the Hub's user of mode 0600 or narrower; otherwise nothing is sent (`backend.runtime_unavailable`, naming the file), and at the start the Hub refuses. Refused without `api_server`. |
| `api_kubeconfig` | file name | none | **A Hub outside the cluster by a kubeconfig** (stage 6, C98), in place of the three keys above, which are refused beside it: a kubeconfig under `server.keys_dir` (named relative to it, without `..`). It is judged at each request as `api_token_file` is (a plain file of the Hub's user, mode 0600 or narrower, no symbolic link) and read again when it changes. Its context's server, authority (required), `tls-server-name` and credential are used: a token, a `tokenFile`, a client certificate, or an `exec` credential plug-in. What is refused, and how a plug-in runs, is in [the Kubernetes guide](./kubernetes.md#by-a-kubeconfig). At the start a file the Hub would not use refuses the start. |
| `api_context` | text | the file's `current-context` | With `api_kubeconfig`: the context to use. Refused without it. |
| `agent_route` | `"direct"` or `"relay"` | `"relay"` for a Hub outside | **A Hub outside the cluster** (C85, C87): how it reaches the agents. `relay` (the default; it needs `relay_address`, and an entry that names neither is refused at the load, with a message that says the default is now the relay and that `agent_route = "direct"` keeps the earlier way): it connects to the chart's relay at `relay_address` and asks it to open the pod's address ([the relay](./kubernetes.md#the-relay)). `direct`: it dials the pod's address, which its network routes. Refused without `api_server` or `api_kubeconfig`. |
| `relay_address` | `IP:port` | required with the relay (the default of a Hub outside) | The relay's Service as the Hub's host reaches it: an address and a port, never a name. Refused with `agent_route = "direct"` and for a Hub inside. |
| `relay_connect_timeout` | duration | `10s` | How long the Hub waits for the relay's answer to a request to open. Above 0, at most `120s`. Refused with `agent_route = "direct"`. |
| `name_service` | IP address | none | **A Hub outside the cluster** (stage 6, piece 6.4-G): the address of the cluster's name service **as the pods use it**, the first `nameserver` of a pod's `resolv.conf` (`kubectl -n kube-system get service kube-dns`, or the node-local cache's link-local address where the cluster has one); port 53. A Hub inside reads its own pod's `resolv.conf`; a Hub outside has the host's, which is not the pods' (a host's local resolver is on its own loopback, which no pod reaches), and the probes' control for every network attempt (a pod with the network connects to the name service) then fails, which leaves `network_policy` and `peer_isolation` pending and refuses every deployment. Without it `check` says so as a problem. Not the unspecified, loopback, broadcast or multicast address, and no IPv4-mapped one. Refused on an entry of a Hub inside. |

```toml
[[backends]]
name = "k8s"
kind = "kubernetes"
default = true
namespace = "openseat-content"
volume_claim = "openseat-data"
agent_image = "registry.example.com/openseat/agent@sha256:0000000000000000000000000000000000000000000000000000000000000000"
architecture = "amd64"
max_instances = 200
max_memory = "512GiB"
# Only for a Hub outside the cluster (in progress):
# api_server = "https://192.0.2.20:6443"
# api_ca_file = "kubernetes-ca.crt"
# api_token_file = "kubernetes-token"
# or, in place of the three keys above:
# api_kubeconfig = "kubeconfig"
# api_context = "openseat-hub"
# the way to the agents: by the chart's relay (the default of a Hub outside,
# which needs its address), or "direct" to the pods' own addresses
# relay_address = "192.0.2.30:30444"
# agent_route = "direct"           # in place of the relay_address line
# and, for either way: the cluster's name service as the pods use it
# name_service = "10.43.0.10"
```

### `[backends.podman]`

How the Hub reaches the runtime of the `podman` backend, and the
container-side ids its containers run under. Every key is optional.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `socket` | absolute path | `"/run/openseat-podman/podman.sock"` | The socket of Podman's API. The set-up gives its directory, directly under `/run` and named `openseat-…`, to the runtime user. A plain path: no `.` or `..`, no other directory of the system or of the Hub, so rootful Podman's `/run/podman/podman.sock` is refused. |
| `runtime_user` | user name | `"openseat-runtime"` | The user that runs Podman and serves the socket: lower-case letters, digits, `-` and `_`, starting with a letter or `_`, at most 32 characters. Not `root`, not the Hub's own user `openseat` and not `nobody`. |
| `space_uids` | two integers | `[10000, 60000]` | The container-side ids of spaces, first and last, both included. Each space gets the lowest free one the first time anything is prepared for it, and keeps it. When the space is deleted its id is being released: it is given to no other space until everything the id owns has been removed from the host, and only then is it free again. |
| `build_uids` | two integers | `[9000, 9999]` | The container-side ids of running builds, first and last. |
| `volume_gids` | two integers | `[61000, 61999]` | The container-side group ids of the volumes of galaxies, first and last: each volume has one of its own. It must meet neither `space_uids` nor `build_uids`, nor the two ids the Hub's probe containers run as: the highest two next to each other that are in neither of those ranges and below 65534, so 65532 and 65533 with the defaults. When the key is absent and the default meets one of them, the Hub starts and this backend has no volumes until you set it. Volumes here also need `storage.volumes_dir` outside `server.data_dir` and version 2 of the set-up, see [podman.md](./podman.md#volumes). |
| `api_timeout` | duration | `"10s"` | The time limit of one call of Podman's API: from 1 second to 10 minutes. |
| `accept_version` | text | unset | A Podman version outside 4.9.x to run on anyway, exactly as `podman version` writes it. |

The three ranges must lie within 1,000 to 65,535, must not hold 65,534
(`nobody` in most images; images give the ids below 1,000 to their own
system users), and must not overlap. The configuration applies the
set-up's own rules when the file is read, by the same functions: the
`socket` and `runtime_user` above, an accepted version as Podman writes
it, and the Hub's directories (`server.data_dir`, `server.keys_dir` and
its run directory) apart from the kind's (`/var/lib/openseat-podman`,
`/run/openseat-ctr`, the socket's directory and the runtime user's home
`/var/lib/openseat-runtime`). A range may be widened at any time, and the set-up need not
be run again for it. Do not narrow or move `volume_gids` once volumes
exist: a volume whose group is outside the range is not one the Hub
takes. `space_uids` and `build_uids` may not be changed so that an id the store holds
falls outside `space_uids` or inside `build_uids`, also an id being
released: the Hub then refuses to start the backend and names each space,
and `openseat-hub check` says the same where it can read the data
directory's database. The set-up
sizes the kind's runtime directories for at most 50,001 space ids and
1,000 build ids, so a larger range is refused. The build range must hold
at least `[builds] concurrent` ids.

The containers of the entry must fit in one list of Podman's answer, which
the Hub reads whole: at most 936 containers. The Hub counts

    2 × (limits.host_instances + limits.concurrent_runs + builds.concurrent) + 32

each instance, run and build once, as many again for what a failed
clean-up may leave until housekeeping removes it, and 32 for the kind's
maintenance, probe and self-test containers. Every container the kind
makes counts under one of these terms: the old and the new instance of a
replacement are two instances (`limits.host_instances`), a document
rendered at deployment is a run (`limits.concurrent_runs`), and a
resolution or a lock takes a build's turn (`builds.concurrent`). Of those 32, at most 8 are
maintenance containers that could not be removed: while 8 are left, no
new maintenance starts until housekeeping removes them. The other 24 are
for maintenance under way, probes and self-tests at once; the checks of
images at a start run one at a time, so that they take one of these
places whatever the number of `[[images]]`. With the defaults that is
2 × (200 + 4 + 2) + 32 = 444. A configuration whose count is above 936 is
refused at start, with each term in the message; lower
`limits.host_instances` first.

## `[[images]]`

The images that content of the `podman` backend runs in. A Hub with a
`podman` entry needs at least one, and may have at most 16: at each start
the kind resolves every reference and examines each new image id, and
sixteen keep that walk and the administrators' list of images short. The Hub never pulls or removes an
image: load or pull it yourself, as the runtime user.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | text | none, required | How a project file names it: lower-case letters, digits and single `-`, at most 63 characters, unique. |
| `reference` | text | none, required | How Podman finds it, in one of three forms: a name with a tag (`localhost/openseat-base:1`, `registry.example.com:5000/team/python:3.12`), a name with a digest (`…@sha256:` and 64 hexadecimal digits), or an image id (64 hexadecimal digits, with or without `sha256:`). A name is an optional registry (a host name with a `.` or a port, or `localhost`) and lower-case path components; a name without a tag, a URL, and a user name or password in the reference are refused. |
| `python`, `r` | lists of `{ version, path }` | empty | The interpreters inside the image, as in `[[interpreters.python]]`. A path is absolute. |
| `tools` | table of paths | empty | The tools inside the image, by name: the directory that holds each tool's program, an absolute path. |
| `r_platform` | text | unset | `repositories.r_platform` for this image. |

```toml
[[backends]]
name = "containers"
kind = "podman"

[[images]]
name = "default"
reference = "localhost/openseat-base:1"
python = [{ version = "3.12", path = "/usr/bin/python3.12" }]
```

A Hub whose only backend of a real kind is `podman` needs no
`[[interpreters.python]]` or `[[interpreters.r]]` of its own host.

### Which backend a space is on

A space chooses its backend at its first deployment: the one its project
file names in `[backend] name` (see
[project-file.md](./project-file.md#backend)), or the default one. The
choice is recorded before anything is built, and it does not change
afterwards. A later deployment whose project file names another backend
fails with `409` `backend.mismatch`; a space is moved with
`openseat admin rebuild <space> --to-backend <name>` once a kind supports
moves. A first deployment fails, and the space stays on no backend, when
the name is not configured (`400` `backend.unknown`), when the backend is
closed (`409` `backend.closed`), when it is stopped (`503`
`backend.stopped`), or when `publishers` does not admit the user (`403`
`backend.not_allowed`). Nothing ever falls through to another backend.
The name of a space's backend, and of the backend each version was built
on, is shown to everyone who may see the space, in `openseat status` and
`openseat versions`: do not put anything secret in a backend's name.

### Backend states

Each backend is `open`, `closed` or `stopped`. The database keeps the
state, with who changed it last; a restart keeps it. An administrator
changes it with `openseat admin backends open|close|stop <name>`. Each
change is recorded as the event `backend.state_changed`.

| State | New spaces | Its spaces |
| --- | --- | --- |
| `open` | Yes | Run, and deploy as usual. |
| `closed` | No: a first deployment fails with `backend.closed` | Go on: instances serve, runs run, redeployments, rollbacks and rebuilds work. |
| `stopped` | No | Its instances, runs and builds under way are stopped; a build is not waited for. Its spaces answer `503` `backend.stopped` on the Hub's error page, and deployments, runs and rebuilds of them fail with `backend.stopped`. `open` starts them again. |

A Hub that starts while a backend is `stopped` cancels the runs it finds
still going on it. When the database refuses to record such a cancel, the
Hub starts all the same, tries the cancel again about once a second until
it is recorded, and lists the run under `warnings` in `openseat admin
status` meanwhile, with how often it tried and why the last try failed.

The default backend cannot be closed (`409` `backend.is_default`): move
`default = true` to another entry first. It can be stopped. A new space
without `[backend]` then fails with `backend.stopped`.

If `default = true` is moved onto a backend that the database records as
`closed`, the Hub refuses to start and names the two ways out: move
`default = true` back, or open the backend with
`openseat-hub backend open <name>` while the Hub is stopped, as
`init-admin` is run. The command opens the database itself, so it fails
while a Hub runs.

### Removing or renaming a backend

A backend keeps its name: the database records the name with each space,
version and environment. Before you remove an entry, stop or delete the
spaces on it (`openseat admin backends` shows how many there are). The
Hub starts without the entry all the same. It then logs the spaces still
on the missing backend, and `openseat admin backends` shows it as
`missing`. Its spaces are `platform_changed` with the detail
`backend_missing`. A request to them is `503` `backend.missing`. A
deployment fails with `backend.unknown`, and deleting one is `503`
`backend.missing`. Put the entry back, with the same name and kind, to
serve or delete them again. Instances the backend left running are seen
by no other backend: stop its spaces before the entry goes.

Renaming the only entry, for example from `default` to `main`, is the
same as removing it and adding a new one. Every space stays on the old
name and is unavailable, and the instances that ran under the old name
are no longer served: no backend of the new configuration takes them back.
The Hub's log names this case at start. Keep the name the
database records. An entry that reuses a recorded name for another kind
is refused at start.

### What a Hub with the testing backend refuses

Content on the testing backend can do anything the Hub's user can do.
The helper and `openseat-pam` trust that user. So a Hub with a backend of
kind `process` refuses to start, whatever else is set:

*   when it runs with user id 0, real, effective, saved or file-system:
    its content would run as root, or could become root. Run it as an
    unprivileged user that owns its data directory.
*   when it holds any capability in its inheritable, permitted, effective
    or ambient set (the bounding set does not matter): content inherits
    the ambient ones, and the Hub could use the others for it. Start it
    with none: no `AmbientCapabilities=` in its unit, `--cap-drop=ALL` for
    a container. Not even `CAP_NET_BIND_SERVICE` is allowed; listen on a
    port above 1023. The Hub reads the user ids and the sets from
    `/proc/self/status`, and refuses when it cannot read them.
*   when any of these is present: `/run/openseat-helper`, the helper's
    socket `/run/openseat-helper/helper.sock`, `/run/openseat-pam`,
    `openseat-pam`'s socket `/run/openseat-pam/pam.sock`, or the `socket`
    of any provider of type `pam`. Its content could start units as any
    space, or try the host's passwords past the Hub's throttles. On such a
    host use the `systemd` backend.
*   with any provider of type `pam`, even when no socket of
    `openseat-pam` is present: the passwords of the host's accounts would
    pass through a Hub that protects nothing. `safeguards.allow_unprotected`
    does not lift this. Remove the provider, or use the `systemd` backend.
*   beside another backend: this is refused when the configuration is
    read.

"Present" means anything but "not found": a link to nothing counts, and so
does a path that the Hub's user may not examine. Each refusal names its
cause and what to change. No key lifts them. `openseat-hub check` reports
the same refusal as a problem, judged for the user that runs `check`: run
it as the user the Hub runs as, not with `sudo`.

The checks are made at each start. Installing and enabling the helper or
`openseat-pam` later needs root; once either is set up, the Hub's next
start refuses. Removing the package removes `/run/openseat-helper` and
`/run/openseat-pam` again (see
[install.md](./install.md#removing-the-package)). The helper itself also
refuses to serve with a configuration that has a `process` backend,
whatever socket it is given.

## `[safeguards]`

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `allow_unprotected` | true or false | `false` | For a test on this machine only. A Hub with an unprotected backend (see [`safeguards.backend_unprotected`](troubleshooting.md#safeguardsbackend_unprotected)) withholds external tokens and refuses to store secrets, integrations and connections; this key lifts that, so that every publisher gets every external token. It is accepted only with a loopback `server.listen` and `server.hub_host = "localhost"` or another loopback name. It also lifts the refusal to start over stored secrets, integrations and connections and over credential files. Every start logs a warning while it is set. |

On a Hub with a `process` backend, content runs as the Hub's user. The
configuration file and every directory above it must then not be
writable by that user: content could set `allow_unprotected` for the
next start. Make them root's, writable by root alone. `openseat-hub
check`, the start log and the warnings of `openseat admin status` warn
when the Hub's user (the owner of `server.data_dir`, with its primary and
supplementary groups) can change the file, or replace it, a symbolic
link on the way to it, or a directory on the way from the root. The
same warning is given when a backend is found missing
`distinct_identity`. The container image's configuration is root's
already.

What the warning reads is the owner, group and mode of each file and
directory; POSIX ACLs are not read, so a write right given by an ACL is
not seen. Run by root, `check` reads the Hub's user's groups from
`/etc/passwd` and `/etc/group`: groups from NSS (LDAP, sssd), from the
unit (`SupplementaryGroups=`) or of a `DynamicUser=` are not seen, and
`check` says so when the user is not in those files. The start log uses
the running Hub's own groups. A file or directory that cannot be read
is named in the warning, not taken as not writable.

A backend is *unprotected* when its probe or its declarations establish,
for instances or for builds, `distinct_identity` missing or partial, or
`fs_isolation` missing. What `require` says plays no part, and a
protection still pending (a `systemd` host not probed yet) makes nothing
unprotected. The `process` backend is always unprotected. With
`allow_unprotected` set, every publisher gets every external token: any
content can read the database and reach every unit's Hub socket.

## Environment variables of the Hub process

The Hub passes three variables of its own environment to builds when they
are set: `SSL_CERT_FILE`, `UV_NATIVE_TLS` and `UV_SYSTEM_CERTS`. Set them on
the Hub's service at a site whose network inspects TLS.
