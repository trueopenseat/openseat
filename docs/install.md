# Installing True Open Seat Hub

## Read this first

The Hub is not ready for production. Today it is suitable for evaluation and
development on a machine where every publisher is trusted.

*   **The `process` backend is for testing only.** It runs every application,
    and every package installation, as the Hub's own user. It gives no
    isolation between applications, and none between an application and the
    Hub. An application can read the Hub's database, its keys, and the files
    and secrets of every space. It is the only backend that has been run.
*   **The `systemd` backend establishes its protections by test on each
    host, and has been run on Ubuntu 24.04 with systemd 255 only.**
    `openseat-hub check` has the root helper, `openseat-helper`, attempt
    every forbidden action in probe units, and says "NOT FIT FOR
    UNTRUSTED CODE ON THIS HOST" where one succeeded. The filesystem
    view, separate users, the hand-over of secrets, the socket and
    resource limits were shown on a normally booted host in CI. The
    network namespaces every unit now has (through `pasta`, package
    `passt`) were shown on systemd in private namespaces of a virtual
    machine only, so far. Not verified anywhere: the packaged unit files,
    AppArmor profiles for instances, IPv6, other distributions, a second
    person's reading of the helper and the build proxy, a 24-hour run.
*   **R Shiny and Plumber were run with Ubuntu 24.04's R packages only.**
    See [content-types.md](./content-types.md#r-types) for the versions.
    R content needs R on the host and `repositories.r` set; see
    [R content](#r-content).
*   **No release has been published.** `scripts/build-release.sh` builds a
    `.deb` for Ubuntu 24.04 and an archive of the client. The package was
    unpacked into a scratch directory and its files and modes checked. It
    has not been installed on a host, and its units have not been started.
    You build from source.
*   `content.mode = "same-origin"` serves spaces under `/s/<space>/` on the
    Hub's own host. It is for a development machine only: every space then
    shares a browser origin with the Hub. See
    [configuration.md](./configuration.md#same-origin-mode).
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

## Installing on a server

This is not possible today in the way the specification describes it.

The specification's installation is: install a package on Ubuntu 24.04,
edit `/etc/openseat/hub.toml`, run `openseat-hub check`, and start
`openseat-hub.service` and `openseat-helper.socket`. The parts exist as
source:

*   `packaging/` holds the systemd units, the `sysusers` and `tmpfiles`
    entries, the example configuration, and the package control files.
*   `openseat-helper` is the root helper that starts instance units.

`scripts/build-release.sh` builds the package from them, with a pinned uv
binary. The package has been unpacked into a scratch root, where the user,
the directories and the configuration file came out with the owners and modes
of the specification. It has not been installed on a host: its
post-installation script and its units have not been run.
`packaging/README.md` lists what was tried and what was not.

The host experiments have been done, not with the installed units: on a
normally booted Ubuntu 24.04 in CI (resource limits included), and, with
the network namespaces added since, on systemd 255 in the namespaces of a
virtual machine. `openseat-hub check` asks the helper to attempt each
forbidden action in probe units and lists what this host really provides;
a deployment that requires a protection the probe did not see hold is
refused with `isolation.protection_missing`.

The helper needs two packages on the host besides systemd 255:

*   `libnss-systemd`, for the accounts of unit users;
*   `passt`, for `/usr/bin/pasta`: every instance with
    `network = "allow"` gets a network namespace of its own, which one
    `pasta` process connects to the outside (about 28 MiB of memory for
    each such instance). Without it such an instance does not start, the
    helper names the package, and `check` reports `network_policy` and
    `peer_isolation` as not established. The host needs a default IPv4
    route; instances have no IPv6.

Do not put publishers' code behind the `systemd` backend on a host where
`openseat-hub check` does not report all six protections as present, and
read what it lists as not verified anywhere. Do not use the `process`
backend with anyone you do not fully trust.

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

### Building the release artefacts

```bash
scripts/build-release.sh
```

builds the release binaries and writes to `target/dist/`:

*   `openseat-hub_<version>_amd64.deb`, the package for Ubuntu 24.04 on
    x86_64: `openseat-hub` and `openseat` in `/usr/bin`, `openseat-helper`
    and uv in `/usr/lib/openseat`, the three units, the `sysusers` and
    `tmpfiles` entries, and the example configuration in
    `/usr/share/openseat`. uv is version 0.11.32, downloaded from its
    release and refused unless it has the SHA-256 written in the script.
*   `openseat-<version>-x86_64-unknown-linux-gnu.tar.gz`, the client alone.
*   A `.sha256` file beside each.

`--sign` adds a detached GnuPG signature to each, made with the key that
`OPENSEAT_SIGNING_KEY` names, and fails at once when the variable is unset.
No release key exists, so signing has not been run. The workflow
`.github/workflows/release.yml` runs the script when a version tag is
pushed; it has not been run either.

### The client on other platforms

The specification wants the client for Linux, macOS and Windows on x86_64
and aarch64. Only Linux on x86_64 is built and packaged. From this Linux
machine, with cross compilers installed:

| Target | How far it got |
| --- | --- |
| `aarch64-unknown-linux-gnu` | Compiles and links (`aarch64-linux-gnu-gcc`). The program was not run: no such machine and no emulator. |
| `x86_64-pc-windows-gnu` | Compiles and links to `openseat.exe` (`x86_64-w64-mingw32-gcc`). Not run. |
| `x86_64-apple-darwin`, `aarch64-apple-darwin` | Stops in the build of the `ring` crate, whose C code needs the headers of the macOS SDK. The client's own code was not reached. |
| Windows on aarch64 | Not tried. |

So `openseat --version` has been run on one of the six platforms.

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
*   At a site whose network inspects TLS, set `SSL_CERT_FILE` on the Hub's
    service. R builds get the same file as `CURL_CA_BUNDLE`.

`openseat-hub check` reports a listed R without `Rscript`, and a missing or
refused `repositories.r`.

See [configuration.md](./configuration.md) for every key and
[upgrade.md](./upgrade.md) for backup and restore.
