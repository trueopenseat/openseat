# Installing True Open Seat Hub

## Read this first

The Hub is not ready for production. Today it is suitable for evaluation and
development on a machine where every publisher is trusted.

*   **The `process` backend is for testing only.** It runs every application,
    and every package installation, as the Hub's own user. It gives no
    isolation between applications, and none between an application and the
    Hub. An application can read the Hub's database, its keys, and the files
    and secrets of every space. It is the only backend that has been run.
*   **The `systemd` backend has never been run under systemd.** The backend
    and its root helper, `openseat-helper`, are written and their logic is
    tested against stand-ins. No unit has been started by a real systemd. The
    host experiments the specification requires (E1 to E12) have not been
    done. Do not use it to run untrusted code until they have.
*   **R Shiny and Plumber are not available.** Their content types are in the
    source tree but are not loaded.
*   **No release packages exist.** There is no `.deb` and no published binary.
    The files in `packaging/` have not been installed anywhere. You build
    from source.
*   `content.mode = "same-origin"` is accepted by the configuration but
    spaces are not served in that mode. Use `"subdomain"`.
*   The listener speaks HTTP/1.1 only.

The full list is in the "Known limitations" section of the
[README](../README.md#known-limitations).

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
that name, and the `/etc/hosts` line was not tried. The sign-in pages were
not opened in a browser.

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

## Installing on a server

This is not possible today in the way the specification describes it.

The specification's installation is: install a package on Ubuntu 24.04,
edit `/etc/openseat/hub.toml`, run `openseat-hub check`, and start
`openseat-hub.service` and `openseat-helper.socket`. The parts exist as
source:

*   `packaging/` holds the systemd units, the `sysusers` and `tmpfiles`
    entries, the example configuration, and the package control files.
*   `openseat-helper` is the root helper that starts instance units.

None of it has been installed or started. There is no script that builds the
package. `packaging/README.md` lists what was tried and what was not.

Until the host experiments are done, do not put publishers' code behind the
`systemd` backend, and do not use the `process` backend with anyone you do
not fully trust.

What can be said today for an evaluation that several people reach:

*   Run the Hub as an ordinary user that owns nothing else of value.
*   The Hub can terminate TLS itself: set `server.tls_cert` and
    `server.tls_key`, and `content.tls_cert` and `content.tls_key` for a
    wildcard certificate of the content domain. This path has unit tests but
    was not run for this guide.
*   Or leave the certificates out and put a reverse proxy that terminates TLS
    in front. List the proxy's address in `server.trusted_proxies` so that
    its forwarded headers are believed. Leave `allow_insecure_cookies` at
    `false`; the Hub then assumes `https` on the default port in every
    address it prints.
*   The DNS needs one record for `server.hub_host` and a wildcard record for
    `*.<content.domain>`.

`openseat-hub detect-interpreters` prints the Python and R installations it
finds, as `[[interpreters.*]]` entries to paste into the configuration.

See [configuration.md](./configuration.md) for every key and
[upgrade.md](./upgrade.md) for backup and restore.
