# Installing True Open Seat Hub

## Read this first

Nothing has been released: you build from source, or build the package
yourself. The [status](./status.md) says what has been verified and
what has not; [platforms.md](./platforms.md) says on which systems.

*   **The `systemd` backend is the one for real use.** It needs systemd 252
    or later, and the packages `passt` and `libnss-systemd`. `openseat-hub
    check` has the root helper attempt every forbidden action on your host
    and tells you which protections hold there; the Hub refuses deployments
    that need one that does not. "Installing on a server" below is the
    tested path.
*   **The `process` backend, the testing backend, is for testing only.** It
    runs every application, and every package installation, as the Hub's
    own user, with no sandbox (no bubblewrap or other confinement). It gives
    no isolation between applications, and none between an application and
    the Hub. The quick start uses it because it needs no root and no
    systemd. A Hub with it refuses to start as root or with any
    capability, and on a host where the helper or `openseat-pam` is set up
    (their directories or sockets under `/run` exist), since both trust
    the Hub's user. It also refuses any sign-in provider of type `pam`
    ([configuration.md](./configuration.md#what-a-hub-with-the-testing-backend-refuses)).
    Run it as your own unprivileged user, on a machine without the
    package's services. Setting up the helper or `openseat-pam` later needs
    root, and the Hub's next start then refuses.

## Quick start for evaluation

These steps run a Hub with the `process` backend on one Linux machine, and
deploy a small FastAPI application to it. Every command below was run as
written during the writing of this guide.

You need:

*   Linux.
*   Rust. The version is pinned in `rust-toolchain.toml`; `rustup` installs it
    by itself.
*   [uv](https://docs.astral.sh/uv/) on the `PATH`.
*   Python 3.11 or newer as `python3` on the `PATH`.
*   Access to `pypi.org` and `files.pythonhosted.org`.

Use two terminals: one for the Hub, one for the client.

### 1. Build

In the repository:

```bash
cargo build -p openseat-hub -p openseat-cli
```

Put the two binaries on the `PATH` of this terminal:

```bash
export PATH="$PWD/target/debug:$PATH"
```

### 2. Choose a directory

```bash
export EVAL="$HOME/openseat-eval"
```

```bash
mkdir -p "$EVAL/hub" "$EVAL/hello"
```

Keep this path short. Each instance listens on a Unix socket at
`<data_dir>/run/i/<instance id>/s`, which is 21 bytes longer than
`data_dir`, and Linux limits a socket path to 107 bytes. Keep the path of
`data_dir` under 80 bytes. The run for this guide used one of 85 bytes.

### 3. Write the configuration

```bash
cat > "$EVAL/hub/hub.toml" <<EOF
[server]
hub_host = "localhost"
listen = "127.0.0.1:8080"
data_dir = "$EVAL/hub/data"
keys_dir = "$EVAL/hub/keys"
allow_insecure_cookies = true

[content]
mode = "subdomain"
domain = "apps.test"

[tools]
uv = "$(command -v uv)"

[[interpreters.python]]
version = "$(python3 -c 'import platform; print(platform.python_version())')"
path = "$(command -v python3)"

[[backends]]
name = "testing"
kind = "process"
default = true
EOF
```

What the keys do:

*   `hub_host` is the name the Hub answers its API on. A request with any
    other `Host` gets status 421, unless it names a space.
*   `content.domain` is the domain of the spaces. A space named `hello` is
    served at `hello.apps.test`. The domain must differ from `hub_host` and
    must not be a name under it. With `hub_host = "localhost"`, a domain such
    as `apps.localhost` is therefore refused.
*   `allow_insecure_cookies = true` lets the Hub work over plain HTTP. It also
    makes the Hub print `http://` addresses that include the port.
*   The `[[backends]]` entry selects the testing backend. Without it the Hub
    uses the `systemd` backend, which needs the helper.

`apps.test` does not resolve in DNS. This guide reaches the space with a
`Host` header instead. See [Using a browser](#using-a-browser) for names
that resolve.

### 4. Check the configuration

```bash
openseat-hub check --config "$EVAL/hub/hub.toml"
```

The output begins with the warning that content is not isolated. It lists the
interpreter and uv as found, lists each of the six protections as `MISSING`
and `(not required)`, and ends with `result: ready`.

### 5. Create the administrator

```bash
openseat-hub init-admin --config "$EVAL/hub/hub.toml"
```

This prints a one-time password on standard output. It is shown only once and
is valid for 24 hours. Run this command while the Hub is stopped: one process
holds the database at a time.

### 6. Start the Hub

```bash
openseat-hub serve --config "$EVAL/hub/hub.toml"
```

The Hub logs the same warnings, and then
`listening on 127.0.0.1:8080 (plain HTTP), Hub at http://localhost:8080`.
Leave it running.

### 7. Sign in

In the second terminal, in the repository, set the same two variables:

```bash
export PATH="$PWD/target/debug:$PATH"
```

```bash
export EVAL="$HOME/openseat-eval"
```

Sign in:

```bash
openseat login --server http://localhost:8080 --username admin
```

The client asks for the password: give the one-time password. It then asks
for a new password of at least 12 characters, twice. It stores a token in
`~/.config/openseat/config.toml`. The token is valid for 30 days.

The client warns that the address is not `https`. On this machine that is
expected.

In a script, give both passwords on standard input instead, the one-time
password on the first line and the new one on the second:

```bash
printf '%s\n%s\n' "$ONE_TIME_PASSWORD" "$NEW_PASSWORD" | openseat login --server http://localhost:8080 --username admin --password-stdin
```

### 8. Write a small application

```bash
cd "$EVAL/hello"
```

```bash
cat > main.py <<'EOF'
from fastapi import FastAPI

app = FastAPI()


@app.get("/")
def root():
    return {"message": "hello from a space"}
EOF
```

```bash
cat > pyproject.toml <<'EOF'
[project]
name = "hello"
version = "0.1.0"
requires-python = ">=3.11"
dependencies = ["fastapi", "uvicorn"]
EOF
```

A deployment needs a lockfile. Write it:

```bash
uv lock
```

### 9. Write the project file

```bash
openseat init
```

The client sends the list of files to the Hub, which answers that the
`fastapi` content type fits. The client writes `openseat.toml` with the space
name `hello`, taken from the directory's name, and `entrypoint = "main:app"`.

### 10. Deploy

```bash
openseat deploy
```

The client creates the space, uploads the bundle, and prints one line per
phase: `upload`, `plan`, `restore`, `start`, `activate`. During `restore` it
shows the output of uv. It ends with:

```text
Deployed `hello`, version 1.
http://hello.apps.test:8080/
```

### 11. Open the space

The space is private, so a request needs a token. Create one:

```bash
openseat tokens create --label curl --scope read
```

The command prints the token's id, user and expiry, and its value on the
line that begins with `token:`. The value is printed once. Put it in a
variable:

```bash
export TOKEN="<the value that was printed>"
```

Ask the application, naming the space's host in the `Host` header:

```bash
curl -H "Host: hello.apps.test:8080" -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8080/
```

The answer is `{"message":"hello from a space"}`.

Without the token, curl gets status 401 with the code
`auth.invalid_credentials`. A request that asks for HTML, as a browser's
does, is redirected to the Hub's sign-in page instead.

### 12. Look around

```bash
openseat status
```

```bash
openseat logs
```

```bash
openseat events
```

See [cli.md](./cli.md) for every command.

### 13. Clean up

Delete the space while the Hub runs. This stops its instances:

```bash
openseat delete --yes
```

Then stop the Hub with Ctrl-C in its terminal. With the `process` backend, an
instance that is still running when the Hub stops is not stopped: it keeps
running, and the next Hub on the same data directory adopts it. If you
stopped the Hub first, list what is left with the command below, and stop
it with `pkill -f` and the same pattern:

```bash
pgrep -af "$EVAL/hub/data"
```

Remove the files:

```bash
rm -rf "$EVAL"
```

The client's token is in `~/.config/openseat/config.toml`. `openseat logout`
removes it while the Hub runs; otherwise delete the file.

### Using a browser

A browser needs names that resolve. Names under `.localhost` resolve to the
loopback address in current browsers and in curl, without any DNS record.
Use two names that are not under one another:

```toml
[server]
hub_host = "hub.localhost"

[content]
mode = "subdomain"
domain = "apps.localhost"
```

The Hub is then at `http://hub.localhost:8080/` and the space at
`http://hello.apps.localhost:8080/`. Opening the space redirects to the Hub's
sign-in page and back.

The `openseat` client uses the system's resolver, which does not know
`hub.localhost` on every machine. Where `getent hosts hub.localhost` prints
nothing, add this line to `/etc/hosts`:

```text
127.0.0.1 hub.localhost
```

With these names, curl needs no `Host` header:

```bash
curl -H "Authorization: Bearer $TOKEN" http://hello.apps.localhost:8080/
```

This variant was checked with curl only: the Hub answered on
`hub.localhost` and the space on `hello.apps.localhost`. The machine's
resolver did not know `hub.localhost`, so the client was not run against
that name, and the `/etc/hosts` line was not tried.

The sign-in flow itself is tested in a headless Chromium, with other names
(`localhost` for the Hub, `*.apps.test` mapped to the loopback address for
the spaces): `crates/openseat-hub/tests/e2e_browser.rs`.

Without any second name, a development machine can use
[same-origin mode](./configuration.md#same-origin-mode): the space is then at
`http://localhost:8080/s/hello/`. Read its warning first.

### If something fails

*   `openseat-hub: ...: content.domain: must not be a name under
    server.hub_host`: choose a content domain outside the Hub's host name.
*   `cannot reach the server`: the Hub is not running, or the name in
    `--server` does not resolve. If the environment sets `HTTP_PROXY` or
    `HTTPS_PROXY`, make sure `NO_PROXY` covers the Hub's host.
*   The deployment fails in `restore`: the build cannot reach the package
    index, or the lockfile needs a Python that the configuration does not
    list. See [troubleshooting.md](./troubleshooting.md).
*   The deployment fails in `start` with a message about the socket: the data
    directory path is too long. See step 2.
*   ``openseat-hub: the backend `testing` is of kind `process`, the testing
    backend, ...``: the Hub refuses to start as root, with a capability,
    or on a machine where the helper or `openseat-pam` is set up. The
    message names the cause. Start the Hub as your own user, or try it on
    a machine without those services. On a machine where the package was
    installed and removed, its removal deleted `/run/openseat-helper` and
    `/run/openseat-pam`; a removal by a package from before stage 4 (also
    one installed on the way back from an upgrade) leaves
    `/run/openseat-helper` until the next reboot (`/run/openseat-pam` goes
    on the way back to a package without `openseat-pam`). Remove what is
    left with `sudo rm -r /run/openseat-helper /run/openseat-pam` once no
    `openseat-helper` or `openseat-pam` runs.

## Trying the Hub in a container

**TESTING ONLY: content is not isolated.** The image to try the Hub runs it
with the `process` backend, as the quick start above does, so the same
warning applies: every application runs as the Hub's own user and can read
its database and keys. Its labels, `openseat-hub check` and the Hub's start
log say so.

The image runs the Hub as user 10001 with `tini` as its first process. It
holds Ubuntu 24.04, its Python 3.12, the pinned uv, the Hub and the client.
It needs a volume at `/var/lib/openseat` and a memory-backed `/tmp`; its
root filesystem can be read-only. CI builds it as an archive, and the
release workflow adds that archive to the release's artefacts. It is not
pushed to any registry. To build it yourself, after the release binaries:

```bash
cargo build --release --locked -p openseat-hub -p openseat-cli
scripts/build-image.sh
scripts/test-image.sh openseat-hub-testing:<version>
```

Then run it:

```bash
docker volume create openseat-data
docker run --rm --read-only --cap-drop ALL --security-opt no-new-privileges \
    --tmpfs /tmp --volume openseat-data:/var/lib/openseat \
    openseat-hub-testing:<version> init-admin
docker run --detach --name openseat --read-only --cap-drop ALL \
    --security-opt no-new-privileges --tmpfs /tmp \
    --volume openseat-data:/var/lib/openseat \
    --publish 127.0.0.1:8080:8080 openseat-hub-testing:<version>
openseat login --server http://localhost:8080 --username admin
```

A space is then at `http://localhost:8080/s/<space>/`: the image uses
[same-origin mode](./configuration.md#same-origin-mode). Where the network
inspects TLS, give the container the site's certificate authority and
`SSL_CERT_FILE`, which the Hub passes to builds
([configuration.md](./configuration.md#environment-variables-of-the-hub-process)).

[packaging/container/README.md](../packaging/container/README.md) says
what the image holds, what each option does, which owner a mounted
directory needs, and what to switch off on Kubernetes.

## Installing on a server

The supported platform is Ubuntu 24.04 on x86_64, normally booted, with
systemd 255. These are the steps of `tests/e2e/install.sh`, which is the
test of this section: read it beside the guide as a worked example. Where
it has run so far is said in [The tested path](#the-tested-path).

Do not put publishers' code on a host where `openseat-hub check` does not
report all six protections as present, and read what it lists as not
verified anywhere.

### 1. Install the package

No release is published. Build the package first, see
[Building the release artefacts](#building-the-release-artefacts). Then, in
the directory that holds it:

```bash
sudo apt-get update
```

```bash
sudo apt-get install -y ./openseat-hub_0.1.0_amd64.deb
```

Use `apt-get`, not `dpkg -i`: the package depends on `passt` and
`libnss-systemd`, and `apt-get` installs them.

*   `libnss-systemd` gives the accounts of unit users.
*   `passt` holds `/usr/bin/pasta`. Every instance with
    `network = "allow"` gets a network namespace of its own, which one
    `pasta` process connects to the outside (about 28 MiB of memory for
    each such instance). The host needs a default IPv4 route. Where it
    also has a default IPv6 route, instances have IPv6 too.
*   Where AppArmor is enabled, the package loads its own profile for
    `pasta`, `/etc/apparmor.d/openseat-pasta`, which the network units
    ask for. The `passt` of Ubuntu 26.04 confines `pasta` by a profile
    that refuses it the namespaces of the Hub; see
    [Ubuntu 26.04](#ubuntu-2604).

The package installs `openseat-hub` and the client `openseat` in
`/usr/bin`, the helper, a pinned uv and the shim of the `podman` kind in
`/usr/lib/openseat` with the kind's system-call filter `seccomp.json` (see
[platforms.md](./platforms.md#the-shim)), and three
units. It creates the system user `openseat` and these paths:

| Path | Owner; mode |
| --- | --- |
| `/etc/openseat/hub.toml` | `root:openseat`; 0640. A copy of `/usr/share/openseat/hub.toml.example`; an existing file is kept. |
| `/etc/openseat/keys/` | `openseat`; 0700 |
| `/var/lib/openseat/` and its directories | `openseat`; 0700 |
| `/run/openseat/` | `openseat`; 0711 |
| `/run/openseat-helper/` | `root:openseat`; 0750. Holds the helper's socket, `openseat`; 0600. |
| `/etc/apparmor.d/openseat-pasta` | `root`; 0644. The AppArmor profile of `pasta` in the network units; a configuration file of the package, loaded at installation where AppArmor is enabled. |

It enables `openseat-helper.socket` and `openseat-hub.service` and starts
the socket. It does not start the Hub: the configuration comes first. It
also enables `openseat-helper-accounts.service`, which writes the accounts
of the spaces' user ids early in every boot, before any service with a
dynamic user of systemd can be given one of them; it does nothing until
`/etc/openseat/hub.toml` exists.

### 2. Write the configuration

Edit `/etc/openseat/hub.toml` as root. Every key is there with its
default. Set at least:

*   `server.hub_host` and `content.domain`, the two names. The DNS needs
    one record for the first and a wildcard record for `*.<content.domain>`.
*   The dashboard's name, the third name. The file turns the dashboard on with
    `host = "dashboard.hub.example.com"`: change it together with
    `server.hub_host`, for example to `dashboard.<your hub_host>`. It needs a
    DNS record of its own, and the certificate in `server.tls_cert` must name
    it, so that browsers accept the connection. `openseat-hub check` warns when
    it does not. Set `[dashboard] enabled = false` for a Hub without it. A Hub that uses
    [same-origin mode](./configuration.md#same-origin-mode) must set it, as
    the Hub refuses the dashboard there.
*   The certificates, or none. The Hub can terminate TLS itself: set
    `server.tls_cert` and `server.tls_key`, and `content.tls_cert` and
    `content.tls_key` for a wildcard certificate of the content domain.
    This path has unit tests but was not run for this guide. Or leave the
    certificates out, set `server.listen` to a local address, and put a
    reverse proxy that terminates TLS in front. List the proxy's address in
    `server.trusted_proxies` so that its forwarded headers are believed.
    Leave `allow_insecure_cookies` at `false`; the Hub then assumes `https`
    on the default port in every address it prints.
*   The interpreters. This prints the Python and R installations of the
    host as `[[interpreters.*]]` entries to paste:

    ```bash
    openseat-hub detect-interpreters
    ```

    List only interpreters a unit can see: those under `/usr`, and those
    in an installation directory of their own elsewhere, such as
    `/opt/python/3.13/bin/python3` or `/opt/R/4.4.1/bin/R`. The unit is
    shown that directory (here `/opt/python/3.13`). An interpreter below
    `/home` or `/root`, or directly in `/opt/bin`, does not work. A Python
    under `/opt` was run that way; an R outside `/usr` was not.

Leave `[isolation]`, `[tools]` and `[repositories]` as they are: all six
protections required, the package's own uv, builds that reach `pypi.org`.
With no `[[backends]]` entry the Hub uses the `systemd` backend.

The test changes six lines of the example: `hub_host`, `listen`
(`127.0.0.1:8080`), `allow_insecure_cookies` (`true`, because it uses plain
HTTP without a proxy; not for a server), `domain`, and the `version` and
`path` of the Python interpreter.

At a site whose network inspects TLS, builds need the site's certificate.
Give it to the helper, which passes it to every build:

```bash
sudo systemctl edit openseat-helper.service
```

```ini
[Service]
Environment=SSL_CERT_FILE=/etc/ssl/site-ca.crt UV_SYSTEM_CERTS=true
```

### The records in PostgreSQL (optional)

By default the Hub keeps its records in SQLite in `server.data_dir`. To
keep them in PostgreSQL 15 or newer instead, prepare the server as
[postgres.md](./postgres.md#preparing-the-server) says, write the password
file, and add a `[database]` table to `/etc/openseat/hub.toml`:

```toml
[database]
kind = "postgres"
host = "db.example.com"
password_file = "/etc/openseat/database.password"
tls_ca_file = "/etc/openseat/database-ca.crt"
```

Do this on a new installation, before the first start. An existing
installation on SQLite moves with `openseat-hub db copy`, as
[upgrade.md](./upgrade.md#moving-to-postgresql) says. `openseat-hub check`
then reports on the server, the role, the schema and the lease; the first
start makes the tables. One Hub at a time uses a database (see
[postgres.md](./postgres.md#two-hubs-on-one-database)). On PostgreSQL,
`openseat-hub backup` of step 7 writes the keys, `layout_version` and the
`[database]` table, and prints the `pg_dump` command for the database
itself; copy `server.data_dir` as on SQLite (see
[postgres.md](./postgres.md#backup-and-restore)).

### A reverse proxy in front: Caddy

This was run on one host (Ubuntu 26.04, below), and is not part of
`tests/e2e/install.sh`. Caddy ends TLS for the Hub's host and for every
space, and gets each certificate when a name is first asked for
("on-demand"). The `ask` endpoint limits that to single-label names under
the content domain, so that nobody can make Caddy ask for a certificate of
any name pointed at the host.

In `/etc/openseat/hub.toml`, without `tls_cert` and `tls_key`:

```toml
[server]
hub_host = "hub.example.com"
listen = "127.0.0.1:8080"
trusted_proxies = ["127.0.0.1"]

[content]
mode = "subdomain"
domain = "apps.example.com"
```

`/etc/caddy/Caddyfile`:

```
{
	on_demand_tls {
		ask http://127.0.0.1:9123/ask
	}
}
http://127.0.0.1:9123 {
	bind 127.0.0.1
	@app `{query.domain}.matches("^[a-z0-9-]+[.]apps[.]example[.]com$")`
	respond @app 200
	respond 403
}
hub.example.com {
	reverse_proxy 127.0.0.1:8080
}
https:// {
	tls {
		on_demand
	}
	reverse_proxy 127.0.0.1:8080
}
```

The DNS needs a record for `hub.example.com` and a wildcard record for
`*.apps.example.com`, both to the host. `check` warns that
`apps.example.com` is a sibling of the Hub's host (a space could set
cookies the browser also sends to the Hub); a registered domain of its
own for the content avoids that, with the pattern in the Caddyfile changed
to match. Through this proxy a Shiny for Python application's WebSocket
worked.

### 3. Check the host

Run the Hub's own commands as the user `openseat`. The helper answers
nobody else, and what the commands write must belong to that user.

```bash
sudo -u openseat openseat-hub check
```

It lists the interpreters and uv as found, then has the helper attempt
every forbidden action in probe units and reports each of the six
protections. On a host fit for use every line says `instances present`
and `builds present`, nothing says `MISSING`, `PARTIAL` or `PENDING`, and
the last line is `result: ready`. Otherwise it names what is missing and
what provides it, and exits 1. `PENDING` means the probe did not decide
that protection: the helper could not be reached, a program the probe
needs is not installed, or a probe unit ended or ran out of time before
its attempts. It is not a protection seen to fail. Fix what the line
names and run `check` again. A deployment that requires a protection the probe
did not see hold is refused with `isolation.protection_missing`.

Do not run `check` as root. The helper answers only the Hub's user and
refuses every other caller, so a probe made as root decides nothing. With a
`systemd` backend `check` run as root therefore stops at once, says so, and
prints the command to use. From root's shell, run it as the Hub's user:

```bash
runuser -u openseat -- openseat-hub check --config /etc/openseat/hub.toml
```

### 4. Create the administrator

While the Hub is stopped, because one process holds the database at a time:

```bash
sudo -u openseat openseat-hub init-admin
```

It prints a one-time password on standard output, shown only once and valid
for 24 hours.

### 5. Start the services

```bash
sudo systemctl enable --now openseat-helper.socket openseat-hub.service
sudo systemctl enable openseat-helper-accounts.service
```

The second line is what the package does: the accounts of the spaces'
user ids are written early in every boot. The helper starts when the Hub first asks it for something. Look at both
with:

```bash
systemctl status openseat-hub.service openseat-helper.service
```

```bash
sudo journalctl -u openseat-hub.service -u openseat-helper.service
```

The Hub answers on `server.listen`; `GET /api/v1/meta` needs no sign-in.

For a load balancer or a supervisor, two addresses tell how the Hub is.
They are answered on any host name, so a check may use the Hub's address
and port; they need no sign-in, leave no log line, and answer a short
fixed text:

| Address | Answers |
| --- | --- |
| `/.openseat-hub/live` | `200` while the process runs |
| `/.openseat-hub/ready` | `200` while the database answered the Hub's last check, made every 10 seconds, within `access.max_stale`; `503` otherwise. In a cluster, `404` on a node that drains, and `503` on one that is not `active` |
| `/.openseat-hub/serving` | As `ready`, but `200` also on a node that drains (see [Draining a node](./cluster.md#draining-a-node)) |

Neither sends a statement to the database: `ready` reads the time of the
last check. On a space's own host name these two addresses are the Hub's,
not the application's. Check the Hub's address, not a space's.

### 6. Sign in and deploy

On any machine with the client, as an ordinary user:

```bash
openseat login --server https://hub.example.com --username admin
```

Give the one-time password, then a new one. From here the steps are those of
the quick start, from [8. Write a small application](#8-write-a-small-application)
on. Each instance is a unit `openseat-i-<instance id>.service` of an
unprivileged user from `isolation.uid_range`, and keeps serving while
`openseat-hub.service` restarts.

### Containers (optional)

The `podman` backend, which runs apps in rootless Podman containers, needs
a separate set-up that root runs once: see [podman.md](./podman.md).
Nothing of it is needed for the `systemd` backend, and the package is the
same either way: the set-up changes none of the paths in the table above.

### A data directory on a network file system

A data directory on a local disk needs nothing of this section.

A Hub can keep its data directory on a network file system, such as an
NFS export. Several nodes on one database were tried on one machine
only, and no shared file system or cloud file service is named as
supported. What must hold:

*   **Root on the Hub's machine is root on the export.** An export that
    maps root to another user ("root squash") cannot be used: the helper
    could not give a space's files to the space's user. With the
    `systemd` backend a Hub on PostgreSQL tries this through the helper
    before it becomes active, and `openseat-hub check` tries it too
    (the check `root is root`).
*   **The export is open to the Hub's machines only.** Whoever mounts it
    as root reads every space's files and secrets.
*   **Mount it with `hard`, with working locks, and writable.** On
    PostgreSQL a Hub refuses to become active on a mount with `soft`,
    `softerr`, `nolock`, `local_lock` other than `none`, or `ro`
    ([`node.filesystem`](./troubleshooting.md#nodefilesystem)). On SQLite
    a Hub refuses to start when the mount keeps locks locally
    ([`storage.database_unsupported`](./troubleshooting.md#storagedatabase_unsupported)),
    and warns on any other network mount: use PostgreSQL there.
*   **Keep the runtime directory on the machine itself.** The packaged
    Hub's `/run/openseat` is. A Hub whose lock would be inside the
    shared directory must set
    [`node.runtime_dir`](./configuration.md#node).
*   **Recommended:** one protocol version on every machine, and an
    export made with `sync`. `noac` and `actimeo=0` are warned about:
    they are slow and the Hub does not need them.

It is slower. In a trial with an added delay, the first start of a
Python app after a mount took about 3 s more at a round trip of 0.6 ms
and about 10 s more at 2 ms (1 s and 3 s for R), and building an
environment took five to seven times as long as on a local disk. Later
starts were as fast as from a local disk.

`openseat-hub check` prints what it finds under `filesystem:`. See
[cluster.md](./cluster.md#the-data-directory-of-a-member).

### Volumes of galaxies (optional)

A galaxy's spaces can share directories. The `systemd` backend has them only
after you gave it a range of group ids and a way to keep quotas. See
[Setting up a host for `systemd`](./galaxies.md#setting-up-a-host-for-systemd).

### 7. Back up

```bash
sudo install -d -o openseat -g openseat -m 0700 /var/backups/openseat
```

```bash
sudo -u openseat openseat-hub backup /var/backups/openseat/2026-12-01
```

This works while the Hub runs. See [upgrade.md](./upgrade.md) for what is
in it and how to restore. The volumes of galaxies are not in it
([galaxies.md](./galaxies.md#what-is-not-backed-up)).

### Host accounts

The Hub can let the accounts of its own host sign in, with their host
password (a provider of type `pam`; the guide is
[sign-in.md](./sign-in.md#host-accounts)). The Hub never reads
`/etc/shadow` and never runs as root for it: it asks a small root program,
`openseat-pam`, which the package installs as
`/usr/lib/openseat/openseat-pam` and does not enable.

1.  Say who may sign in, in `/etc/openseat/pam.toml` (root:root, mode 0644;
    the package installs the commented example if the file is absent). The
    program reads it at every request; a change needs no restart.

    ```toml
    allowed_groups = ["analysts"]   # only the Hub's people can be tried
    report_groups = ["analysts"]    # only these reach the Hub's group_map
    ```

    Other keys: `service` (the PAM service, default `openseat`),
    `hub_user` (default `openseat`), `min_uid` (1000) and `max_uid`
    (60000), `allow_homed`, `allow_nologin_shell`, and
    `allow_admin_accounts`. **An administrator's host account is refused
    by default**: an account in one of the groups `sudo`, `wheel`, `adm`,
    `admin` or `root` does not sign in unless `allow_admin_accounts =
    true`. A password typed into a web page should not be one that gives
    `sudo`. `root` and the Hub's own users never sign in.

2.  Check the PAM service file, `/etc/pam.d/openseat`. As shipped it asks
    `pam_unix` for the password and the account's state, and nothing else:

    ```text
    auth     required   pam_unix.so
    account  required   pam_unix.so
    ```

    It works on Ubuntu, Debian and Rocky for accounts in `/etc/passwd` and
    `/etc/shadow`. It does not see accounts from a directory. A host whose
    accounts come from a directory (SSSD) replaces it with the include
    variant: on Debian and Ubuntu `@include common-auth` and `@include
    common-account`; on Rocky `auth include system-auth` and `account
    include system-auth`. The variant brings the host's `nullok` (the
    program still refuses an empty password) and the host's
    `pam_faillock`, where configured: failures through the Hub then count
    there and can lock the account for SSH too. It needs the drop-in
    `/usr/share/openseat/openseat-pam-include.conf`, whose comment says how
    to install it. SELinux on Rocky was not tried.

3.  Enable the socket:

    ```sh
    sudo systemctl enable --now openseat-pam.socket
    ```

    systemd starts one program per sign-in, as root, with no network, and
    at most 16 at once. The program checks one password of an account at
    a time: a second check of the same account while the first runs is
    refused. A refusal takes a fixed few seconds.

4.  Add the provider to the Hub's configuration and restart the Hub:

    ```toml
    [[auth.providers]]
    id = "host"
    name = "This server's accounts"
    type = "pam"
    create_accounts = ["analysts"]

    [auth.providers.group_map]
    analysts = "analysts"
    ```

    The Hub must serve HTTPS (directly, or behind a proxy), or listen on
    a loopback name only: it refuses the provider otherwise, and refuses a
    host password that came over plain HTTP from another machine.

5.  Run `openseat-hub check`. It asks the program for its version, says
    when the two programs' versions differ, and warns about the PAM stack:
    always that the service asks for the password only (no second factor);
    and when the stack has a `sufficient` line, a one-time-code module with
    `nullok`, a rule on the remote host (`pam_access`), or `pam_faillock`.

The program's journal (`journalctl -u 'openseat-pam@*'`) says why each
refusal happened, with no password. The Hub says only that the name or
password is wrong.

### Removing the package

```bash
sudo apt-get remove -y openseat-hub
```

This stops and disables the Hub and the helper, and stops every instance,
build and network unit: nothing is left to supervise them. It clears their
runtime directories in `/run/openseat/i`, `b`, `p`, `r` and `h`, and
removes the directories of the two sockets, `/run/openseat-helper` and
`/run/openseat-pam` (a directory that holds something the package did not
make is left, and the removal names it). A package from before stage 4
removes neither, and one from before stage 3c does not know
`/run/openseat-pam`: going back to such a package removes
`/run/openseat-pam`, and its own removal leaves `/run/openseat-helper`
until the next reboot. Until they are gone a Hub on the
testing backend refuses to start on this machine; they would go at the
next reboot in any case. It keeps `/var/lib/openseat`, `/etc/openseat`
with the keys and the configuration, and the user `openseat`, because they
cannot be made again. Remove them by hand when they are no longer needed.
`apt-get purge` keeps them too.

### The tested path

`tests/e2e/install.sh` does all of the above on a machine that may be
thrown away, and fails at the first step that does not work:

```bash
scripts/build-release.sh
```

```bash
tests/e2e/install.sh
```

Run it as an ordinary user who may use `sudo` without a password. It
installs the package with `apt-get` and checks the files, owners and modes,
the user, and that `systemd-analyze verify` accepts the units. It writes the
configuration, requires `check` to report every protection present, creates
the administrator and starts the services. Then, without `sudo`, it signs in
with the packaged client, deploys the FastAPI fixture, fetches its answer
through the Hub with a token and compares it, and checks `openseat status`,
`openseat logs`, and that the instance is a unit of an unprivileged user in
a network namespace of its own. It restarts the Hub and requires the same
instance to answer, takes a backup, deletes one space, removes the package
while a second space still runs, and requires that nothing of the Hub is
left running. It prints the time of each step; the specification asks for
an installation in under 30 minutes (target T-1).

With `--keep` it stops after the backup and leaves the package installed
and the Hub serving. `tests/e2e/upgrade.sh` (see [upgrade.md](./upgrade.md))
and the long run (`tests/soak/soak.sh`, see
[performance.md](./performance.md)) go on from there.

Where it has run (2026-12-01):

*   **In a systemd 255 in private namespaces of a virtual machine**, with
    two differences from the script as it is. The package was unpacked and
    its maintainer scripts were run by hand in dpkg's order, in place of
    `apt-get`, so its `Depends` were not exercised; `passt` and
    `libnss-systemd` were already there. And `resource_limits` was taken out
    of `isolation.require`, because that machine's control groups have no
    memory, pids or cpu controller. Everything else ran as written: the
    packaged units with their hardening, the helper started through its
    socket, a build through the build proxy, the instance in its network
    namespace, the restart, the backup, the removal. It took 35 seconds.
*   **Not yet on a normally booted host with `apt-get`.** That is the run
    in CI, on a hosted Ubuntu 24.04 machine. Until it has passed there, the
    real `apt-get install`, the package's dependencies, and `check` with all
    six protections on the packaged installation are not shown.

Writing the test found and corrected: the directory of the helper's socket
was made `root:root`, so the Hub could not reach the helper; removing the
package left the network units of instances (`pasta`) and the accounts of
unit users behind; and a database created by `init-admin` from a shell was
readable by others inside the Hub's private directory.

### Ubuntu 26.04

The package was installed once on Ubuntu 26.04 LTS (x86_64, kernel 7.0,
systemd 259, Python 3.14 only), on a normally booted virtual private
server, with `apt-get` as above. The package was the one built on Ubuntu
24.04, before the AppArmor profile below was added. What was needed:

*   **AppArmor let `pasta` open the namespaces.** Ubuntu 26.04's `passt`
    ships `/etc/apparmor.d/usr.bin.pasta`, a profile for `pasta` that does
    not allow `/run/openseat-netns`. The first `check` reported 13
    attempts refused and 27 not attempted: every network unit
    `openseat-n-p-*.service` failed with `pasta: Couldn't open network
    namespace /run/openseat-netns/p-...: Permission denied`, and the
    kernel log had `apparmor="DENIED" operation="open" profile="pasta"`
    for the namespace and for the directory. Adding the line
    `/run/openseat-netns/{,*} r,` inside that profile and loading it with
    `apparmor_parser -r /etc/apparmor.d/usr.bin.pasta` made `check` report
    40 attempts, 40 refused, all six protections present, and
    `result: ready`.
*   The host's Python 3.14, its only Python, in `[[interpreters.python]]`.
*   Caddy in front, as in
    [A reverse proxy in front: Caddy](#a-reverse-proxy-in-front-caddy).

Then a FastAPI application, a Python script job and a Shiny for Python
application (its WebSocket through Caddy) were deployed and worked.

The package now does the first step without changing the file of
`passt`: it installs its own profile, `/etc/apparmor.d/openseat-pasta`
(the rules of `pasta`'s profile and the namespace directory), loads it,
and the network units run `pasta` under it. This was tried on one Ubuntu
26.04 host, after the edit by hand above was taken out again: `check`
reported `result: ready` and deployments worked. Where `pasta` is still refused, `check` says that the network
namespace could not be made, quotes `pasta`'s line and names the fix; see
[troubleshooting.md](./troubleshooting.md#pasta-cannot-open-the-network-namespace).
To try the new package on such a host:

```bash
sudo apt-get install -y ./openseat-hub_0.1.0_amd64.deb
```

```bash
sudo aa-status | grep openseat-pasta
```

```bash
sudo -u openseat openseat-hub check
```

Where the line `/run/openseat-netns/{,*} r,` had been added to
`/etc/apparmor.d/usr.bin.pasta` by hand, take it out again (and load that
file with `apparmor_parser -r`) to see the package's profile do the work.

Not run there: R content, Quarto, a check of IPv6, a 24-hour run, and the
host tests. See [platforms.md](./platforms.md#ubuntu-2604).

### Building the release artefacts

```bash
scripts/build-release.sh
```

builds the release binaries and writes to `target/dist/`:

*   `openseat-hub_<version>_amd64.deb`, the package for Ubuntu 24.04 on
    x86_64: `openseat-hub` and `openseat` in `/usr/bin`, `openseat-helper`,
    `openseat-pam`, `openseat-mix`, uv and the static shim in
    `/usr/lib/openseat`, the units, the `sysusers` and
    `tmpfiles` entries, and the example configuration in
    `/usr/share/openseat`. uv is version 0.11.32, downloaded from its
    release and refused unless it has the SHA-256 written in the script.
*   `openseat-<version>-x86_64-unknown-linux-gnu.tar.gz`, the client alone.
*   A `.sha256` file beside each, and `SHA256SUMS`, which lists both.

It needs the Rust target `x86_64-unknown-linux-musl` (`rustup target add
x86_64-unknown-linux-musl`) and `readelf`: the shim is built static for
musl, and the script refuses a shim that has a program interpreter, needs
a shared library, or whose `shim selftest` does not run.

`scripts/build-image.sh --out target/dist` then adds
`openseat-hub-testing_<version>_amd64.image.tar.gz`, the image to try the
Hub ([Trying the Hub in a container](#trying-the-hub-in-a-container)), with
its `.sha256` file.

The workflow `.github/workflows/release.yml` runs both scripts when a
version tag is pushed, tests the image with `scripts/test-image.sh`, builds
the client archives for the other five platforms ("The client on other
platforms" below), and puts everything in one directory with one
`SHA256SUMS`. It publishes nothing and signs nothing.

### Checking a download

**The project has no release key yet, and nothing has been signed with
one.** Making the key and keeping its secret half is the maintainer's
step; the commands are below. Until then a release can only be unsigned.
What exists and is tested is the mechanism.

A signed release has, beside the files above, three detached OpenPGP
signatures: `<package>.asc`, `<client archive>.asc` and `SHA256SUMS.asc`.
OpenPGP was chosen because every Debian and Ubuntu installation can check
it as it is: `gpgv` is what apt itself uses for the distribution's
archives, so a user installs nothing and needs no GnuPG keyring.

With the release files and the project's public key in hand:

```bash
scripts/verify-release.sh --key openseat-release-key.asc <directory with the download>
```

It requires that `SHA256SUMS` and every release file in the directory are
signed by that key, that each file has the checksum `SHA256SUMS` lists, and
that a `.sha256` file says the same; in the package, that the shim is
static and, on a machine of the package's architecture, that `shim
selftest` runs (this needs `dpkg-deb`; without it the check is skipped,
saying so). It prints the key's fingerprint, to
compare with the published one, and ends with `verify-release: OK` or with
`verify-release: FAILED` and the reason. It needs `gpgv`, `sha256sum` and
`base64`. The package alone, with its `.asc`, `SHA256SUMS` and
`SHA256SUMS.asc`, is enough.

The same by hand, for someone who has GnuPG and has imported the key:

```bash
gpg --verify SHA256SUMS.asc SHA256SUMS
```

```bash
gpg --verify openseat-hub_0.1.0_amd64.deb.asc openseat-hub_0.1.0_amd64.deb
```

```bash
sha256sum --check --ignore-missing SHA256SUMS
```

A checksum without the signature shows only that the download is whole:
whoever can change the file can change the checksum beside it.

`tests/e2e/signing.sh` tests this with a key it makes and throws away: it
runs `scripts/build-release.sh --sign`, then requires the verifier to
accept the result, and to refuse a package or client archive with one byte
changed, a changed `SHA256SUMS` or `.sha256`, a changed package whose
checksum files were written anew, a missing signature, and files signed by
another key. It ran on 2026-12-01 on the development machine and passed.

#### For the maintainer: making the release key

Once, on a machine you trust, with GnuPG 2.2 or newer. The key signs only,
and expires, so that a lost key ends by itself:

```bash
gpg --quick-generate-key "True Open Seat Hub releases <releases@trueopenseat.invalid>" ed25519 sign 2y
```

Replace the address with one the project owns. `gpg` asks for a
passphrase; give one. Then read the fingerprint, 40 characters:

```bash
gpg --list-secret-keys --with-colons "True Open Seat Hub releases" | awk -F: '$1 == "fpr" { print $10; exit }'
```

Publish the public half, with the fingerprint in place of `<FINGERPRINT>`:

```bash
gpg --armor --export <FINGERPRINT> > packaging/openseat-release-key.asc
```

Commit that file, write the fingerprint into this section and into the
notes of every release, and attach the file to each release. A user should
find the fingerprint in two places that one person cannot change together.

Sign a release on the machine that holds the secret key:

```bash
OPENSEAT_SIGNING_KEY=<FINGERPRINT> scripts/build-release.sh --sign
```

`--sign` fails before anything is built when the variable is unset or the
secret key is not there, and after signing it runs
`scripts/verify-release.sh` on its own output. To sign in CI instead, the
secret key must be given to the release workflow as a secret and imported
there; that puts the key where the workflow's authors can reach it, and is
the maintainer's decision. Keep a copy of the secret key and its revocation
certificate (`~/.gnupg/openpgp-revocs.d/`) offline. Extend the key before
it expires with `gpg --quick-set-expire <FINGERPRINT> 2y`, and publish the
public half again.

### The client on other platforms

The specification wants the client for Linux, macOS and Windows on x86_64
and aarch64. `scripts/build-cli-archive.sh` builds the client for the
machine it runs on, runs `openseat --version`, and packs
`openseat-<version>-<target>.tar.gz` with a `.sha256` file beside it. The
`client` job of `.github/workflows/platforms.yml` runs the client's unit
tests and this script on hosted machines of all six:

| Target | Machine |
| --- | --- |
| `x86_64-unknown-linux-gnu` | `ubuntu-24.04` |
| `aarch64-unknown-linux-gnu` | `ubuntu-24.04-arm` |
| `x86_64-pc-windows-msvc` | `windows-latest` |
| `aarch64-pc-windows-msvc` | `windows-11-arm` |
| `aarch64-apple-darwin` | `macos-15` |
| `x86_64-apple-darwin` | `macos-15-intel` |

On each the client builds, starts and passes its unit tests. A deployment
from the client to a Hub is tested on Linux x86_64 only.

### R content

R content is optional. A Hub without `[[interpreters.r]]` serves Python
content only. For R:

*   Install R with `Rscript` beside it, and what R needs to build packages
    from source. On Ubuntu 24.04: `apt-get install r-base-core r-base-dev`.
    A package with compiled code may need more system libraries.
*   List the installation:

    ```toml
    [[interpreters.r]]
    version = "4.3.3"
    path = "/usr/bin/R"
    ```

*   Name the repository R packages come from, and allow its host. There is
    no default. The URL must be `https` on port 443.

    ```toml
    [repositories]
    r = "https://packages.example.com/cran/latest"
    allowed_hosts = ["pypi.org", "files.pythonhosted.org", "packages.example.com"]
    ```

    The repository must hold renv in the version `tools.renv_version` names,
    among its current packages or in its archive.
*   For a Posit Package Manager repository, renv asks for the packages
    pre-built for the distribution `repositories.r_platform` names. That
    path has not been run; only its address was checked.
*   At a site whose network inspects TLS, set `SSL_CERT_FILE` on the
    helper's service (`openseat-helper.service`; with the `process`
    backend, on the Hub's). R builds get the same file as
    `CURL_CA_BUNDLE`.

`openseat-hub check` reports a listed R without `Rscript`, and a missing or
refused `repositories.r`.

On a host with the `systemd` backend, a build and an instance see `/usr`,
`/etc/R` and little else. So:

*   **R itself** must be under `/usr`, as Ubuntu's `r-base-core` is
    (`/usr/bin/R`, `/usr/lib/R`, `/usr/share/R`, with its settings in
    `/etc/R`), or in an installation directory of its own, such as
    `/opt/R/4.4.1`. Only Ubuntu's R was run.
*   **What packages are compiled with** must be under `/usr` too: the
    compilers (`r-base-dev`) and the libraries the packages link to. For
    the packages of the two R types, where the repository has no
    pre-built ones: `apt-get install libuv1-dev zlib1g-dev libsodium-dev
    libicu-dev libcurl4-openssl-dev`. A package that is linked to a
    library needs it again when the instance runs.
*   **The repository is reached through the Hub's build proxy only.** A
    build unit has no network of its own. Every host a download uses
    must be in `repositories.allowed_hosts`, including hosts the
    repository redirects to: Posit Package Manager
    (`packagemanager.posit.co`) sends some downloads to
    `rspm-sync.rstudio.com`. A host that is missing is named in the
    build log as refused.
*   **Packages installed on the host are not used.** A build and an
    instance see `/usr/lib/R/site-library`, but R is told to use the
    restored library alone, so every package must be in `renv.lock`.
*   **Build limits.** Compiling takes minutes and memory: `[builds]`
    (`cpu`, `memory`, `timeout`) bounds the build unit. The fixtures of
    the two R types took about three minutes each on the test machine
    with eleven of their packages compiled, and half a minute with two.

See [configuration.md](./configuration.md) for every key and
[upgrade.md](./upgrade.md) for backup and restore.
