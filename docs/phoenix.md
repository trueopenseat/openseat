# A Phoenix application

This guide goes from a new Phoenix project to a page that is open on your Hub.
The first part is for the operator of the server and is done once. The rest is
for the person who publishes the project.

It uses Phoenix 1.8, Elixir 1.18 and Erlang/OTP 27, on x86_64. The reference is
[the type `elixir`](./content-types.md#elixir), also for Plug without Phoenix
and for umbrella projects.

You need a Hub that runs on a `systemd` backend, or for a trial on a `process`
backend: see [install.md](./install.md). `podman` and `kubernetes` do not build
Elixir.

## On the server, once

Do this as root on the machine of the Hub, and in a cluster on every node.

### 1. Install Erlang and Elixir

A build of Elixir runs on the server, with an Erlang and an Elixir that you
install. Ubuntu 24.04 has Elixir 1.14, which is too old for Phoenix 1.8, so take
the builds of the two projects. This is for Ubuntu 24.04:

```bash
apt-get install -y curl unzip git build-essential
```

The packages of a project may hold C code, for which the build needs the
compiler, and some come from Git.

```bash
mkdir -p /opt/erlang/27.3.4.21 /opt/elixir/1.18.4 /opt/elixir/tools
```

```bash
curl -fsSL https://builds.hex.pm/builds/otp/amd64/ubuntu-24.04/OTP-27.3.4.21.tar.gz | tar -xz -C /opt/erlang/27.3.4.21 --strip-components=1 --no-same-owner
```

```bash
/opt/erlang/27.3.4.21/Install -minimal /opt/erlang/27.3.4.21
```

```bash
curl -fsSL -o /opt/elixir/elixir-1.18.4.zip https://github.com/elixir-lang/elixir/releases/download/v1.18.4/elixir-otp-27.zip
```

```bash
unzip -q /opt/elixir/elixir-1.18.4.zip -d /opt/elixir/1.18.4
```

The checksums are in the
[list of the Erlang builds](https://builds.hex.pm/builds/otp/amd64/ubuntu-24.04/builds.txt)
and beside the file of Elixir, as `elixir-otp-27.zip.sha256sum`.

Give this Elixir its Hex and Rebar, which fetch and build packages:

```bash
export PATH=/opt/elixir/1.18.4/bin:/opt/erlang/27.3.4.21/bin:$PATH
export MIX_HOME=/opt/elixir/mix-1.18
mix local.hex --force
mix local.rebar --force
```

Debian 13's own packages work too: see
[`[[interpreters.elixir]]`](./configuration.md#interpreterselixir).

### 2. Install the asset tools

Phoenix builds its CSS and JavaScript with `tailwind` and `esbuild`. On a
developer's machine it downloads them. A build on the Hub must not, so the
server has them. The project names its versions in `config/config.exs`, under
`config :esbuild` and `config :tailwind`; these are the ones of Phoenix 1.8.19:

```bash
curl -fsSL https://registry.npmjs.org/@esbuild/linux-x64/-/linux-x64-0.25.4.tgz | tar -xz -C /opt/elixir/tools --strip-components=2 --no-same-owner package/bin/esbuild
```

```bash
mv /opt/elixir/tools/esbuild /opt/elixir/tools/esbuild-0.25.4
```

```bash
curl -fsSL -o /opt/elixir/tools/tailwindcss-4.3.3 https://github.com/tailwindlabs/tailwindcss/releases/download/v4.3.3/tailwindcss-linux-x64
```

```bash
chmod 755 /opt/elixir/tools/tailwindcss-4.3.3
```

Several versions of `tailwind` can lie side by side. A build says which one is
missing.

Builds run what is in these directories, so nobody but root may write there. The
archive of Erlang leaves some of it open to the group:

```bash
chmod -R go-w /opt/erlang /opt/elixir
```

### 3. Tell the Hub

Add to `hub.toml`, which the package puts at `/etc/openseat/hub.toml`:

```toml
[[interpreters.elixir]]
version = "1.18.4"
path = "/opt/elixir/1.18.4/bin/elixir"
erlang = "/opt/erlang/27.3.4.21"
mix_home = "/opt/elixir/mix-1.18"

[[elixir.tools]]
name = "esbuild"
version = "0.25.4"
path = "/opt/elixir/tools/esbuild-0.25.4"

[[elixir.tools]]
name = "tailwind"
version = "4.3.3"
path = "/opt/elixir/tools/tailwindcss-4.3.3"
```

`openseat-hub detect-interpreters` prints the first table for you.

A build may reach only the hosts of a list. Phoenix needs two: `repo.hex.pm` for
packages, and `github.com` for the icons and daisyUI. Write all hosts that your
builds need in the one table `[repositories]`; the first two here are the
default, for Python:

```toml
[repositories]
allowed_hosts = ["pypi.org", "files.pythonhosted.org", "repo.hex.pm", "github.com"]
```

A project with packages from another Git server needs that host too. Check, and
then start the Hub again. On a server with the package:

```bash
openseat-hub check --config /etc/openseat/hub.toml
```

```bash
systemctl restart openseat-helper openseat-hub
```

`check` runs Elixir, compiles a small project with it, runs the asset tools and
looks for a C compiler and for `git`, without which a project as Phoenix
generates it does not build. It also asks the running helper whether it can
build Elixir. After an update of the package that is `TOO OLD` until
`openseat-helper` is restarted, so run `check` again after the restart.

## The project

On your own machine you have Elixir and the client `openseat`, and are signed in
with [`openseat login`](./cli.md#openseat-login).

### 4. Make a project

Skip this step if you have one.

```bash
mix archive.install hex phx_new
```

```bash
mix phx.new hello --database sqlite3 --install
```

```bash
cd hello
```

Leave `--database sqlite3` out for PostgreSQL.

### 5. Make the project file

```bash
openseat init
```

It asks the Hub which type fits, writes `openseat.toml` with the type `elixir`
and prints the lines that the project still needs. It changes no file of yours.

**The socket.** Add the first lines at the end of `config/runtime.exs`, as they
are printed. For the project `hello` they are:

```elixir
if socket = System.get_env("OPENSEAT_SOCKET") do
  config :hello, HelloWeb.Endpoint,
    http: [ip: {:local, socket}, port: 0],
    server: true
end
```

They change nothing on your own machine, where the variable is not set.

**The database's file.** A project with SQLite gets a second group of lines. In
the same file, find `System.get_env("DATABASE_PATH") ||` and the `raise` below
it, and write the printed lines in their place:

```elixir
  database_path =
    System.get_env("DATABASE_PATH") ||
      Path.join(System.fetch_env!("OPENSEAT_DATA_DIR"), "app.db")
```

The data directory belongs to the space and is kept across versions. For
PostgreSQL see [below](#postgresql).

**HTTPS.** Phoenix sends a visitor of plain HTTP to `https`. If your Hub is
behind a proxy, or serves plain HTTP for a trial, read
[HTTPS](./content-types.md#elixir) there first: a wrong setting shows as a page
that redirects without end.

### 6. Deploy

```bash
openseat deploy
```

The first build takes one to three minutes: the Hub fetches the packages of
`mix.lock`, checks each, compiles them and your project, builds the assets and
makes a release. A deployment that changes only `openseat.toml` builds nothing.
The end is the address of the space:

```text
Deployed `hello`, version 1.
https://hello.apps.example.com/
```

Open it in a browser. The space is private at first;
[`openseat access`](./cli.md#openseat-access) says who else may open it.

You set no `SECRET_KEY_BASE` and no `PHX_HOST`: the Hub gives both, and visitors
stay signed in across versions. See
[the variables](./content-types.md#elixir).

## The database

### SQLite

With the lines above, SQLite works. The space's instances share one file, so
keep it for one instance or a few on one machine. In a cluster set
[`[capacity] nodes = "one"`](./project-file.md#capacity).

The generated project changes its tables by itself whenever it starts. That is
enough for a small application. To have the Hub do it, before the new version
starts, read on; then take the application's own part out, as
[the migration](#migrations) says.

### PostgreSQL

The project reads the address of its database from `DATABASE_URL`. It holds a
password, so it is a secret and not a line of `openseat.toml`. A space exists
from its first deployment on, and that one fails, because the application stops
without the address. Then set the secret and deploy again:

```bash
openseat deploy
```

```bash
openseat secrets set DATABASE_URL
```

```bash
openseat deploy
```

The value looks like `ecto://user:password@db.example.com/hello`. The database
must exist: the Hub does not make it.

*   On a `systemd` backend an application cannot reach the machine of the Hub
    itself: `localhost` is the application's own. The database is on another
    machine. See [`network`](./configuration.md#defaultsresources).
*   Each instance opens `POOL_SIZE` connections, 10 as generated. Set another
    number in `[launch] env`.

## Migrations

`mix phx.gen.release` writes a module with a function that runs the migrations:

```bash
mix phx.gen.release
```

Name the function in `openseat.toml`:

```toml
[runtime]
migrate = "Hello.Release.migrate"
```

`openseat init` has written a table `[runtime]` if it had something to say
there; a file has each table once.

A project with SQLite also takes this child out of `lib/hello/application.ex`,
with the function `skip_migrations?` at the end of the file. Else each instance
runs the migrations once more when it starts:

```elixir
      {Ecto.Migrator,
       repos: Application.fetch_env!(:hello, :ecto_repos), skip: skip_migrations?()},
```

Each deployment now runs the function once, after the build and before the first
instance of the new version starts. Its output is in the deployment's log, as the
phase `migrate`. If it fails, the deployment fails and the old version goes on.

Three rules:

1.  **Each change must suit the old version and the new one.** The old version
    serves while the tables change. It goes on if the deployment fails, and
    after a good one it still serves the visitors who are on it, for up to
    [`drain_timeout`](./project-file.md#capacity). So first add what the new
    version needs. Remove what nobody uses any more in a later deployment.
2.  **A rollback changes the program, not the database.** The old version then
    works with the new tables, which rule 1 makes sure of.
3.  **The Hub makes no copy of the database.** Make one before a change that
    removes or rewrites data.

[The type's page](./content-types.md#elixir) says what happens when a migration
is cancelled, takes too long or has to wait.

## More than one instance

A space of this type has one instance with 100 visitors at a time. For more:

```toml
[capacity]
max_instances = 3
```

A visitor stays with one instance, so LiveView works. But the instances do not
know of each other: a message of `Phoenix.PubSub`, and so Presence, reaches only
the visitors of the same instance. If your application sends messages between
visitors, keep one instance, or send them through a server that all instances
reach, for example with the package `phoenix_pubsub_redis`. The Hub does not
connect Erlang nodes into a cluster.

## Programs that call the application

A visitor is counted by a cookie. A program that keeps no cookies takes a new
place with each request, and holds it until `session_idle_timeout`, 15 minutes.
For an API, let the program keep its cookies, or set in `openseat.toml` more
places, up to the operator's limit of 200, and a shorter time:

```toml
[capacity]
slots_per_instance = 200

[session]
session_idle_timeout = "1m"
```

## Under a path

If your Hub serves its spaces under paths, such as `https://apps.example.com/hello/`,
a Phoenix project needs four small changes:
["Under a path"](./content-types.md#elixir) shows them. They do no harm on a Hub
that gives each space a host name.

## What does not build

*   **Packages that use `rustler_precompiled`**, such as `explorer`. They
    download compiled code during the build. On a `systemd` backend the build
    has no network then, so it fails and names the package. Use a package
    without it. A `process` backend does not close the network, so a package
    that builds in a trial there may not build on the real server.
*   **A package that compiles C code, on a server without a compiler.** The
    message names the missing program. `exqlite`, the driver for SQLite, is one:
    a build without a network cannot download it compiled.
*   **A version of `tailwind` that the server does not have.** The message names
    it, and the operator adds it as in step 2. For `esbuild` the newest one on
    the server is taken.
*   **Packages of a private Hex organisation.**

## Memory

An instance of a new Phoenix project takes about 210 MB before anybody visits
it. [`[resources] memory`](./project-file.md#resources) is 2 GiB unless the
operator set another. A build may use 4 GiB
([`[builds.elixir]`](./configuration.md#buildselixir)).

## When it does not start

*   **`instance.readiness_timeout`**: the application runs, and does not listen
    where the Hub asks. The lines of step 5 are missing or name another
    endpoint. The message shows them.
*   **`instance.exited_at_start`** with "port 4000 already in use" or
    `:eaddrinuse` in the log: the application wanted port 4000 and another
    program has it. This happens on a `process`
    backend, where applications share the machine's ports. The cause is the
    same: with the lines of step 5 the application uses no port.
*   **`instance.exited_at_start`** with "environment variable DATABASE_PATH is
    missing" or `DATABASE_URL`: see [the database](#the-database). Sometimes
    the log has only a long line that begins with "Runtime terminating during
    boot" and holds the message as numbers. `config/runtime.exs` stopped the
    start then, and a missing variable is the usual cause.
*   **The page is there and does not react.** LiveView did not connect. The
    log says `Could not check origin` when the address in the browser is not the
    one the project knows; see [umbrella projects and several
    addresses](./content-types.md#elixir).

`openseat logs` shows what the application wrote, and
[troubleshooting.md](./troubleshooting.md) explains every code.
