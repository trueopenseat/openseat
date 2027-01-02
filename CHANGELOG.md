# Changelog

Versions follow semantic versioning. No version has been released.

## Unreleased

The first implementation of stage 1 of the specification. It is for
evaluation and development on a machine where every publisher is trusted.
See the status in [docs/status.md](./docs/status.md) and the known
limitations in [docs/known-limitations.md](./docs/known-limitations.md).

### Rust in the dashboard and the documents

- The dashboard shows an uploaded program in the list of versions with the
  beginning of its SHA-256, and says on the Overview of a space when the program
  that serves, or runs, was uploaded. See
  [docs/dashboard.md](./docs/dashboard.md#versions-and-rolling-back).
- The documents have a first example for `rust` and for `script-rust`, how to
  install a toolchain, what a build may reach, and which C library an uploaded
  program needs on which server.

- The Overview of a space counts only the instances that run. It names the
  others by their state, for example "1 running, 1 exited".
- In a low window the dashboard's sidebar scrolls. Its name no longer lies over
  the first link.
- The log of a deployment names the uploaded program of an environment, and the
  version of Erlang/OTP beside that of Elixir.

### Small faults

- The log of a build has a limit on every backend, about 16 MiB, where the code of
  a project could write output until the disk was full. The Hub looks at the size
  four times a second. Of more, the beginning and the end are kept, with a line that
  says so, and the build goes on. On Podman, which had a limit, the end is now
  kept too. The error of a failed deployment shows the last lines of the output also
  when the deployment's own log, which holds 100,000 lines, was full.
- A Git dependency in `Cargo.lock` on another port than 443 is refused at plan,
  with `restore.repository_denied`, and no longer fails in the middle of the build.
- The message of `restore.timeout` says when the whole phase took too long, that
  the wait for a build's turn is part of it, and which keys count.
  `openseat deploy --wait` now waits for about as long as one deployment may take
  (40 minutes with the default limits). Before, the command gave up after one
  minute, and with more than one node the Hub after 30.
- A secret, or a value the Hub made, that does not open because its key is lost
  ends a deployment before the build, with the same error as before. It was noticed
  only after the build.
- `openseat-hub rotate-keys` names every stored value that does not open, by its
  kind, its place and its key and never the value, encrypts the rest again, and then
  ends with an error. In a database that was copied without its keys it could pass
  over values without a word, because a lost key had the same id as the new one. A
  new key now never gets the number of a missing one, and running the command again
  adds no further key while only such values are left.

### Event streams

- The CLI and the Connect extension read an event stream whose lines end with a
  lone carriage return, as the standard for event streams asks. The Hub sends
  what it always sent.

### Maintenance containers on a slow disk

- On Podman, a move, a bundle or an environment with more data than the
  memory limit of a maintenance container (256 MiB) could fail on a slow disk
  with status 137: the kernel counts the pages not yet written to the disk
  against that limit, and killed the container. Maintenance now brings what it
  packs and unpacks to the disk in steps of 16 MiB.
- When a maintenance container ends with a status that is not its own, the
  error and the Hub's log say whether the runtime recorded a kill for memory,
  and what the operator can do.

### A cache of Rust builds

- With `strategy = "curated"` in the new table `[cache]`, a Rust build on a
  `systemd` backend uses the crates that were downloaded before, by checksum, and
  what Cargo compiled in the last build of the same person in the same space with
  the same toolchain, platform, profile, features and vendored crates. The default
  is `none`, and then nothing changes. `max_size` (20 GiB) is the most that all of
  it takes on the disk. On a Hub without that kind it has no effect, and
  `openseat-hub check` says why. See
  [docs/configuration.md](./docs/configuration.md#cache).
- `openseat cache clear` removes what is kept for a space, and
  `openseat deploy --clean-build` builds once without it. Both need
  `space.deploy`. New: the route `POST /api/v1/spaces/{name}/cache/clear`, the
  review `cache_clear`, the event `cache.cleared` and the field `clean_build` of a
  deployment. A build that began with kept files and failed names both commands.
- What is kept is removed with its space. What builds that were cut off left,
  on any node of a cluster, goes within an hour or two.
- **Cluster:** turn `curated` on when all nodes run this release: a node of the
  release before refuses it at start, and the strategy must be the same on all.
- `openseat-helper` can show a Rust build its scratch directory and the kept
  crates at fixed places, and move a `target/` directory between builds of a
  space. Its protocol is now version 11; requests for everything else are written
  as before. A Hub with an older helper builds without the cache and says so in
  the build's log. See
  [docs/security-review.md](./docs/security-review.md#the-helper-and-the-cache-of-rust-builds-protocol-11-2027-01-02).
- A `target/` is kept when the compile succeeded, or ended with an error in the
  project's own crates. A build that fails with a cache on a full disk, because a
  file could not be written, or because a dependency does not compile with what
  was kept, is made once more without it.
- On a `systemd` backend an environment of any kind (Python, R, Elixir, Rust)
  may now have 2,000,000 files, directories and links at most. A build that made
  more fails, and the message says "the tree has more entries (files, directories
  and links) than the 2000000 that are allowed". See
  [docs/configuration.md](./docs/configuration.md#builds).
- On a `systemd` backend what a cancelled build leaves is removed also when the
  helper is still at work on its files.
- Migration 43 adds the table `cargo_cache_generations`: how often the cache
  of each space was cleared. See
  [docs/upgrade.md](./docs/upgrade.md#a-rolling-upgrade-across-one-release-stage-5-piece-52e2).

### The database library is a newer one

- sqlx 0.9.1 takes the place of 0.8.6, and with it the SQLite that is
  built in is 3.54.1, which has the fix of RUSTSEC-2026-0459. No security
  advisory is accepted in `deny.toml` any more.
- Nothing stored changes, and there is no migration: a database that one
  build wrote opens with the other.
- Kept as it was, where the new library does otherwise: `verify-ca` still
  refuses a certificate for another name, and every new connection to
  PostgreSQL reads the CA file and the client's certificate and key again,
  so a renewed certificate needs no restart.
- Changed: a password of the PostgreSQL role is prepared as SCRAM's rules
  (SASLprep) say. One with a character they refuse, such as a control
  character or an emoji, could be used before and refuses the start now;
  the message does not name the character. Give the role another password
  before the upgrade.

### Galaxies can be turned off

- `galaxies.enabled = false` in the Hub's configuration turns galaxies off. The
  default is `true`, and nothing changes without the key. Everything about
  galaxies, their volumes and the offers of their spaces is then refused with
  the new code `galaxy.turned_off` (HTTP 403), for everybody and whatever name
  is given; spaces of people work as before.
- A Hub that still has a galaxy refuses to start so, and names the galaxies and
  the deleted volumes that are held. `openseat-hub check` reports the same.
- `GET /api/v1/meta` has the new field `galaxies`, which a client takes as
  `true` when it is absent. The dashboard then shows nothing of galaxies, and
  the CLI says that they are turned off.
- In a cluster every node needs the same value. No galaxy is made while a node
  with galaxies turned off is active or drains (`galaxy.cluster_mixed`). See
  [docs/galaxies.md](./docs/galaxies.md#turning-galaxies-off).

### A value the Hub makes for a space

- A space of the type `elixir` gets a `SECRET_KEY_BASE` that the Hub makes when
  it is first needed. It is the same for every version, on every node, and is
  never shown. A secret or a plain variable of that name is used in its place.
  The answer of `GET /api/v1/spaces/{name}/secrets` has a new field,
  `provided_by_hub`, with the name while the Hub's value is in use; it is left
  out for every other space. See
  [docs/content-types.md](./docs/content-types.md#elixir).
- Migration 42 adds the table `space_generated_values` for such values, which
  are kept sealed and are not among the space's secrets.
  `openseat-hub rotate-keys` seals it again and says how many it did; it leaves
  and names one that does not open, and goes on. The safeguards of an
  unprotected backend do not count these values. The value goes with its space;
  `db copy` and a backup carry it. What a node without this migration does
  beside it is in
  [docs/upgrade.md](./docs/upgrade.md#a-rolling-upgrade-across-one-release-stage-5-piece-52e2).

### The dashboard shows what is set now

- Where a state is set, the dashboard shows every state with the present one
  chosen and marked "current", and one button, Save, that can be used only when
  another is chosen. Before, a button named what the thing could become ("Make
  it public"). It holds for who can open a space, the settings with fixed
  values, a schedule and the schedule of a variant, following a Git source, the
  address that names a space, an account and a backend. The reviews are as they
  were. See [docs/dashboard.md](./docs/dashboard.md#a-state-and-save).
- The Integrations part of a space lists every integration the person may
  connect, and every one that is connected, with its state and one button,
  Connect or Disconnect. For a job it offers the owner's account and no longer
  the viewers', as a run has no viewer and got no token that way. In a galaxy's
  space it now works for who
  may deploy to the space, as the Hub and the command line already allowed.
- Administration, Integrations says for each integration which service it is for
  and whose account it uses. The button Manage is now Edit. The form keeps the
  addresses and the names of fields of a service under Advanced.
- The default backend cannot be chosen to be closed, which the Hub refuses. A
  stopped backend has Stop again.

### Migrations in the CLI and the dashboard

- `openseat deploy` shows the phase of a migration as "migrating the database",
  and `openseat runs` its run as "database migration", as the dashboard does.
  After Ctrl-C, `openseat deploy` also says how to cancel the deployment.
- `openseat deploy --cancel <ID>` cancels a deployment until its version is
  being activated.
- The dashboard can cancel a deployment, on its own screen, for who holds
  `space.deploy`. It asks first, and says during a migration that a part of
  the changes may already be in the database.
- A version of an Elixir space shows the versions of Elixir and Erlang/OTP. In
  the API it has the new kind `elixir` of `program`, with `elixir` and `otp`,
  and its `interpreter_version` holds both. See
  [docs/upgrade.md](./docs/upgrade.md#the-versions-of-elixir-and-erlangotp).
- `openseat secrets list` and the dashboard's Secrets part name a value that
  the Hub provides, such as `SECRET_KEY_BASE`. The JSON of `secrets list` has
  the field `provided_by_hub` then.
- The dashboard shows a long message, or one with several lines, whole and with
  its line breaks. It was cut at 400 characters.
- The CLI goes on when a newer Hub names a state, a phase or an error code of a
  deployment or a run that it does not know, and shows the name. The command
  failed with an unreadable answer before. An error that has such a word keeps
  its phase, its log and all its fields.
- A cancelled deployment is no longer called failed by `openseat deploy`.
- When the CLI says that an answer of the server could not be read, it leaves
  control characters out, as in its other messages.

### Elixir builds

- The disk limit and the free space of an Elixir build on a `systemd` backend
  are now also checked while `openseat-helper` ends what a command left
  running, and once more after that. Such processes could fill the disk until
  the build's time was over. Rust builds are measured as before.
- With an `[[interpreters.elixir]]` entry, `openseat-hub check` also reports a
  missing `openseat-mix` and, on a `systemd` backend, a running
  `openseat-helper` of an earlier release as problems, and warns when `git` is
  missing. It compares the toolchain with the real places of the Hub's
  directories, so it finds one inside a directory that is configured by a link.
- [docs/phoenix.md](./docs/phoenix.md) is a guide from a new Phoenix project to
  its open page: the server's Elixir and Erlang, SQLite and PostgreSQL,
  migrations, several instances, and what does not build.
- A deployment can run a command of the new version once, before that
  version's first instance starts. It is for the function that changes an
  Elixir project's database. The version before serves meanwhile and stays
  active when the command fails (`deploy.migration_failed`) or takes longer
  than `elixir.migrate_timeout` (`deploy.migration_timeout`). A rollback, a
  rebuild, a restart and a change of settings or secrets do not run it. The
  deployment has the new state `migrating` and the new phase `migrate`, and
  the run has the new trigger `migrate`. A migration runs only while its
  deployment does, on every node, and two migrations of one space never run
  at the same time. One that waits says so in the deployment's log. A version
  whose migration has not succeeded is not listed, and a rollback to it is
  refused (`deploy.migration_failed`, HTTP 409).
- On the `process` backend, a run past its time limit is now asked to end
  (`SIGTERM`) and has 10 seconds before it is ended by force, as on the
  `systemd` backend. It was ended by force at once.
- The last output of a run is no longer lost from a deployment's log when it
  comes just before the end of the run or has no line end. This is so for the
  render of a deployment too.
- `openseat init` prints the lines an Elixir project needs to listen on the
  socket the Hub names, with the project's own names, and changes none of its
  files. A deployment whose Elixir instance is not ready in time shows the
  lines in its message. See
  [docs/content-types.md](./docs/content-types.md#elixir).
- `openseat init` says when an ignore rule leaves out `config/releases.exs`, as
  it does for `config/runtime.exs`, and says it to a Plug project as well.
- For a project with SQLite that reads `DATABASE_PATH`, as Phoenix generates it,
  `openseat init` also prints the lines that put the database's file into the
  space's data directory. With `--json` they are in `database_lines`.
- The log of a Rust or Elixir build says `compile  network closed` on a
  `systemd` backend only. On a `process` backend, which does not close the
  network to the compile, it says so: `compile  this backend does not close the
  network`.
- [docs/content-types.md](./docs/content-types.md#elixir) shows the changes with
  which a Phoenix project works under a path, in `same-origin` mode.
- The message of a failed Rust or Elixir compile no longer says of every
  backend that the build has no network: only `systemd` closes it.
- `openseat deploy` leaves `deps/`, `_build/` and `.elixir_ls/` at the top, and
  `erl_crash.dump` in any directory, out of the bundle of a space of the type
  `elixir`. For other types they are sent as before.
- The message of an error that the CLI prints may now have several lines, at
  most 20. The first line begins with `error: ` and the code as before. A
  script should use `--json`, which gives the whole message.
- A build that is cancelled, or stopped by the deployment's time limit, no
  longer leaves its scratch directory until the Hub starts again. This is so
  for every kind of environment.
- On a `systemd` or `process` backend the Hub builds an environment of
  `elixir_mix(...)`: it fetches the packages that `mix.lock` names, then
  compiles them, the project and its assets, and keeps the release that
  `mix release` makes. The limits are those of `[builds.elixir]`. A step that
  fails says what to change, for example an asset tool that is not listed.
- On a `systemd` backend the project's code runs in a unit without a network,
  as a user of the build's own. `openseat-helper` must be of this release: with
  an older one a deployment of Elixir ends in its plan with
  `plan.tool_unavailable`, and the message names the helper. Upgrade it
  together with the Hub.
- The package and the image hold a new program,
  `/usr/lib/openseat/openseat-mix`. It fetches the packages of an Elixir
  build, checks them against `mix.lock` and unpacks them, in the first of the
  build's two steps.
- `openseat-helper` can run the two steps of an Elixir build, each in a unit
  of its own: fetching without Elixir, and compiling without a way to the
  network. It accepts only a toolchain that `[[interpreters.elixir]]` lists
  and applies the limits of `[builds.elixir]`. The helper's protocol is now
  version 10; requests for everything else are written as before.
- The built-in content type `elixir`, for Phoenix, Phoenix LiveView and Plug.
  `openseat init` offers it for a project whose `mix.lock` names `phoenix`,
  `bandit` or `plug_cowboy`. It is built on a `systemd` or `process` backend.
  A slot is a session, and a space has one instance unless it sets
  `max_instances`. `[runtime] migrate` names the function that a deployment
  runs once. See [docs/content-types.md](./docs/content-types.md#elixir).
- An instance of a release gets `RELEASE_TMP`, a private directory that is
  gone with the instance. A run in an Elixir environment gets one too, which
  is gone with the run.
- A content type of the operator can let a text setting be empty, with
  `setting(type = "string", allow_empty = True)`. This part is unstable.
- An operator's own content type named `elixir` is no longer loaded, because
  the name is now that of a built-in type. Give it another name.

### Refusals at plan

- Fixed: content that a `podman` or `kubernetes` backend does not build, such
  as Rust, Elixir, or a content type with build steps, was refused only after
  the deployment's plan had succeeded. It is now refused in the plan, as
  [docs/troubleshooting.md](./docs/troubleshooting.md#plantool_unavailable)
  says.

### Package repositories on another port than 443

- A build reaches port 443 only, but `repositories.cargo`, `repositories.hex`
  and the `index` of a `[[repositories.cargo_registries]]` entry may name
  another port. A project that would fetch from such an address is now refused
  before its build, with a message that names the key and says what to do:
  serve the repository on port 443, for example behind a reverse proxy, or
  vendor the packages of a Rust project. Such a build failed before too, later.
  The Hub still starts with such an address, and a vendored Rust project
  still builds.
- `openseat-hub check` names each such key as a problem, once a Rust or an
  Elixir toolchain is listed.
- Fixed: when a build was refused a connection to another port, the message
  asked the operator to add `<host>:<port>` to `repositories.allowed_hosts`,
  which takes no port. It now says what helps.

### Units that start at the same time

- Fixed: on a `systemd` backend, an instance or a run with network access could
  fail with "cannot write `.../resolv.conf`: No such file or directory" when
  another one started at the same moment. The run was then recorded as lost.

### Published outputs on an installed Hub

- Fixed: the installed package could not publish an output. Its two services
  run under `RestrictSUIDSGID=yes`, where systemd answers the call `openat2`
  with an error, and the code had no other way. Affected was every Hub on the
  `systemd` backend that runs from the packaged units: each document, each
  space of type `static` and each job with an output of its own. The
  deployment or the run ended with `run.output_refused: the run left no
  output directory`, and the Hub served no file of an output. Services, and
  scripts without an output, were not affected. Deploy or run again after the
  upgrade: those outputs were not kept.
- Fixed: a fault of the system while `openseat-helper` took over a run's
  output lost the output, and the next try blamed the project for having left
  none. Affected was every Hub on the `systemd` backend where such a fault
  came up. The output now stays until it is taken over: the Hub tries again,
  and after five tries the run's log and the Hub's log name the cause. An
  output that was refused is refused with the same words when the Hub asks
  again, also after a restart of the Hub.
- Fixed: on a Hub installed in a container that runs systemd (LXC,
  `systemd-nspawn`), the moving deadline of a run, a build or an instance came
  late by as long as the host had been up when the container started. The
  deadline stops what a node still runs after the other nodes gave it up
  (`cluster.run_grace`), so affected were clusters with nodes in such
  containers: the same run could go on twice. Hosts and virtual machines were
  not affected. The helper now also asks systemd when each such timer will
  fire, and a wrong time is an error in the Hub's log.
- Fixed, for the same reason: an installed Hub did not find its host's C
  library, and refused every uploaded Rust program that is linked against
  glibc with `binary.libc_unsupported`. `openseat-hub check` in a shell found it.
  A Rust space that is built from source on such a Hub gets a new environment
  at its next deployment, since the C library is now part of its key.
- An output that the system does not let the Hub read is now an error in the
  Hub's log. It was a silent "no such page".
- Published outputs need Linux 5.8 or later (before: 5.6).

### A Hub without its environments

- Fixed: a space whose environment was not on disk, as after a restore
  without `envs/`, answered `space.crash_loop` and blamed the bundle, and
  the Hub started it again and again. Starts and runs are now refused with
  the new code `backend.environment_missing` (fault: operator), on every kind
  of backend. Nothing is started, it is no crash, and the space is served
  again once the environment is there. A start still builds no environment:
  a new deployment does, or `openseat admin rebuild --all`.
- The Hub's log says once at its start how many spaces are without their
  environment, and `openseat-hub check` names it as a problem to fix. The
  environments of a `podman` backend are not counted: the Hub's user cannot
  see them.

### The start of a Hub whose cluster's API does not answer

- Fixed: a Hub with a `kubernetes` backend whose API dropped its packets (a
  firewall, a node that is off) answered nobody for about four minutes after a
  start: it waited out each request to the API, one after another. A new
  connection to the API now has 5 seconds, its TLS handshake included, and the
  first one waited for in vain ends what the start asks of that backend's
  API. The Hub answers after about 6 seconds. As before, the backend's
  deployments are refused until its protections are established, and the Hub
  tries again by itself. An API that is reached and answers late has as long
  as before.

### Security

- `zbus` 5.19.3 and `zvariant` 5.15.2 (RUSTSEC-2026-0740, RUSTSEC-2026-0741,
  RUSTSEC-2026-0752).
  `openseat-helper` talks to systemd on the system bus with them. With the
  versions before, one message of a local user who may send messages to the
  helper there could end its connection to the bus or use up its memory.

### Hosts with systemd 252

- Fixed: on systemd 252 (RHEL 9 and its rebuilds) a run that was going while
  the service manager was reloaded (`systemctl daemon-reload`, which the
  installation of many packages calls) ended as lost, whatever its own end
  was, a success as well, and a run stopped at its deadline was not told as
  such. That systemd forgets the unit's last step, which writes the run's
  result, at a reload. The helper now gives the step in a form that it keeps,
  also to 253 and 254, which were not tried. There the step runs as root
  inside the unit's sandbox. systemd 255 and later were not affected.
- Fixed: `openseat-helper` warned at its start that a host had no `cpu`
  controller, and was not fit for untrusted code, when no unit with a limit
  for it had run yet. The probe, which decides, was right.

### Certificate authorities on RHEL and its relatives

- Fixed: on RHEL 9 and its rebuilds, and by their layout on Fedora and SUSE,
  no unit of the `systemd` backend saw the host's list of certificate
  authorities. `/etc/ssl` was shown, but there it holds links to `/etc/pki`
  (SUSE: `/var/lib/ca-certificates`), which was not. Every Rust build that
  fetches a crate ended with `restore.repository_unreachable` and "unable to
  get local issuer certificate". Affected as well: R's downloads, uv with
  `UV_SYSTEM_CERTS`, and spaces whose program checks certificates against the
  system's list. Units now see those lists, read-only, and nothing else of
  `/etc/pki`. An operator's own `SSL_CERT_FILE` still goes first for builds.

### Volumes on a host without `e2fsprogs`

- Fixed: the package only recommended `e2fsprogs`, and the documents asked for
  it for enforced quotas only. On ext4 and XFS nothing starts with a volume
  without its program `lsattr`. The package now depends on it, and the helper
  says which package to install.

### A space on one node that is taken over

- Fixed: a node that had just taken over a space of `capacity.nodes = "one"`
  could answer for up to two seconds, until its first instance was ready,
  that the earlier holder still held it (`503 node.space_elsewhere`), and send
  a browser to that node. A visitor now waits for the instance that starts.
- Fixed: a node that was frozen, or cut off, until the others had given up its
  spaces, and then came back, kept its old instance of such a space when no
  other node had taken it. It now stops that instance before it is active
  again, as [docs/cluster.md](./docs/cluster.md#a-space-on-one-node) says,
  and takes no place for what it runs until it has. A Hub that is started
  again after its node was declared gone does the same with the instances it
  finds. An ordinary restart or upgrade keeps them, as before.
- A node that was declared gone and comes back before the others have given up
  its spaces, frozen or with its Hub started again, takes those spaces back
  (also after an orderly stop, such as a slow upgrade)
  and keeps their instances, if its last heartbeat is less than
  `cluster.run_grace` old. Before, it stopped them, and the spaces did not
  answer until the wait was over.
- Fixed: after a node had been declared gone and had rejoined, the deadlines of
  its runs were no longer moved on, so that a run that took longer than
  `cluster.run_grace` from then was stopped.

### Host tests

- The tests of Rust builds on the `systemd` backend run in CI. They were
  skipped, or failed, in every job.
- `scripts/boot-systemd-ns.sh`, which boots a systemd for the host tests, no
  longer changes kernel settings of the machine (it raised
  `net.unix.max_dgram_qlen`), starts none of the machine's own daemons, keeps
  its cgroups below one of its own, and has a command `stop`. That cgroup is
  below the nearest one without processes: in a container and in a session it
  was below one with processes, where the kernel lets no systemd start.

### Uploaded Rust programs

- A Rust space may bring a finished program instead of source: `[runtime]
  binary = "dist/hello"`, for the types `rust` and `script-rust`. It is off
  until the operator sets `rust.allow_binary`, and needs the new permission
  `space.deploy_binary`, which owners and administrators hold: from then on
  they may upload, also by existing tokens with the word `deploy`. It
  runs on a `systemd` or `process` backend.
- The Hub checks that the program can start here, without running it, and
  records its SHA-256. A refusal has a code of its own (`binary.not_allowed`,
  `binary.glibc_too_new` and others) and says what to change.
- `openseat status` and `openseat versions` say where a program came from, and
  `openseat admin binaries` lists the spaces that serve an uploaded one.
- Existing roles that an administrator made do not get the permission.
  In a cluster, uploaded programs and the permission wait until every node runs
  this release: see [docs/upgrade.md](./docs/upgrade.md).

### The README is short

- The README is now short. The long sections moved to `docs/`,
  unchanged: `status.md`, `known-limitations.md`, `building-and-testing.md`,
  `the-crates.md` and `the-dependency-rule.md`. The README keeps a short
  status, the quick start, the entry points of the documentation and the
  first commands for a contributor. The site's page addresses are the same.

### Reference pages from the code

- The pages `docs/reference/http-routes.md`, `error-codes.md` and
  `permissions.md` are written from the route table, the error codes and the
  permission catalogue. A test (`cargo test -p openseat-types --test
  reference`) fails when a page is not what the code gives; refresh it with
  `OPENSEAT_UPDATE_DOCS=1`.
- `cargo xtask site` begins: it places the documents by `site/nav.toml`,
  gives every heading GitHub's id, rewrites relative links and turns alerts
  into callouts, and fails on a document nobody placed or a broken link.

### Roles in the dashboard

- Administrators make, change and delete roles in the dashboard. Each
  change is a review that says what the role gains or loses and whom it
  reaches: accounts, groups, access rules, spaces and tokens.
- The dashboard gives accounts, groups and access rules any role of the
  Hub. A role that holds more than you do is shown and cannot be chosen.
- Parts and buttons follow your permissions. A role that may only edit
  secrets sees that button, and no other.
- An account that manages users, groups, integrations, backends or nodes
  through a custom role may do so in the dashboard, after a fresh sign-in.
- **Tokens** lists your API tokens and what each can do now.

### Roles in the event log and in refusals

- The events `user.updated` and `access.changed` carry the name of a role
  (`role_name`) beside its key (`role`), which is a UUID for a role an
  administrator made.
- A refusal with `role.target_exceeds` names the permissions that the other
  account holds beyond yours, and the role `admin` where it holds that; the
  event `role.denied` has the same list. Neither names the space. The refusal of a custom domain under
  `content.custom_domains = "admin"` names `server.domains.attach`.

### The dashboard, piece FE-P1b
- The dashboard has a new layout (theme 0.3.0): a sidebar with Spaces and, for
  an administrator, the parts of the administration (a bar at the top below
  820 pixels); the Hub's own pages (sign-in, account, review, consent, the
  plain list) wear the same colours, cards and buttons, still without script.
- The list of spaces shows a tile, the title, the type and name, the state, the
  version and the day of the last change, and an Open button. Search is the
  Hub's own (`q`), as is Mine (`owner`); Running and Needs attention choose
  among the rows loaded, and the summary says "on this page" while more wait.
  A publisher's "Deploy an app" shows the `openseat deploy` command.
- A space has five parts: Overview, Deploys, Logs, Access and Settings, each
  with a second row of the screens it holds. Every address of before still
  works. A part or a link that the Hub would refuse to the person is not
  drawn: Versions, Deployments, Source and Mail for a reader, Access and
  Addresses for who does not own the space. The Overview shows the instances
  with their slots, the latest log lines (one plain call, no stream), what
  runs now and who can open it, and asks only for what the person may read.
- The log is dark in both schemes, with a switch for the instance, a search
  that marks each hit, and switches for the output and the errors.
- Icons are drawn by `dom.ts` from fixed shapes. The build rule lets `dom.ts`
  alone call `createElementNS`, and a test fixes the shapes and the attributes.

### The dashboard, piece FE-P1
- On a Hub whose dashboard is on, whoever may create spaces lands on the
  dashboard after signing in, when they asked for no other page. This is the
  same for a password, a host account, OIDC, OAuth 2.0 and SAML. Everyone else
  lands on the list of spaces, as before. The front page and the account page
  link to the dashboard for the same people. With the dashboard off nothing
  changes, and with a `dashboard.host` left over from the example nobody is sent
  there after signing in and no page links to it.
- The pages with a sign-in form now let the browser go on to the dashboard
  (`form-action`). Before, a browser that applies the rule to redirects could
  stop a sign-in that was started from the dashboard.
- axe-core checks the dashboard's screens in both colour schemes at 320 and
  1280 pixels, in a weekly job (`docs/dashboard-accessibility.md`, which also
  lists the checks a person makes). It found, and the dashboard now fixes:
  buttons whose name did not hold their visible words, logs that were labelled
  without a role, a list inside an alert, and a table's hidden word that made
  the page scroll sideways at 320 pixels.
- An empty list offers a person only what they may do: a reader of a space is
  not told to deploy or to set something. The header of a space says its state
  once. A reader sees a note, not a refusal, where the instances would be.
  Small targets (the header's links, a checkbox's label, a list's links) are
  at least 24 by 24 pixels, and a second error is announced without the first.

- The dashboard wears the colours and fonts of the site theme
  (`tokens.css`, release 0.2.0). Its own colours are gone, so it follows
  the system's light or dark choice with the theme's palette. Status chips
  take the theme's four state colours: ok, busy, bad and everything else.
  The word and the mark stay on each chip. `dashboard/static/theme.toml`
  names the release and holds the checksum of the copy; a test fails when
  they differ. The Hub serves `tokens.css` as a third file of the page.
- The product is "OpenSeat" and the application "OpenSeat dashboard" in the
  page, its title and its heading. The header shows the theme's wordmark
  (the name, its pronunciation and "Dashboard"); on a narrow screen the label
  and then the pronunciation are hidden from sight and stay for screen
  readers. Each screen sets the title of the tab, such as `Logs · sales ·
  OpenSeat dashboard`; foreign text in it is made visible and cut. An address
  that no screen has now shows "Not found".
- The page holds its frame from the first paint: a polite region for notes
  (`#note`) and an assertive one (`#alert`, hidden from sight), and they are
  never replaced. When a screen cannot be drawn, the Hub's words are shown in
  its place and put in the assertive region once, so that a screen reader says
  them once. After a review, the keyboard goes to its outcome.
- A refusal of the Hub is shown with its message, its code in brackets and
  the code as a link to its entry in the documentation site's page of error
  codes. A code that is not of the form `area.reason` stays text. A few
  refusals add a sentence that says what to do: a sign-in within the last 15
  minutes, a change that needs a review, an object changed meanwhile, and a
  sign-in that ended. The sentences that replaced the Hub's message now
  follow it.
- An empty list says why it is empty and what to do about it, in one
  paragraph each, with the command in code where there is one (`openseat
  deploy`, `openseat run`, `openseat secrets set` and the like). Who cannot
  do the thing is told who can. A test checks every command named against
  the command reference.
- The log of one instance has a header with what the instance is: its id,
  version, state, slots in use, start time, whether it runs the current
  settings, and where the Hub says so its pod and node. The note names the
  instance that is followed.
- The log can be filtered by stream: two checkboxes, Standard output and
  Standard error. The Hub's own lines always show. They act together with the
  search, on the lines loaded.
- The configuration written for a new installation turns the dashboard on, with
  the name `dashboard.hub.example.com` to change together with
  `server.hub_host` (it needs a DNS record and a place in the certificate).
  A configuration with no `[dashboard]` table keeps it off, so an upgrade
  changes nothing. The name `dashboard.<hub host>` is no longer warned of,
  except over plain HTTP; a Hub that kept the example's name is warned. The
  Kubernetes chart still leaves it off and says how to turn it on.

### Fixes

- A first deployment that failed no longer says that "the previous version is
  still active": it says that no version of the space is active yet. The lines
  that an Elixir project needs for its socket now stand at the end of the
  message, also when the migration succeeded, so they can be copied.
- Who cancels the run of a deployment's migration cancels the deployment
  (`deploy.cancelled`). It ended as `deploy.migration_failed`, a fault of the
  bundle.
- The housekeeping keeps `runs_kept` migrations of a service too, so a smaller
  number counts before the next migration. The record of a migration is kept
  while only it shows that a stored version has migrated: on several nodes,
  such a version could be refused for a rollback and removed.
- A Rust build gets the time that `builds.rust.timeout` says, an hour by
  default. The restore step of a deployment ended after `builds.timeout` and
  five minutes, 35 minutes by default, and with it any longer Rust build. The
  step now waits for the longer of the two on a Hub that lists a Rust
  toolchain or sets a key of `[builds.rust]`, and its message names the key
  that limits the kind of build.
- A Hub on PostgreSQL starts again on a database whose schema is between 21
  and 32. It joins such a database before it migrates it, and its join read
  what later migrations add (`nodes.drained_at`, and below 24 the tables of
  places and of builds), so it never started: `the node could not join: the
  database is unavailable`. Affected were databases last used by a build of
  this source from before 12 December 2026; no release had such a schema.
- A drain that ended does not come back. A drained node that was stopped
  in an orderly way while a run or an instance went on is `active` at its
  next start, and a drain that was dropped (`node.drain_dropped`) stays
  dropped at later starts.

- `GET /api/v1/admin/backends` (`openseat admin backends`) no longer hangs
  when the data directory's NFS mount or the database does not answer: it
  has the same bounds as `admin status` (nothing of the volume is read
  while the gate of `hub.lock` is shut; each read waits 2 seconds at most,
  10 seconds in all for the database). A part that was not read is shown
  as unknown, never as absent, and is named in the new `unknown` list of
  the entry it concerns (`database`, `api_token`) with its reason in
  `unknown_why`; the CLI says it as `NOT READ` and the dashboard shows
  Unknown. When the database was not read the list may lack `missing`
  entries, and says so. The reads of the credential files, in `admin
  status` too, take 10 seconds in all. The
  dashboard's Status no longer has a `host_budget.memory` part that can be
  unknown: the memory total always came from the dispatcher's own specs.

- A deployment from Git that names a branch, tag, repository or directory
  that does not exist, or a repository the connected account cannot see,
  fails with `source.not_found` whose fault is now `caller` (the request
  needs a change) rather than `bundle`. The follower stops following on
  it as before.

- `admin status` (and `GET /api/v1/admin/status`, which the dashboard reads)
  no longer hangs when the data directory's NFS mount does not answer.
  While the gate of `hub.lock` is shut it reads nothing of the volume and
  says so among its warnings; while the gate is open each read of the
  database, the backends' notes on the data directory and the credential
  files waits at most 2 seconds. A part that was not read is named in the
  answer's new `unknown` list, shown as unknown by the CLI and the
  dashboard, with a warning that names its role and not its path. The
  check of the caller's token before the handler is bounded by the new
  `access.fetch_timeout` (2 seconds by default for SQLite under the data
  directory, none with PostgreSQL; a cached entry still within
  `access.max_stale` is let in, an unknown token is refused as
  unavailable), and the write of a token's last use no longer holds the
  request.

- Error messages that were written with a long run of spaces where a line
  continuation was meant (the image without `uv`, a tool the server no
  longer lists, the agent's epoch, a Hub's pod that cannot be checked, an
  attachment's `state`, a Podman run's state) read as one sentence again,
  and a test keeps it so. A build pod on Kubernetes no longer gets the Hub's
  own `SSL_CERT_FILE`, a path on the Hub's machine.
- With several nodes, a deployment that is cancelled at another node than the
  one that drives it ends as `cancelled` (`deploy.cancelled`) and is stopped
  there, with its build or its migration. It ended as `failed` with
  `deploy.interrupted`, and the other node went on until its next step. When
  the node that drove it no longer answers, it still ends as interrupted.
- A node that was declared gone and comes back no longer removes a version
  that a newer deployment of the space has counted. The newer deployment could
  fail with "the version's number changed while it was started".
- A migration that a returning node could neither stop nor record is stopped
  again until it ends. Its run stayed `running` until the Hub was restarted,
  and held the space's next migrations.
- The debug output of the types that hold the environment of an instance or a
  run shows the names of the variables and no value.

### Changes

- The configuration lists Elixir toolchains (`[[interpreters.elixir]]`), the
  tools that build a project's assets (`[[elixir.tools]]`), the Hex repository
  (`repositories.hex`), the limits of a build (`[builds.elixir]`) and
  `elixir.migrate_timeout`. `openseat-hub check` examines what is listed, and
  `openseat-hub detect-interpreters` finds Elixir in `/usr` and `/opt`. In a
  cluster, upgrade every node before you set one: an older Hub or helper
  refuses a file with a key it does not know.
- A content type of the operator can name an Elixir project as its environment
  with `elixir_mix(...)`, and read the listed versions from
  `ctx.platform.elixir`
  ([docs/content-type-authoring.md](docs/content-type-authoring.md)). Both are
  unstable parts. The Hub reads `mix.lock`, chooses the toolchain and computes
  the environment's key. The keys of all other environments are the same.
- Galaxies: a group of spaces that belongs to a team, with members and
  roles of its own ([docs/galaxies.md](docs/galaxies.md)). An administrator
  makes one with `openseat galaxy create`. `openseat deploy --galaxy` makes
  a space in it, `openseat spaces` moves one in or offers it to an account,
  and `openseat admin galaxies bounds` sets how much it may have. In a
  cluster, upgrade every node first, and never start a node of the older
  release when there is a galaxy. `openseat-hub check` names a space or an
  alias that such a node gave a name kept for a galaxy.
- The dashboard shows galaxies, their spaces, members, volumes and events, and
  changes members, limits and the owner of a space through reviews
  ([docs/dashboard.md](docs/dashboard.md#galaxies)). Volumes are made, changed,
  connected to a space and disconnected, deleted and restored in the browser
  too. The Roles page lists, makes, changes and deletes galaxy roles as it does
  the roles of the other kinds, and copies a role of any kind. The Access tab says why
  each person may use a space. `openseat spaces offers --galaxy` and
  `GET /galaxies/{galaxy}/offers` list the offers of a galaxy that still stand.
- A galaxy has volumes: directories that its spaces share, mounted below
  `/mnt` to read and write or only to read ([docs/galaxies.md](docs/galaxies.md#volumes)).
  `openseat galaxy volume` and eight routes under
  `/galaxies/{galaxy}/volumes` make, change, measure, mount, unmount, delete
  and restore them. A `systemd` backend needs `isolation.volume_gids`, and a
  galaxy a bound for storage. `openseat-hub check` looks at the directory,
  the quotas and the groups of volumes, `openseat admin status` shows how
  each backend keeps quotas, and `openseat-hub backup` names the directory it
  leaves out. In a cluster, a node with other settings for volumes does not
  join. An installation without volumes sees no change. When
  `storage.project_ids` is set, the helper's log names units of an earlier
  helper, whose programs could leave a hard quota.
- Volumes on `podman` were tried on a real Podman 4.9.3, on a machine without
  cgroup controllers and with the limits of containers taken out for it; what
  is left to try on a host is in
  [docs/podman.md](docs/podman.md#what-was-not-tried). An image with a link in
  place of `/mnt` starts nothing with a volume. `scripts/podman-tests.sh` has
  a section `VOLUMES`, and runs `e2e_volumes`.
- Fixed: on a host whose kernel has no IPv6, a `podman` backend refused every
  app with `network = "allow"`, the default, because its probe could not try
  the metadata addresses of IPv6. They now count as not reached there.
- In a galaxy's space, whoever may deploy there attaches integrations for
  viewers, and nobody's own account is used for the space's jobs
  (`space.galaxy_owned`). The page that asks a viewer names the galaxy and
  who may change its code, and asks again when the members or the roles of
  the galaxy change. The page of a person's space now also names who may
  change the settings or the secrets. The mail entry `owner` reaches the
  accounts that own the galaxy.
- A space that gets another owner, by a move into a galaxy or out of one,
  has its notification suspended and its access to its own state off.
- Linking an identity of a sign-in provider to an account needs what every
  group in the provider's `group_map` gives (`role.not_held`), and removing
  the last link takes the account out of the provider's groups. **If your
  Hub ran before, look once at the events `user.identity_linked`:** an
  account that managed users, but was no administrator, could give more
  than it held in this way. `docs/upgrade.md` says how.
- Galaxies have an API: `/galaxies`, their members and their events. Each
  route needs a permission held in that galaxy; who may not open a galaxy
  is told that there is none. `GET /roles` lists the galaxy roles after the
  others, and `POST`, `PATCH` and `DELETE /roles` and the reviews of the
  dashboard take them. `PATCH` and `DELETE /users/{name}` say which galaxies
  an account left without an owner (the delete then answers `200` in place
  of `204`), and `openseat admin status` lists such galaxies. No space and
  no alias may begin with the name of a galaxy and `--`.
- A build from before this one never runs beside a newer one, so an
  installation that has such a build stops all its nodes for the upgrade.
  In a cluster with nodes of two releases, the older node answers a space
  that a galaxy owns with `503 node.space_elsewhere`. No new account name
  may start with `galaxy:`.
- A node that comes back while it still drains starts again. It ended at
  its start with `node.draining` before.
- Administrators make, change and delete roles (roles, AC5). `GET /roles`, `GET /roles/{kind}/{name}`,
  `POST /roles`, `PATCH /roles/{kind}/{name}`, `DELETE /roles/{kind}/{name}` and
  `GET /permissions` serve them, and `openseat admin roles` does the same
  from a terminal. A role is a set of permissions; an account, a group or a
  rule may hold one an administrator made. A provider's `default_role` names
  any server role but `admin`. A group may hold a server role (`admin` only
  while `auth.groups_may_hold_admin` is on). No account gives a role that
  holds more than it holds itself, nor changes an account that holds more
  than it does (`role.not_held`, `role.target_exceeds`); the refusals are
  recorded as `role.denied`, once a minute for each account. The last
  administrator cannot be lost through a group either. On PostgreSQL every
  change of a role and every write that names a role take one lock, so a
  role deleted while it is given leaves nothing that names it. The rebuild
  of spaces leaves out of its answer a space the reader cannot open.
  `openseat-hub check` names a group that holds `admin` while the key is
  off. A group's name, members and role are written together: a request
  that fails changes nothing. A first deployment checks its project file's
  `[access] visibility` again as it applies it, and fails when the
  visibility the space keeps does not allow `identity = "start"`. A change
  whose `If-Match` is not the revision of what it changes, ahead of it
  included, is refused with `conflict.revision` before any other check.
  Deleting a group, and making one with a role and members, need what
  removing and adding those members one by one needs. Upgrade notes are in
  `docs/upgrade.md`.

- The database holds the roles (migration 39): the six roles of today in
  a table `roles`, a revision that moves with every change of a role, and
  a server role a group may hold. Nothing uses them yet: every account
  and every token has the access it had. `db copy` and the backup carry
  them.
- The documents can be built into a website with `cargo xtask site` and
  Zola. Every document is placed in `site/nav.toml`, and a link to a
  missing page or heading fails the build. Six links whose headings had
  changed now point to them again.
- The documents are published as a website by the workflow `site.yml`,
  which builds and checks them on its own and compiles nothing of the
  Hub. `site/build.sh` does the same work by hand.
- The site has search: `site/build.sh` indexes the built pages with
  Pagefind, and `site/checks/search.mjs` checks in a browser that a
  command or an error code finds its page. The site workflow's actions now
  run on Node.js 24.
- The site has one version for `dev` and one for each of the newest five
  minor releases, each built from its newest patch tag. The site's root
  sends to the newest release (to `dev` before the first), `versions.json`
  feeds the version switcher, and the site's 404 page names every version.
- The site's front page shows three entry points (install, content types,
  troubleshooting) and the newest changes. A job runs the theme's
  accessibility checks over the built site in a browser: it blocks a
  release tag and is reported on `main`. It runs once a week, when the
  workflow is started by hand, and on a release tag; a push to `main` no
  longer runs it.
- Each docs version has its API documentation (rustdoc) under `api/`, with a
  bar back to the documents and a "Rust API" page that links each crate. It
  is built on a release tag and every week, and kept in the Actions cache;
  a push to `main` never builds it. When there is none, the page says so
  and the documents are published all the same.

- Every route of the API has one row in a route table that names the
  permission it needs, checked before the handler runs; the checks that
  stay in handlers (reviews and list filters) move in a later piece. The
  answers are the same, with one exception: a request to an
  administrator's or an account's route by a caller who may not make it
  is refused before its body is read, so a malformed body now gets `403`
  where it got `400`; the same holds for `POST /api/v1/spaces` by a caller
  who may not create a space (a viewer, for one). A `HEAD` request is
  checked as the `GET` of its route. A route that answers without
  checking its caller answers `500 access.unchecked` instead.
- The Hub can read a program's ELF headers and a sandbox's C library without
  running them: the machine, the linking, the libraries it needs and the
  glibc version it needs or defines. Nothing uses this yet; it is the first
  piece of Rust application hosting.
- The configuration can list Rust toolchains, `[[interpreters.rust]]`
  (each the path of a toolchain's own `cargo`; a rustup proxy is refused),
  and name the Cargo registry, `repositories.cargo`. `openseat-hub check`
  runs each toolchain and looks for the C linker and the C library. Without
  these keys nothing changes.
- `openseat-hub detect-interpreters` also lists the Rust toolchains of a
  rustup home (`$RUSTUP_HOME`, else `$HOME/.rustup`), each by its own
  `cargo`. A Hub whose only interpreters are Rust toolchains is accepted.
- The platform of an environment record now holds the C library (`glibc`
  and its version) when it is known. It is information: a Python or R
  environment keeps its key and its record, is never judged on it and is not
  built again. Only a kind whose key covers the C library, which a later
  piece adds for Rust, counts a change of it. A definition can read
  `ctx.platform.rust`, the list of the listed Rust toolchains' versions; it
  is named among the unstable parts.
- The Hub reads `Cargo.lock` files: every lockfile version, their
  checksums and the hosts they need. Nothing builds Rust yet. There are two
  new error codes, `restore.lockfile_outdated` and
  `restore.lockfile_version`.
- The Hub can plan a `rust_cargo` environment: it chooses the toolchain
  from the listed ones (the newest release, a version range, `beta` or a
  dated `nightly-`), reads the source of the bundle (leaving out
  `openseat.toml`, `target/` at the root and every `.cargo/` directory, and
  refusing links), and builds a key from the source, the selection, the
  toolchain, the C library and the space. A bin, package, feature, profile or
  vendor name that Cargo could read as an option is refused. Nothing builds
  Rust yet: a plan ends with `plan.tool_unavailable`. An environment of
  Python or R keeps its key. The build steps of a `rust_cargo` plan are
  refused.
- A `podman` or `kubernetes` backend refuses Rust content at plan, before
  anything is made: `plan.tool_unavailable`, with the advice to deploy it on a
  `systemd` or `process` backend. This holds for each way a plan is asked
  for, and a Rust environment is not planned in an image.
- `Cargo.lock` is read more strictly: the host of a Git source is read as a
  registry's is (no user name, a numeric port, a lower-case host name), a
  source with a space, a quote or a control character is refused, and the
  branch, tag or revision of a Git source is percent-decoded. A vendor
  directory must be a plain relative path of the bundle, not `target` or
  under `.cargo`, and its parts may hold only letters, digits, `.`, `_` and
  `-`. A lockfile version that is not read is told as it is written.
- The `process` backend builds a Rust environment. The Hub copies the
  source files it planned (and stops if one changed), writes a Cargo
  configuration of its own into the build's Cargo home, runs `cargo fetch
  --locked` through the build's proxy, closes the proxy, then runs `cargo
  build --frozen` with no proxy variable at all, and copies the one program
  to `bin/<name>` of the environment with the mode 0555. The build log has
  the lines `restore`, `fetch`, `compile` and `binary`. A lockfile that
  Cargo would change is `restore.lockfile_outdated`, and a host the fetch was
  refused is `restore.repository_denied` with the host named.
- A Rust build has one time limit for both phases (the compile gets what
  the fetch left), writes its Cargo configuration again for the compile
  with no proxy and `net.offline = true`, and shows only the program's name
  (`cargo`) in the log. A compile failure is always
  `restore.package_build_failed`, with the hint that a build script cannot
  download during the compile. A build is refused with the new error code
  `restore.cargo_config_above` when a `.cargo/config.toml` or `.cargo/config`
  lies in a directory above its scratch directory, because Cargo would read
  it.
- **The store records a Rust environment:** `environments.kind` is plain
  text, so the store's `EnvironmentKind` takes the word `rust_cargo` with no
  migration. This is the one change of `openseat-store` of this work. A
  conformance test writes and reads a `rust_cargo` environment on both
  stores.

- Every service instance gets `OPENSEAT_SOCKET`, the path of the Unix
  socket it must serve on. No running instance is replaced for it.
- The dashboard shows the log of one running instance. The Instances table
  has a column with the instance's short id and a Log link, the Logs part has
  a list to choose All instances or one instance (kept in the screen's
  address, so it can be linked), and the merged log prefixes each line with
  the short id of the instance that wrote it.

- The helper speaks protocol version 7: a build can name the Rust
  procedure in two units (a fetch with the build's proxy, a compile with no
  network), and an instance or run may have no interpreter. A Hub that
  sends version 7 to a helper of the earlier release is refused by that
  helper. Nothing sends such a request yet.

- The helper and the Hub can measure what a build writes and stop it
  past a limit. The helper counts the build's scratch directory and its
  environment together, counts a directory it cannot read as over the
  limit, and also stops a build when the disk has less free than 1 GiB or
  5 % of its size, whichever is smaller. Only Rust builds use it.

- The measure walks each directory by its handle, so a tree deeper than
  the longest path is still counted. A directory of the build user that
  cannot be read is made readable and counted again; any other one that
  cannot be read is over the limit.

- A Rust build unit removes the Cargo and Rust variables that could
  change where Cargo looks, how it signs in or what it loads: the
  credential providers (also those of each registry), `CARGO_HTTP_PROXY`,
  `CARGO_NET_GIT_FETCH_WITH_CLI`, `RUSTDOC`, `LD_PRELOAD` and
  `LD_LIBRARY_PATH`. The `build_env` setting of the helper is limited to
  three names and cannot set any of these. The helper also refuses a Rust
  build whose directory holds a `.cargo` configuration or a linked Cargo
  home.

- New table `[builds.rust]` with `timeout` (`1h`), `memory` and `cpu` (both
  taken from `[builds]` when not set), `disk` (`20GiB`) and `concurrent`
  (`1`). The helper starts a Rust build's two units with these limits,
  and with the toolchain of `[[interpreters.rust]]` shown read-only. A
  toolchain's directory must hold `lib/rustlib` (so `/etc/openseat` or a
  home directory is refused), and it is checked through its open handle: a
  link that leads into the Hub's data or runtime directory is refused as
  the directory itself is. The disk measure looks once more at a directory
  that turns into a link or a file while it is walked, and when that
  happens again on a second walk of the whole tree (a swap in a loop) it
  stops the build. The compile step of a Rust build needs no proxy
  directory. `builds.rust.concurrent` may not be greater than
  `builds.concurrent`, and `builds.rust.timeout` applies to each step of a
  build for now. A toolchain's directory is also refused when the Hub's
  data or runtime directory is found above it by device and inode, as a bind
  mount of it would be.

- The `systemd` backend builds a Rust environment in two build units. The
  Hub asks the helper first whether it reads protocol version 7, and says
  so (`plan.tool_unavailable`, "the helper is of an earlier release") when
  it does not; an instance or run with no interpreter is refused the same
  way. A fetch unit with the build's proxy runs, the Hub closes the proxy
  and removes its directory, then a compile unit with no network runs. One
  time limit covers both. A unit killed for memory, or stopped by the disk
  watch, is told from one that failed. The helper hands the environment
  over once, and the Hub checks that it holds `bin/<name>` and nothing
  else, on this backend and on `process`.
- The number of Rust builds at one time is now enforced:
  `builds.rust.concurrent` turns for Rust builds, beside the turns of
  `builds.concurrent` for all builds. A Rust build that waits holds no turn
  of the others.
- A Python or R environment with no interpreter recorded is refused when its
  instance or run is started, as a fault of the Hub; only a Rust program
  starts with none.
- The disk measure of the `process` backend looks once more at a directory
  that turns into a link or a file while it is walked, as the helper's does,
  and stops the build when a second walk of the whole tree is unsettled too.
- A Rust build checks the real place of the data directory for a Cargo
  configuration above it, also when it is reached through a link. Writing
  the compile's Cargo configuration is done through a file renamed over the
  old one, and a failure stops the build.
- The helper no longer asks a port of the compile unit of a Rust build,
  which has no proxy; the Hub sends none. The host tests of Rust builds
  need `OPENSEAT_HOST_WORK` outside the checkout (the script refuses a
  directory below a `.cargo` configuration).
- A Rust build uses the limits of `[builds.rust]` as its own: one time
  limit (`builds.rust.timeout`) for the fetch and the compile together, and
  `--jobs` from `builds.rust.cpu`. A build that is stopped says which key to
  change: `restore.timeout` names `builds.rust.timeout`; a build killed for
  memory is `restore.package_build_failed` with the cause `out_of_memory`
  and names `builds.rust.memory`; a build stopped for disk is the new
  `restore.disk_limit` and names `builds.rust.disk`. On the `process`
  backend the Hub counts the scratch directory and the environment together
  against `builds.rust.disk`, and also stops a build when the disk has less
  than 1 GiB or 5 % free, as the helper does. The build log's compile line
  gives the peak scratch size.
- `builds.rust.timeout` is one deadline for the fetch and the compile
  together, and `builds.rust.memory` (or `builds.memory` where it is not set)
  must be at least 256MiB. A Rust build is not begun on a disk that has less
  free than the reserve (1 GiB or 5 %), and is stopped when it falls below it
  on the scratch directory's disk or the environment's. That is the new code
  `restore.disk_low`, for the operator, with the detail `cause` set to
  `low_free_space`. Limits under 1 GiB are said in MiB.
- A Rust instance or run is started with `PATH` set to the program's `bin`
  directory in its environment, then `/usr/local/bin`, `/usr/bin` and `/bin`,
  and its spec names no interpreter. The spec hash still covers the toolchain
  the version was built with, so a new toolchain is a new hash.
- The store reads an environment kind it does not know, one that a newer
  release wrote, as `Unknown` and keeps it, as it does for roles. Such an
  environment is listed, never built, run or deleted: the clean-up leaves it
  alone however old it is, and a version that uses it is reported by
  `node.version_unavailable`. Nothing is written to the database for this:
  there is no migration, and `environments.kind` stays plain text.
  A run of such an environment is refused with the same text, and a start
  that takes over the work of an ended member leaves its claim and its tree
  alone. The kinds the clean-up looks at come from one list, which both
  stores bind into their query.
- `openseat-hub detect-interpreters` looks at a Rust toolchain's library as
  the helper does: `lib` must hold `rustlib`, and `lib` and each
  shared library in it (`*.so`, `*.so.*`) are checked at their real places.
  A probe that ran too long is stopped before its process is reaped.
- The helper's `watch-disk` ends with 1 when the command it runs ends with
  88, 89 or 126, so that only the watch itself gives those numbers.
- The disk measure of the `process` backend notices a directory that was
  swapped for a file between its listing and its status.
- On the `systemd` backend a Rust build stopped because the disk had too
  little free space is reported as `restore.disk_low`, not as the size
  limit. A helper older than this one still ends it as the size limit.
- A Rust build can use a private Cargo registry.
  `[[repositories.cargo_registries]]` lists each one with its `name`, its
  `index` and an optional `token_file` (root's, mode 0600, in directories
  that only root can write, with no link on the way). The helper gives the
  token to the fetch step only, as a systemd credential, and
  `shim cargo-credential <name>` prints it for Cargo. The helper protocol
  is version 8.
- A Rust project can bring its dependencies in a vendor directory
  (`[runtime] vendor`). The build then uses no network at all: the Hub
  writes the Cargo configuration so that crates.io, every git source of the
  lockfile and every listed alternative registry it uses are replaced by the
  vendor directory. The Hub writes this configuration with a TOML writer, so
  a string of the lockfile cannot add a setting such as `rustc-wrapper`.
- On the `systemd` backend the fetch line of a Rust build again gives the
  number of crates and their size, and the compile line gives the peak size of
  the scratch directory. The helper reports them in the build's log.
- A crates.io mirror in `repositories.cargo` is covered by tests: Cargo keeps
  the lockfile's checksums, only the mirror's host is needed at plan, and a
  download host the mirror names that is not allowed fails the fetch with
  `restore.repository_denied` and names that host.
- New built-in types `rust` (a web service) and `script-rust` (a job), and
  `rust_cargo(...)` for definitions, an environment for a program that
  Cargo builds from `Cargo.lock`. The types read the choices from
  `[runtime]`: `package`, `bin`, `features`, `default_features`, `profile`,
  `rust`, `vendor` and, for the service, `health`. `rust` is detected by a
  web framework in `[dependencies]`. A Rust environment takes no `build`
  steps.
- A Rust deployment waits until every node of a cluster runs this release.
  While a node of an earlier release is a member, a deployment of Rust
  content, and a rollback to a version of it, is refused with the new code
  `plan.cluster_mixed` (HTTP 409), naming the nodes; finish the upgrade and
  deploy again.

- Rust builds can fetch crates from the private registries listed in
  `[[repositories.cargo_registries]]`. The Hub writes the registry's index
  and, when it has a `token_file`, a Cargo credential provider that is
  `shim cargo-credential <name>`; it never reads the token. On the
  `systemd` backend the token reaches the fetch step only, as a systemd
  credential, and the Hub first asks the helper whether it reads protocol
  version 8. A `process` backend cannot keep a token from the build's code,
  and refuses such a project at plan with the new code
  `restore.private_registry_unsupported`; deploy on a `systemd` backend, or
  vendor the dependencies.
  A `token_file` needs a `sparse+` index, at most 16 registries may have
  one, and the registry's name in the project's `Cargo.toml` must be the
  name in `[[repositories.cargo_registries]]`.
- Every access check reads the roles from the database, through a copy
  each node keeps and refreshes within five seconds of a change. The
  checks can give a group's members a server role, and bound what rules
  give by a server role's reach or give a role in every space; nothing
  sets a group's role, a reach or an every-space role yet, so with the
  six roles of an upgrade every answer is the same. `GET /users/me`
  lists the account's permissions.
- A token may be scoped to a permission, to a permission in one space, or
  to a role: `openseat tokens create --scope space.logs.read:sales`, or
  `--scope space-role:viewer` (roles, AC6). `openseat tokens show` says
  what a token can do now. A token that names a role follows its edits and
  is revoked when the role is deleted. Accounts with a server permission
  from a custom role may use `openseat login --admin`. Existing tokens are
  unchanged. A narrowed token cannot give another account more than its own
  scope, and its rebuild deploys only where the scope covers
  `space.deploy`.

### Dashboard: the Kubernetes views

- **Administration, Backends and Status show a `kubernetes` backend:** the
  namespace; whether the Hub is in the cluster or outside it, and the route
  (direct or relay) and the relay's address; when the Hub last read the
  cluster's pods; the credential (kind, how near its end, never its value);
  the protections with their state and reason; `hub.lock` (mode, gate, last
  confirmation); and the sweep of pods without a row. **A space's Status**
  lists the pods of its instances (name, phase, restarts, age, and the node
  for an administrator). Nothing is asked of the cluster when a page is read.
- `GET /api/v1/admin/backends` has `kubernetes` for a `kubernetes` entry, and
  `GET /spaces/{name}/instances` has `pod` for an instance whose pod the Hub
  has listed (the node only for an administrator with the `admin` scope, or a
  dashboard token of one with a fresh sign-in; `stale` when the list is more
  than ten rounds old); the Hub keeps the last
  complete list of each backend's pods for it.

### Dashboard: reviews for settings, secrets, access, integrations and rolling back; the token's exact life

- **A space's page has four parts more**, Settings, Secrets, Access and
  Integrations, and **Roll back** on each kept version that does not serve.
  Each prepares a review through the dashboard's token, sends the browser to
  the Hub's own page, which says the change in words, and comes back to the
  same part with how the review ended. Settings are a row for each setting the
  Hub has words for (the value now, a new value, return to default; switches
  have Turn on and Turn off) and the launch environment's variables; Secrets
  lists names only, deletes by a review of the first strength and sets or
  replaces one by a strong review (the value is typed into a password field,
  sent once to prepare the review and emptied at that moment; it is never
  drawn, logged or stored by the browser); Access (the owner's alone) changes
  who may open the space and gives, changes and takes away the roles of users
  and groups by strong reviews that carry the whole list (read again from the
  Hub when a button is clicked, so only that button's action is applied to
  it); the secret's fields ask a password manager to leave them alone
  (`autocomplete`, `data-1p-ignore`, `data-lpignore`); Integrations lists
  the attachments and the owner attaches (for viewers, as the service, as the
  owner's, with the state the owner saw) and detaches by strong reviews.
  Buttons are shown to collaborators and owners as elsewhere (Access and the
  attachments' buttons to the owner); a refusal of the Hub is shown with its
  code and message.
- **A rollback is a review** (`rollback`, the Confirm strength: new in the
  Hub, `t_versions::ACTIVATE` had no words). The review is the only change of
  its page and says which version the space goes back to, which serves now,
  what it does by the kind of space, whether the version's settings come back
  (each key that differs old to new, the schedule changed, given or removed)
  or the current ones are kept (`keep_settings`), and that following a Git
  source stops when it follows. A rollback that restores a strong key takes the
  password (a strong review). One that brings settings back is refused if the
  space changed since the words were written, and its words say what it does
  to the owner's approval. The Hub refuses when it is prepared what the route refuses (a number
  the space does not keep, another backend's version, one this release cannot
  read, a backend that does not admit the person) and the version that serves
  already; at the agreement it refuses with `review.object_changed` if the
  number stands for another version, another serves, or another change of the
  space is not over (`Deployer::activate_version_shown`, by the version's id,
  under the space's gate). The deployer's checks
  are one function, `Deployer::rollback_target`, which the route and the
  review share.
- **`expires_in` on the dashboard token's answer.** The exchange
  (`POST /auth/dashboard-token`) and the renewal answer the seconds the token
  has left by the Hub's clock (rounded down) beside `expires_at`; the dashboard
  counts the token's life from the arrival of the answer by it, in place of
  the five minutes it assumed (kept only for an answer that has none). The
  `Date` header is no longer owed.

### The `kubernetes` kind: the relay is the default way for a Hub outside (stage 6, 6.4-E, C85, C95)

- **Changed (upgrade note for preview users):** for a Hub outside the
  cluster `agent_route` now defaults to `relay`, and the chart's
  `outside.route` too. An entry with `api_server` or `api_kubeconfig` that
  names neither `agent_route` nor `relay_address` is refused at the load,
  with a message that says the default is now the relay, names
  `relay_address`, and says that `agent_route = "direct"` keeps the earlier
  way. A release of the chart that leaves `outside.route` out is the relay's
  and asks for its values. An entry that says `agent_route = "direct"`, and a
  Hub inside the cluster, work as before.
- `openseat-hub kubernetes outside-values` prints the relay's values by
  default; `--route direct` prints the direct ones.
- `openseat-hub check` says which route is in use; for `direct` it adds that
  the relay is the default.
- The relay's latency, throughput, a WebSocket held an hour and a replica
  deleted under traffic are measured on a one-node cluster and recorded in
  [the Kubernetes guide](./docs/kubernetes.md#what-the-relay-costs-u-e11).

### The `kubernetes` kind: the chart's content-only install for a Hub outside the cluster (stage 6, 6.4-F, C92, C93; in progress)

- **`outside.enabled` with `outside.route: direct`** installs the content
  namespace's side of the kind and no Hub: the namespace, its admission and
  network rules and the AppArmor profile's file, as with `hub.enabled:
  false`, and nothing of the Hub's workload. The chart refuses to render
  unless `hub.enabled` is `false` and `outside.hubAddresses` (addresses or
  CIDRs, IPv4 or IPv6; never the whole address space, an IPv4-mapped IPv6
  address or a network with host bits set) is not empty, and refuses
  `outside.hubAddresses` without `outside.enabled`;
  `outside.route: relay` is refused until the relay (6.4-E) is built.
- **The Hub's account** `<fullname>-hub-outside` has the content Role
  unchanged and no Role on a Hub's own pod or claim, and no token mounted;
  the content namespace's annotation `openseat.io/hub-account` names it, for
  `check`. **The base rule** admits the agent's port from
  `outside.hubAddresses` by `ipBlock` and from nothing else, and
  **`outside.hubAddresses` are added to the ranges open pods may not reach**
  (IPv4 and IPv6 lists). **Only the content volume** is made: no volume or
  claim for the Hub; the NFS rule still admits the chart's own Hub volume
  and claim, so that a move between the modes is not refused.
- **`openseat-hub kubernetes outside-values --hub-address ADDRESS...`**
  prints the chart's values for this mode from the `kubernetes` entry of the
  Hub's configuration (`--backend NAME` where there are several), and says in
  comments what the entry cannot know.
- **Documented** in docs/kubernetes.md: the mode, the token's renewal and
  the kubeconfig as the alternative, the export for the Hub's host
  (`secure`, `root_squash`, Kerberos or a tunnel), the lease (at least 90
  seconds) and `recover_lost_locks = 0` as piece 6.4-D will need them, and
  the move between the modes with the fencing of the old host. Tests:
  `tests/cluster/kubernetes/chart-outside-tests.sh` (renders, needs `helm`
  only), and a release of the mode in `chart-tests.sh` (a cluster).

### The `kubernetes` kind: several Hubs outside and the fence at the API (stage 6, 6.4-J)

- **Several Hubs outside the cluster on one PostgreSQL database** (C96 (3)).
  `hub.lock` has a scope: the installation's file, exclusive for a Hub on
  SQLite, and `hub.lock.outside` for the members outside that share one
  database, shared among them (the copy's id is in `hub.lock.copy`). Every lock probes the others' files, so a
  Hub on SQLite, a Hub inside and a member of another copy are refused,
  in either order of start. Take-over and the count of C37 work for members
  outside through the database, as inside.
- **The fence at the API.** Pods the Hub makes or adopts carry the epoch
  (`openseat.io/epoch`); a delete claims the pod first and deletes with
  UID and `resourceVersion` preconditions. The entry's `epoch_floor`
  names a ConfigMap holding the floor, raised by the Hub that starts alone
  in its copy; a joiner takes an epoch of at least the floor; a Hub below
  it, or refused by the policy with its words, stands down as the Halting
  of C104 does. `epoch_floor` is required of a Hub outside on PostgreSQL.
- **The chart's policy** (`epochFence.enabled`): `-epoch-fence` and
  `-epoch-floor-guard` with bindings, a kept ConfigMap, the extra rights
  for the Hub's account, and `kubernetes outside-values` printing the
  block. The policy's expressions were applied to a real API server
  (Kubernetes 1.37) with the account impersonated: create below and at
  the floor, claim, lowering, other changes, the guard.
- Review of 6.4-J: the policy has no rule on the epoch a pod carries
  (members of one database differ, and one must adopt the other's pods);
  admission (`hub.lock.admit`) serializes starts, so only the first Hub of a
  copy is alone and it raises the floor before the next computes its epoch;
  locks have fixed file names, the copy's id is recorded in `hub.lock.copy`
  and includes the PostgreSQL `system_identifier`; every probe error refuses
  the start; the fence's refusals are recognised by the API's own report of
  `<release>-epoch-fence` (a 403) and a missing epoch or unreadable floor is
  "try later"; a delete that cannot settle is `Unavailable`;
  `epochFence.createConfigMap` for GitOps.
- `check` reports the fence: the floor, the epoch, three dry runs, the
  policies by name, the rights, and what is not verified.
- A cluster run (one-node k3s 1.37, two members on one host, one PostgreSQL
  database, the policy on) showed the members, the take-over, the count, a
  copy refused, the fence's refusals of a create and a claim, and the
  stand-down, and `chart-tests.sh` passed in full once the fixture pods of
  its fence cases fitted Pod Security `restricted`
  ([the run](./docs/kubernetes.md#what-a-cluster-run-of-several-hubs-outside-showed-piece-64-j)).
  Not done: a second host, a physical restore, a lease lost on a real
  network; the floor is clock-based, so a host
  whose clock is far ahead stands the others down. A physical restore
  (`pg_basebackup`, point-in-time recovery, a snapshot, a promoted standby)
  keeps the `system_identifier`, so it is the same copy to the Hub: only
  `hub.lock` and fencing the host stop it.
- A Hub of 6.4-D inside the cluster is kept from members outside: a member
  outside records its use of the database (a record that every 6.4-D Hub
  refuses, C104 (4); written by members outside only), and its confirmations
  look at `hub.lock`, so that an inside Hub of another database on the
  volume ends it (exit 75).

### The `kubernetes` kind: the lock, the gate and the stand-down (stage 6, 6.4-D; in progress)

- **`hub.lock`** (C89). A Hub that serves a `kubernetes` entry takes
  `hub.lock` at the root of the data directory at the start: exclusive
  for a Hub outside the cluster and for a Hub on SQLite, shared among the
  members of a PostgreSQL installation inside it. A second Hub on the same
  volume is refused and told what the holder wrote in the file (several
  members outside on PostgreSQL are allowed since 6.4-J, below).
- **The lock is confirmed every 5 s** by a write and an fsync on its
  descriptor, timed from the moment each is issued on the boot clock. A
  failed confirmation (EIO once an NFS lease is lost) ends the Hub with
  exit status 75; a confirmation that hangs shuts the gate.
- **The 20 s gate.** Nothing that changes something begins later than
  20 s after the issue of the last confirmation that succeeded, and it is
  asked again when the work starts (a job that waited in the pool's queue).
  It covers the requests to the Kubernetes API that change something
  (probe and check pods included), the `env`, `stop`, `finish`, trust
  changes and the `hello` sent to an agent (each asked right before its
  bytes are written), and every call that makes, changes or removes
  something on the data directory, the `kubernetes` kind's tree
  operations, run logs and probe-pod directories among them. A request that
  changes something is cut at 10 s, or sooner at the end of the window; a
  read keeps 30 s. The connection of a request that timed out is dropped
  and not kept, and `TCP_USER_TIMEOUT` is set on it; requests already in
  flight are closed only by fencing the host.
- **The stand-down** (C96, C97). When an agent has seen a higher epoch, a
  Hub that holds the lock exclusively raises no epoch, ends no instance,
  deletes no pod and makes none on that backend, the probe and check pods
  included; the admin status says why.
- **Migration 38** (C94). The database records that its Hubs take the
  lock. A Hub outside refuses a database without it before it migrates
  anything, and a binary from
  before this piece refuses a database with it, so both sides of a move
  between the modes take the lock. The table is not copied by `db copy`.
  On PostgreSQL, older members that are running keep running but cannot
  restart once a member has migrated: a rolling upgrade cannot be undone.
- **`backend sweep --stop-unknown`** run offline takes `hub.lock`
  exclusively without waiting, and is refused with the holder's text. Its
  client of the cluster carries the lock's gate as the Hub's does: a delete
  begins only within 20 s of the lock's last confirmation and is cut to end
  inside them, and the word that leaves the pods waits for the gate too.
- **Letting the lock go** shuts the gate first; a lost lock ends the Hub
  after flushing its log (exit status 75).
- **`check`** reads `recover_lost_locks` (it must be 0), names each fault
  of the Hub's own mount (NFS 4.2, `hard`, `nosuid`, `nodev`, no local
  locks), shows its `sec=` and its export, states that the Hub outside must
  mount the same export root as the content volume, warns when the data
  directory is not the mount's root, and says that the lease (at least 90 s) and the
  fencing of an old host cannot be verified from here.
- **A Hub outside serves `kubernetes` entries only**: an entry of another
  kind is refused when the configuration is read.

### The `kubernetes` kind: a Hub outside the cluster by a kubeconfig (stage 6, 6.4-I, C98; in progress)

- **Two keys of a `kubernetes` entry: `api_kubeconfig` and
  `api_context`.** A Hub outside the cluster may name a kubeconfig under
  `server.keys_dir` in place of `api_server`, `api_ca_file` and
  `api_token_file` (refused beside it), and a context (the file's
  `current-context` without it). Either form makes the Hub outside.
- **The file is judged as the token file is**, at the start and at every
  request: a plain file of the Hub's user, mode 0600 or narrower, opened
  without following a link; otherwise nothing is sent. It is read again
  when it changed, so a renamed-in kubeconfig or a switched
  `current-context` is followed from the next request.
- **What is used**: the context's server, authority (required) and
  `tls-server-name`; a token, a `tokenFile`, a client certificate
  (inline or in files; a key file judged as the token file), or an `exec`
  credential plug-in of `client.authentication.k8s.io/v1` or `v1beta1`.
  **Refused, with the reason**: `auth-provider`,
  `insecure-skip-tls-verify: true`, `proxy-url`, a user name and
  password, impersonation, more than one credential, and unknown fields
  of the context, cluster, user or plug-in.
- **A plug-in** runs as the Hub's user with its input closed, a 30-second
  limit (its process group is stopped), and only `PATH`, `HOME`, its own
  `env` and `KUBERNETES_EXEC_INFO` in its environment;
  `interactiveMode: Always` is refused. Its credential is kept until its
  `expirationTimestamp` less 60 s, or until a `401`, after which it runs
  again; an ended credential is not used. Its output is never logged; its
  standard error is quoted only bounded and redacted.
- **`check` and `admin status`** show the context, the server, the
  credential's kind and its end (a token's `exp`, a client certificate's
  `notAfter`, the plug-in's `expirationTimestamp`), with 6.4-B's
  thresholds for a credential the operator renews. The JSON of a
  backend's `api_token` gains `context`, `server` and `credential`.
- **Hardening of the reader and the plug-in's credential.** A kubeconfig
  that nests lists or mappings deeper than 64 levels, grows past 1 MiB
  while it is read, or holds an alias is refused. A plug-in's credential
  is kept for the one cluster it was issued for: after a switch of
  `current-context` to a cluster that shares the plug-in's user it runs
  again. A credential that is already within the 60 s margin when issued
  is used until its end (and for at least ten seconds), not run for at
  every request. A plug-in that is cancelled, or that has finished, has
  its whole process group stopped; a cancelled run counts as a failure
  (the five-second pause). A plug-in's empty token is refused. `check`
  and `admin status` show a plug-in's last failure and a credential past
  its end as problems, and name `api_kubeconfig` where the account is
  wrong.
- New dependency: `yaml-rust2` (MIT or Apache-2.0, without default
  features), to read the kubeconfig.

### The `kubernetes` kind: the agent's first certificate is bound to its one-time value (stage 6, 6.4-C, C86)

- **BREAKING (upgrade): set `agent_image` to an image of this release.**
  The agent's certificate no longer carries its one-time value
  (`openseat:nonce:<value>`); it carries `openseat:binding:<hex>`, an
  HMAC-SHA-256 keyed with the value over a labelled input that holds the
  instance's id and the certificate's own public key (the layout is in
  docs/kubernetes.md, "The agent's first certificate, bound to its
  one-time value"). A party on the path between the Hub and the agent
  sees only a binding of the real agent's key and cannot stand in for it
  with a key of its own.
- **The Hub checks the binding at first contact**, against the key
  presented and in constant time, with the value from its own record of
  the pod, and then pins the fingerprint as before. A certificate with
  another key, value or instance, or with no binding, is refused in the
  handshake; nothing is sent to it. No message names the value or a
  binding.
- **An agent of an earlier release** (no binding) is recognised in the
  certificate check. Inside the cluster it is adopted only for a pod made
  before the upgrade: every pod made now is recorded as one whose agent
  must bind (`binds`, in the row's record of what was sent), and an agent
  without the binding is refused for it. A Hub outside the cluster
  refuses every such agent: an entry with `api_server` (6.4-B) is
  reached from outside, and the Hub then refuses an agent without the
  binding for every pod. The refusal deletes the pod with the new code
  `backend.agent_unbound`; `check`'s probe pods name it too.
- **The one-time value fails closed.** It is 128 bits read whole from the
  kernel; when the kernel gives none, no pod (or probe pod) is made, with
  `backend.runtime_unavailable`, never one with a value of zeros. A value
  that is empty, shorter than 32 hexadecimal digits or not hexadecimal is
  never accepted as bound or as an earlier agent's. A difference between
  the admitted pod and the planned one no longer shows the value.

### The `kubernetes` kind: the API from a Hub outside the cluster (stage 6, 6.4-B; in progress)

- **Three keys of a `kubernetes` entry: `api_server`, `api_ca_file`,
  `api_token_file`** (C82, C83). With `api_server` the Hub runs outside the
  cluster and reaches the API with the authority and the token of the two
  files, under `server.keys_dir`; both are required with it and refused
  without it, and every `kubernetes` entry of a Hub is reached from the
  same place. No kubeconfig is read. Without `api_server` every path is as
  before.
- **The token file is checked at each read.** It is read again at each
  request (a renewed token renamed into place is used from the next
  request), and its mode (at most 0600), owner (the Hub's user) and kind
  (a plain file) are checked each time: otherwise nothing is sent and the
  backend answers `backend.runtime_unavailable`; at the start the Hub
  refuses. The file is opened without following a symbolic link and
  without waiting on a FIFO: a link and a FIFO are refused; a token is
  replaced by renaming a new file into place. A `401` closes nothing.
- **`check` and `backend sweep` from outside.** `check` no longer refuses
  a Hub outside as "not in a cluster": it examines the backend by the
  entry's keys and adds the account (a `SelfSubjectReview`, compared with
  the content namespace's `openseat.io/hub-account`), the rights with the
  own-pod right among those refused, the token's life (warning below seven
  days, problem below one) and the clock against the API's `Date` (the
  request's time plus 2 s allowed; a request slower than a second is not
  conclusive, a warning). An annotation `openseat.io/hub-account` that
  names no service account is a warning, and the own-pod right is asked
  of the token's own account. `SelfSubjectReview` needs Kubernetes 1.28 or
  later.
- **`admin status` and `admin backends` show the token's end** of a
  `kubernetes` entry with `api_server`, with the thresholds of `check`
  (the new `api_token` of a backend); `admin status` lists a token below
  seven days, or one that cannot be read, among its warnings.
- **The one-pod rule of a Hub on SQLite (C33 (e), C81) does not apply to a
  Hub outside** (C89), at the start or in `check`, whatever pod variables
  its environment holds.
- A Hub outside records no pod and reads none of the Hub's pods, as a
  stated case.
- Not yet: the lock, the relay and the chart's install for a Hub outside
  (6.4-D to 6.4-F); the binding of first contact is 6.4-C, above. A Hub
  outside is not a supported installation yet (docs/kubernetes.md, "A Hub
  outside the cluster").

### The `kubernetes` kind: what the cluster run of 6.3-A, 6.3-B and 6.3-C found

- **The chart's Hub on PostgreSQL started.** The check of the data
  directory `sockets` refused it on the NFS volume, and on PostgreSQL a
  refused check stops the start: no replica could run on the database
  that several replicas need. A Hub whose backends are all of the kind
  `kubernetes` makes those sockets only inside pods, one pod each, and is
  no longer refused for them; `check` says nothing of them either.
- **The Hub starts with its keys from a secret.** With
  `hub.keys.existingSecret` the Hub refused its keys and stopped: the
  kubelet mounts a secret as a directory that others can write to, whose
  files are symbolic links its group can read. An init container now copies
  the keys, as the Hub's user, into a directory of mode 0700 in memory,
  which is `server.keys_dir`; the Hub's container never mounts the secret.
- **A replica no longer removes the environment another replica builds.**
  Every replica's housekeeping put right each note of a build that no
  call of its own held, so it took another replica's build under way for
  one that was cut off: the cluster run saw an environment removed just
  after it was built, and the instance's start failed (`bin/uvicorn`:
  ENOENT). A note now names the Hub process that wrote it, its member,
  and when. The note of another process is put right at once when its
  member is gone (a restarted Hub's earlier process), and otherwise only
  once it is older, by the volume's clock (the note file's time), than a
  build, its finishing and a maintenance pod may last; a build under way
  writes its note again every minute. Another process takes a note over,
  under the claims' lock, before it puts it right, and a build records
  its environment only while its note is still its own, under the same
  lock: a build that stood still while another process put it right
  records nothing, and writes nothing more into its tree (its project
  and launch scripts are written under the lock as well); a lock that
  stays busy when the record is due is waited for within the build's
  own time. A call that finds the record beside a live process's
  note uses the environment. A note of an earlier release is put right
  at once, as before. **Upgrading:** across this change, replicas are
  not upgraded one at a time, since a replica of an earlier release
  writes notes without a process and the others would put its builds
  under way right; scale to one replica first (docs/kubernetes.md,
  "Upgrading across the notes of builds with several replicas").

### The `kubernetes` kind: one pod on the Hub's SQLite file (stage 6, C81)

- **BREAKING (upgrade): the chart's claim for the Hub's own volume is
  `ReadWriteOncePod`.** An installation made by an earlier chart has a
  `ReadWriteOnce` claim, which cannot change: its `helm upgrade` is
  refused until it sets `storage.state.accessMode: ReadWriteOnce` (and,
  on SQLite, accepts the risk below) or moves the database to a new claim
  (docs/kubernetes.md, "Upgrading an installation whose claim is
  `ReadWriteOnce`").
- **The access of the Hub's own claim.**
  The cluster then lets one pod at a time mount the volume of the SQLite
  file, on the same node too; `ReadWriteOnce` kept a second pod off it
  only on another node. `storage.state.accessMode: ReadWriteOnce` is the
  operator's explicit choice where the storage cannot give one pod's
  access, and the chart refuses to render it unless `hub.extraConfig`
  holds `accept_shared_volume_risk = true` in a `[kubernetes]` table (or
  puts the database on PostgreSQL). Any other access is refused. An
  installation whose StatefulSet was made with another access is told
  so by name, since its claim template cannot change. The Hub's account
  may now `get` each replica's own claim, by name.
- **A Hub on SQLite in a pod refuses to start without one pod's access**
  (C33 (e)). It reads its own pod and the claim that holds its database:
  a claim of `ReadWriteOncePod`, or the pod's own `emptyDir`, lets it
  start; any other volume, or one it could not read, is refused with
  `storage.database_unsupported` unless the new `[kubernetes]` key
  `accept_shared_volume_risk = true` accepts the risk, and the Hub then
  warns at each start. `openseat-hub check` names the claim and its
  access, and the risk whether or not it is accepted (a problem when it
  is not). The database's path is resolved (symbolic links, `..`) before
  it is matched against the mounts of the Hub's own container; a Hub
  that finds the marks of a cluster without its pod's variables is
  refused the same way; and an API that does not answer is asked again
  for about 30 seconds before the start is refused.

### The `kubernetes` kind: Hub replicas as members (stage 6, piece 6.3-A, first part)

- **A take of a pod's row names the holder it read.** A member takes a
  row only from the member and epoch it read, and above the row's epoch
  whatever its own: a member that started before the row's holder still
  gives the agent an epoch it has not seen, and two members that read the
  same row cannot both take it.
- **A gone member's pods are another node's only once its cleaning gives
  them.** A member of the same node takes an earlier member's rows
  directly, as before. A member of another node takes them only after
  the janitor's cleaning moved them to its holder (on PostgreSQL in the
  cleaning's transaction, on SQLite in the join that cleans); a live
  member's rows are never taken.
- **The cleaner adopts what it was given, and its placement keeps or
  stops it.** The cleaning gives the gone member's pod rows to the
  cleaner under the cleaner's node name and tells which; the Hub adopts
  exactly those and gives them their places at once, as at a rejoin: the
  newest beyond the space's places are stopped with `space.over_limit`.
  What cannot be adopted at once is tried again every 30 seconds, and a
  later member of the cleaner's node takes what the cleaner left.
  Nothing is kept or stopped by a clock of its own.
- **A gone member's running run on pods is taken over** by the member
  that cleaned it: the run's row and its pod's row move together, in one
  transaction and only from the member the run names; the run's Hub
  socket is bound again and its end is watched by its new member. A run
  that cannot be moved then is offered again before the janitor would
  record it lost. A run is no longer moved from a member that drains.
- **The backend's limits are counted from every replica's rows (C37).**
  A pod's row is written in the transaction that counts the backend's
  open rows and their memory, under the space's row, its placement row
  and the backend's record, in that order on PostgreSQL; SQLite has one
  writer and counts in its writer's transaction. Two replicas starting
  at once never pass `max_instances` or `max_memory`. Builds' pods and
  maintenance pods have rows too and are counted the same way across
  replicas, so a build or a removal that needs a maintenance pod can be
  refused with `node.at_capacity` because of another replica's pods; a
  start without room makes no pod. Migration 37 adds the backend's
  record, each row's memory (filled in for the open rows from before it,
  from the pod each row records), and an index of the rows by member for
  the cleaning.
- **Live replicas share the claims of build ids as equals (C71 (2)).**
  A claim is given back under a lock of the claims' directory that
  every replica takes, so one taken again meanwhile is never removed. A
  replica makes the lock's file before its first give, and again if it
  was deleted; a lock another process does not let go of is waited for
  outside the guarded threads, at most 30 seconds, so it never holds
  them. A
  check or an emptying names its replica and keeps its claim fresh every
  minute while it runs; another replica leaves it alone until it is 15
  minutes old and gives it back only if it has not been refreshed since
  it looked.
- **Not yet:** none of this has run on a cluster of several nodes; the
  check pods of the protections and images have no row and are not
  counted (C71 (4)).

### The `kubernetes` kind: ingress and draining with several replicas behind Traefik (stage 6, piece 6.3-C; C38, C63)

What several Hub replicas behind Traefik need from the Hub. The chart
still refuses more than one replica; this is tested with stand-ins only.
See "Several replicas behind Traefik" in
[kubernetes.md](./docs/kubernetes.md#several-replicas-behind-traefik).

- **The Hub computes Traefik's cookie.** With `cluster.balancer_cookie_value
  = "traefik"` (and `cluster.balancer_cookie` naming the cookie) the value
  the Hub sets for a replica is Traefik's own: the first 16 hexadecimal
  digits of `sha256("http://<pod address>:<port>")`, from the pod the
  replica's member recorded and a fresh `get` of it, kept per pod. The
  redirect of a space on one node sets it for the holder's replica; a
  holder whose value is not known is answered with `503
  node.space_elsewhere`. The key is compared between nodes when it is set.
- **Tested through the ingress before it is used.** A replica sets
  computed cookies only once a request through the ingress to the new
  address `/.openseat-hub/node`, which answers the node's name, with a
  value that names no replica was answered with a new cookie of that name
  (Traefik keeps browsers by it), and three with the value computed for
  it reached it and none was answered so. Until then the Hub answers as
  without a cookie. The test is made again every ten minutes; a failure
  puts the replica back to before it passed. It does not follow
  `HTTPS_PROXY`.
  `check` makes the same test for every active replica (`ingress:`) and
  counts each one the cookie does not reach as a problem; its warning of
  spaces on one node says they are supported behind Traefik with it.
- **A draining replica sends new browsers away.** Traefik keeps a draining
  replica in the endpoints (its probe reads `/serving`) and still sends it
  new browsers. A draining replica keeps the browsers that carry its own
  value and sends a page request without it to an active replica, in
  turn, by a `307` with that replica's value; the loop cookie stops a
  second move. A space on one node is not moved: the slot serves it or
  sends the browser to its holder. The active replicas are read again at
  most every five seconds.
- **The chart.** `service.traefikStickyCookie` puts Traefik's sticky-cookie
  annotations on the Hub's `Service`; a name that cannot be a cookie's
  stops the install, and so does a `balancer_cookie` in `hub.extraConfig`
  that names another cookie, or `balancer_cookie_value = "traefik"`
  without it. The cookie is `Secure` unless the Hub allows cookies over
  plain http or `service.traefikStickyCookieSecure` is `false`.

### The `kubernetes` kind: the moving deadline held by the agent (stage 6, piece 6.3-B; C36)

On PostgreSQL a run on a `kubernetes` backend now has a moving deadline,
as on `systemd` and `podman`. See "Runs" in
[kubernetes.md](./docs/kubernetes.md#runs).

- **The agent holds it on its own clock.** After each heartbeat that
  succeeded the Hub sends the run's agent what is left of the deadline
  and when it sent it on its clock from boot (`confirm_run`: the run's
  id, the row's epoch, `grace_ms`, `hub_sent_ms`; the `hello` carries
  `hub_boot_ms`). The agent takes the smallest difference of the clocks
  seen on the connection, so a confirmation that comes late never sets
  its deadline later than the Hub's by more than the fastest message's
  delay; a deadline is never moved earlier. A confirmation of another
  epoch or another run, or on a connection whose `hello` had no clock,
  is refused.
- **`Armed` only on the agent's acknowledgement.** The run's record says
  it has a deadline only once an agent answered `ok`. An agent that does
  not answer within five seconds, cannot be reached, or refuses, armed
  nothing; the round is tried again after five seconds. A run that never
  had one acknowledged is `may_still_run` once its Hub is lost.
- **At the deadline** the agent writes the mark `deadline` (`stopping`)
  in the run's log directory, where the application cannot write, and
  has the launcher stop the workload (`TERM`, then `KILL` after five
  seconds), sent again until the launcher answers; the mark becomes
  `stopped`, or is removed when the workload had ended already (its
  state is for information; the Hub looks only at whether it is
  there). A workload stopped before it started keeps the mark, so its
  run ends `deadline` and is tried again. The stop is the agent's own,
  not tied to a connection's epoch. From the
  deadline on the environment is refused (`agent.deadline_came`), and a
  launcher that connects later is told to stop first.
- **The end** is `deadline` only when the mark is there and the
  application was ended by `TERM` or `KILL` (143 or 137, not for its
  memory) no earlier than a second before the time the mark names; any
  other end is the workload's own (one that exits 0 on the stop's `TERM`
  succeeded). A mark that cannot be read leaves the run's status an
  error, not a failure; when the agent's directory is gone the run is
  `lost`. A Hub that was out of contact reads the same end
  when it comes back.
- **Instances** of a space kept on one node have their deadline held the
  same way (`confirm_instance`, with the mark and the stop), so the kind
  declares `moving_deadline`, the likeness of the nodes shows it as
  setting a deadline, and the sentence of `survives_hub_restart` for
  runs says so.
- **An agent older than the Hub** does not know the confirmations: only
  its pod holds no deadline (its runs keep only the backstop), and every
  other agent is still confirmed. When a pod the Hub process asked for
  answers so, the backend says (`Backend::arms_new_instances`) that a
  new instance cannot be given a deadline until the Hub restarts, with a
  warning, so spaces on one node are refused rather than started and
  stopped at once.
- Shown with stand-ins only (the agent in tests, and pods that are
  processes of the host); not yet run on a cluster.

### The `kubernetes` kind: the Hub socket through the agent, and per-user instances (stage 6, piece 6.2-B)

- **Every instance's pod has its Hub socket, a run's included.** The Hub
  asks the agent for it with the environment, and the agent binds
  `hub.sock` in the pod's shared directory (mode 0600) before the
  application starts; the application gets its path as
  `OPENSEAT_HUB_SOCKET`, unchanged from a host. Each connection becomes a
  `hub_socket` stream on the agent's link, which the Hub opened; the
  agent opens no connection of its own and closes the application's
  after 10 seconds when no Hub carries it. It carries at most 8
  connections at once (it closes a 9th) and ends each after 60 seconds;
  the Hub's own bounds of the socket apply on top.
- **Negotiated with the agent.** The agent says in its report that it
  offers a Hub socket; the Hub asks only such an agent, and a pod whose
  agent image is of an earlier release runs without the socket, with a
  warning naming the agent's version. Nothing of it is in the pod's
  arguments.
- **The context is the link's, never the stream's.** The Hub serves the
  stream as the unit whose row the link was verified for, from the end
  of its start on; a header or anything else in the stream that names
  another unit changes nothing. A `hub_socket` stream on the link of a
  build, maintenance, check or probe pod is refused, and those pods have
  no socket.
- **After a Hub restart** the adopted instances and runs are served again
  on their sockets without a restart of their pods, a run that goes on
  included: by the member that takes the run up, from the moment it
  takes the run's row back, and never by a member of another node; their
  places are listed once for all of them.
- **Per-user instances** (`identity = "start"`) start on the kind as on a
  host, with `OPENSEAT_USER` and `OPENSEAT_GROUPS`, and keep their user
  across a restart of the Hub.
- **The cluster harness** has a stage `hubsocket` (a Hub socket bundle,
  a probe of the Hub's addresses from its pod beside a control that must
  reach them, and a per-user bundle); it has not run on a cluster yet.

### The `kubernetes` kind: a replaced Hub pod takes over at once (stage 6, piece 6.1-G)

- **Each Hub records the pod it runs in** (`member_pods`: namespace, name
  and UID, from the variables of the downward API the chart sets), once
  a `get` of its own pod answered that UID; a Hub whose variables the
  cluster does not confirm (a manifest outside the chart, a pod deleted
  while its container runs on, an API it cannot read) records nothing
  and uses no other member's pod as a proof, and says why. A
  Hub that starts in a new pod of the same name, whose runtime directory
  is new and so proves nothing, asks the cluster for the pod the earlier
  member recorded. When the API answers that no pod has that name, or
  that the pod of that name has another UID, the earlier pod is gone
  (only the API's own `NotFound` for that pod counts, not a bare `404`):
  the new Hub succeeds the earlier member at once, moves its runs,
  entries, claims and held spaces, and takes its instances with a higher
  epoch. The start log names the pod that was shown gone. Before, a
  replaced Hub on PostgreSQL waited for the earlier member's heartbeat to
  go stale and did not take its runs back, and one on SQLite ended the
  earlier member as `silent`.
- **Without that answer nothing is taken early.** An API that does not
  answer, refuses, or answers a pod of the recorded UID proves nothing:
  on PostgreSQL the new Hub waits for the earlier member's heartbeat to
  be older than `cluster.node_timeout`, as before. A container restarted
  in the same pod is still proven by the lock in its runtime directory,
  and the cluster is not asked.
- **A former Hub that still runs** (a pod deleted by force) is fenced:
  every agent refuses it from the successor's first contact on and cuts
  its open relays, on PostgreSQL the database refuses its writes (its
  member is ended), and its attempt to join again is refused while the
  successor's pod is there. On SQLite the claim's one-pod access mode
  stays the fence of the file (unchanged). The claims of build user ids
  on the shared volume, which the database does not fence, are changed
  only while the Hub's member still holds by its own account; a former
  Hub can still change one until its next heartbeat (at most five
  seconds). The stage `succession` deletes the pod by force as well.
  Tests show
  each of these with a stand-in for the cluster, on SQLite and on
  PostgreSQL; the cluster harness has a stage `succession` for a real
  cluster, which has not run yet.

### The `kubernetes` kind: runs as pods (stage 6, piece 6.2-A; C31, C36, C59, C73)

Scripts and documents run on a `kubernetes` backend: a run is one pod of
kind `run`, started record first as an instance is. See "Runs" in
[kubernetes.md](./docs/kubernetes.md#runs).

- **One directory per attempt.** A run writes in `runs/<run>/work` and
  `runs/<run>/output` on the shared volume; a retry is a run of its own.
  A start of the same run again first ends the earlier start's pods and
  removes its directories, and waits while a pod of it is still shown.
- **The end is the cluster's.** The exit code and a memory kill are read
  from the pod's status. The Hub ends a run at its time limit by its own
  clock, from the application's start, and at the startup time-out from
  when the pod was asked for, so a pull that hangs ends as a start that
  failed. Each run pod carries `activeDeadlineSeconds` (time limit,
  startup time-out and one minute) as a backstop for a Hub that is gone;
  an application that had ended by itself keeps its own end. A run the
  Hub ends is shown running until the cluster shows its pod gone. On a
  real cluster a memory kill reads as exit code 137 and is shown as a
  failure; an eviction for the pod's own storage is a failure too.
- **Finishing on a shared volume is bounded.** The walk that gives an
  environment's or a run output's directories their mode stops at the
  limits' entries and levels, and refuses the tree there.
- **Output.** The agent in the pod finishes the output (`finish` with
  `what: "run"`), lists it and makes it the volume group's to read; a
  maintenance pod does it (`finish-run`) when the agent does not answer.
  The Hub copies it within `[limits]` and compares its copy with the
  agent's list.
- **Restarts.** A run whose pod was never asked for is shown as not
  started and queued again; one whose pod was asked for is taken over by
  the Hub that starts anew. The kind's `survives_hub_restart` stays
  derived for runs, with that reason. A finished run's result is kept in
  its row and in `runs/<run>/finished.json`, and asking again gives it
  again.
- **Not offered:** a deadline that moves while the run goes.

### The `kubernetes` kind: the Hub in a real cluster for the first time (stage 6, piece 6.1-H)

The Hub ran in a one-node k3s 1.37 from the chart and both images, and
established its protections in real pods. What that showed, and what was
changed:

- **A Hub of `kubernetes` alone starts.** The chart writes one backend
  entry and no interpreter, since the Hub's image holds none; the
  configuration demanded an `[[interpreters.python]]` or
  `[[interpreters.r]]` entry unless every backend was of kind `podman`,
  and the Hub's first pod ended at once. Content of the `kubernetes`
  kind runs in `[[images]]` too, and needs none.
- **The agent starts in a pod.** It set the mode of its log directory,
  which the Hub makes as another user (mode `2770`, the volume's group),
  and ended with "Operation not permitted": no content pod had an agent.
  Its log file was mode `0600`, which the Hub could not have read. A
  directory that is there is left as it is, and the file is `0640`.
- **`network_policy` on a cluster that enforces its rules.** For an
  excluded range of one address (the NFS server's, which the chart
  writes as a `/32`) the probe tried the address after it, which is
  another machine; a pod with the network connected there and the
  protection was shown missing. The address tried now lies in the range.
- **`build-images.sh --import-k3s` leaves no tag on the node.** A pod's
  status names an image the node also holds under a tag by that tag, not
  by its id, and the Hub then shows the image as not examined. The
  import removes the tag again; `tests/cluster/kubernetes/import-image.sh`
  does the same for the image content runs in.
- **A deployment passes the kind's default `require`.**
  `survives_hub_restart` was pending for builds, so every deployment was
  refused with `isolation.protection_missing`, and pending for runs, which
  kept the Hub probing again without end. Both are derived now, as on the
  `podman` and `systemd` kinds: the pods are the cluster's and not the
  Hub's children. A build is still one call of the Hub and is not
  continued over a restart: its deployment fails, and can be repeated.
- **A build's downloads reach the package proxy.** The Hub refused every
  stream a build's agent opened for the proxy (the type was never named
  to the connection), so each download of each build failed with the
  tool's "tunnel error". A connection that is closed before it reaches
  the proxy now leaves a line in the agent's output and a warning in the
  Hub's log.
- **The admission rules are probed every five minutes.** They were probed
  once an hour, with the Hub's clean-up, and a check pod stayed as long:
  a rule removed from the content namespace still read as present after
  six minutes. The Hub runs the own clean-up of the backends whose
  instances are pods every minute.
- **An establishment takes half a minute, not two.** The cluster ends
  the container of the memory probe as a whole, its launcher too, and the
  Hub waited the probe's whole time limit for a word that could not come.
  The pod's status is read while it waits. Where the look at the status
  after that wait got no answer, `resource_limits` was left pending and
  every start of content refused; the look is tried again, and what was
  seen instead of an answer is in the reason. A backend whose instances
  are pods starts nothing while a protection is not probed, so the Hub
  now probes such a backend again while any protection is pending, and
  not only the required ones: before, it stayed that way until the Hub
  was started anew. A probe pod asks for 200 m of CPU, and a start
  deletes the check pods an interrupted start of the same Hub left.
- **The first administrator in a cluster.** `hub.initAdmin.enabled`
  installs the release with the Hub at no replica and a Job that runs
  `openseat-hub init-admin`; the one-time password is the last line of
  the Job's log. An upgrade without the value removes the Job and starts
  the Hub. The command, like every command that is not the Hub, no
  longer establishes a backend of pods: it made check pods and took
  minutes.
- **`hub.firstProcess`, `hub` by default.** The Hub's pod names no
  AppArmor profile and runs under the runtime's default, which on the
  cluster's node refused `tini`'s signal to the Hub: a Hub whose pod was
  deleted was killed, left no mark of a clean stop, and the sweep of pods
  without a row stayed shut after every restart. The Hub is now the
  container's first process by default; as such it reaps the processes
  given to it, a round after each is seen as a zombie. `tini` stays a
  choice.
- **A new database opens the sweep.** On a database that never recorded
  a stop of the backend and holds no row of it, the first Hub kept the
  sweep of pods without a row shut until it had been stopped once. It
  opens it when the first complete list holds no pod of the
  installation; any such pod keeps it shut, and a restored backup that
  holds rows is not new.
- **`check` and a mount without `nosuid` and `nodev`.** The container
  runtime (runc 1.5.3) leaves both out of the mount it makes in each
  container, whatever the persistent volume names, and `check` reported
  two problems on a sound install. It now reads the persistent volumes
  behind the claims (the chart gives `get` on the two claims and their
  volumes, each by name) and counts such a mount as a warning where the
  volume names both and the process that has the mount gains no
  privilege and has no `CAP_MKNOD`: for content pods, as this run's dry
  runs of the admission rules showed; for the Hub, as its own status
  shows. A volume without the options, one that could not be read, or
  rules not shown stay a problem.
- **`hub.command.args`** runs `openseat-hub backend sweep ...` or
  `rotate-keys ...` once in a Job with the Hub held at no replica, as
  `hub.initAdmin` does for `init-admin`.
- **The memory probe's end is waited for.** When the probes were cut
  short and the launcher said nothing (the cluster ends the container,
  launcher and all), the first look at the pod's status after the wait
  was taken as the last, and an end the kubelet wrote a moment later was
  missed: `resource_limits` was left pending ("the probe gave no
  answer"). The status is now waited for up to 20 seconds whenever the
  probes were cut short.
- The refusal of an image the node names by a tag says what to do: list
  the image by its digest and import it untagged.
- **`network.extraExcludedRanges`.** An API server reached at a public
  address was open to a pod with the network, and `network_policy` was
  rightly missing. The message names the value to set and the command
  that shows the addresses.
- **An image the node names by a tag** is refused with the tag and the
  command that removes it, at once and not after the start's wait. What
  a node reports for an image by how it came to hold it was recorded
  from the cluster (seven cases, a fixture and a table in
  docs/kubernetes.md).
- The Hub no longer warns that the lock file of its database "could not
  be given to the owner of its directory" where the directory is root's
  and the Hub is not root.
- **The harness.** `tests/cluster/kubernetes/run-all.sh` installs the
  chart on a prepared one-node cluster, makes the first administrator
  with the chart's Job, waits for the protections, publishes an
  application, restarts the Hub, deletes the space, runs
  `openseat-hub check` in the Hub's pod and the other cluster scripts,
  one line for each case and a final count; the workflow `kubernetes`
  runs it when it is started by hand and once a week. It ran to its end
  on the cluster (docs/kubernetes.md, "Running the harness"); the
  workflow has not run.
- The scripts `protections-tests.sh`, `files-tests.sh` and
  `check-tests.sh` are corrected where the cluster disproved them (how
  `admin status` shows a missing protection; the node label of the
  AppArmor profile; the wait for a binding that was put back; the
  control run of the network probe, in which an address nothing listens
  on does not open).
- **Seen on the cluster and not changed** (docs/kubernetes.md, "What a
  first cluster showed"): ten builds in a row failed with a download that
  ended with nothing said, in the minutes after the Hub had been killed,
  and the cause was not found; an image that some pod pulled by a tag is
  not examined, by design (C58).

### `openseat-hub check` examines a `kubernetes` backend (stage 6, piece 6.1-F; C42, C45, C46, C47, C54, C61, C62, C64)

- **`check` examines the backend from the Hub's pod**, with the kind's
  own probes: each admission rule by a dry run under the Hub's account,
  the protections by probe pods, the images by check pods. It probes
  every time: for this kind it takes no record of the Hub, with or
  without `--again`, so `check` beside a running Hub makes probe pods.
  It claims their user ids where the Hub does, renews a claim before
  each pod that uses it and makes no pod as an id whose claim it lost.
  It removes its pods and stores nothing: it reads the database
  read-only and writes no record, no row and no key.
  **Changed:** such an entry was reported as "not examined yet", which
  was no problem. Outside a cluster, without a database or with one it
  cannot read, the entry is now `NOT EXAMINED`, which is a problem, and
  `check` exits 1: a check that examined nothing of a backend does not
  pass.
- **What it prints beside the protections**, a section each: the
  cluster with the preview line and the cells owed; the rights of the
  Hub's account, each asked for by a review of the account's own access
  (`SelfSubjectAccessReview`), for every verb the chart gives and for a
  list of those it must not give (a right the chart does not give, such
  as reading secrets or `exec`, is a problem, and so is a review that
  could not be made). The list is of named rights, each asked by itself,
  and the line of what was refused says that it is no proof that the
  account has nothing else. It names, beside the first ones: `get`
  without a name on pods of the Hub's own namespace, `get`, `watch` and
  `create` on events, a pod's status and eviction, writing secrets,
  `get` on any namespace, the nodes' proxy, and every verb on pods of
  `kube-system` and of every namespace;
  the admission rules, with a rule that is not in force named as "the
  content namespace is not constrained"; whether admission changes a
  pod; the namespace's labels for a mesh's injection (a label that turns
  it on is a problem); the AppArmor profile, with the node
  where it is not loaded or the profile as the cause; the shared volume,
  with root squashing named when a node cannot prepare a sub-path, and
  the mount options of the Hub's mount and of the pods' (`soft`, locks
  kept locally, no `nosuid` or `nodev` are problems); the user-id
  ranges; the network rules with each attempt's control; and whether
  content starts: what the kind would refuse a start with is a problem,
  in the same words, whatever `isolation.require` names.
- **The chart gives the Hub's account one more right**: `get` on the
  content namespace's own object, by name (a rule of the role in that
  namespace), so that `check` reads its labels. Under an older release
  of the chart the labels are told as not probed, with the commands
  that give the right.
- **An answer the cluster did not give is a problem**, not "nothing
  found": a namespace or network policies that could not be read, a dry
  run without an answer, a right that could not be asked, rules of which
  no breaking pod was refused, no probe pod at all.
- Image ids are printed with 12 characters of their digest.
- **What it does not probe it says, each time**, as `not probed:`: the
  rule on ephemeral containers, the NFS preconditions (`not verified`),
  the nodes' labels, connections from nodes and from host-network pods
  to any port, the ingress's cookie, and the control run of the network
  probe with the rules removed. That run is an administrator's: with the
  namespace's network policies removed, `check` says that the run is the
  control run and counts what opened.
- A problem in these sections counts as one, as for every other kind,
  and the exit status is 1 with any. A case the cluster cannot be asked
  (a runtime class it does not have) is told as not probed and is not
  counted as an attempt that was not made.
- `tests/cluster/kubernetes/check-tests.sh` is the case for a real
  cluster. It has not been run on one. It needs `jq`, puts back what it
  changes however it ends, checks each restore and stops with
  `RESTORE FAILED` and what to do by hand where one fails;
  `check-tests-selftest.sh` tries that without a cluster. A signal that
  comes while it puts back is ignored. It puts an object back with
  `kubectl create` (`apply` only where one is there and differs) and
  compares labels and annotations as well as the `spec`. Its saved
  copies are in one directory for a release and content namespace
  (`OPENSEAT_TEST_SAVED_DIR`), printed with the command to put back by
  hand before anything is changed; a run after a kill puts back from
  them first.

### The `kubernetes` kind: builds and checks as one (stage 6, pieces 6.1-D2 and 6.1-D3; C18, C37, C49, C58)

- **One store of the user ids of `build_uids`.** The probe pods of the
  protections and the check pods of the images take their ids where
  builds take theirs: by a file `uid-<n>` in the Hub's
  `kubernetes-envs/`, written whole or not at all, whose holder is here
  `check:<process>:<what>`. A build and a check never run as the same
  id. Two Hub processes never take the same id at the same moment;
  giving ids back is safe within one Hub process only, which is what
  release 1 runs (piece 6.3 closes this for more). An id is given back when its check
  is over and a complete list of the cluster shows no pod running as it;
  the housekeeping gives back the id of a check that was given up, once
  its pod is shown gone, and never the id of a check that runs. The ids
  the Hub kept in its memory for the probes are gone.
- **A probe pod's directories** are removed once a look shows the pod
  gone, not when its delete call returned; until then the housekeeping
  keeps them.
- **A build runs in an examined image.** A build's pod names the image
  its check pod examined, must report that image's id and the AppArmor
  label an instance's pod must report, and an image that was not
  examined, is built for another platform or is not usable is refused
  with `backend.image_missing`, `backend.image_wrong_platform` or
  `backend.image_unusable`.
- **`survives_hub_restart`** stays pending for builds, and says why: a
  Hub that starts anew ends the pods a build left and removes its tree.
- Check pods are not counted in `max_instances` and `max_memory`; they
  have no row.
- **Room that comes back.** The room in `max_instances` and
  `max_memory` of a maintenance pod, or of a build's pod, that was
  deleted and not yet gone is given back by the housekeeping once a
  look shows the pod gone; it was kept until the Hub restarted, and a
  removal that kept failing could fill the backend
  (`node.at_capacity`). A build's room is given back once its pods are
  gone, also while its tree cannot be removed yet.
- **A tree waits for its maintenance pod.** A directory is not removed
  while the maintenance pod that emptied it is not shown gone:
  `remove_space` and the removal of an environment answer the error
  and are tried again. A build's tree is removed only once no pod runs
  as the build's id.
- A pod of the backend that states no user id of its own leaves every
  id of `build_uids` held until it is gone.
- The examiner's housekeeping (the admission rules, the check pods
  past their time) is done in every round, also when the rest of the
  housekeeping fails or waits.
- The test of cut lists and of an unreachable API
  (`remote_machine`) no longer rests on how soon a connection notices
  that its pod is gone, and shows that a cut list that lacks a row's
  pod closes no row.

### The `kubernetes` kind: files and environments (stage 6, piece 6.1-D3; C10, C18, C29, C30, C31, C40, C55)

- **Environments are built by build pods.** `prepare` on a `kubernetes`
  backend builds an environment in place, under `envs/<key>.<claim>`: one
  pod for each command of the restore, in the image of the key, as a user
  id of `build_uids`, with the tree and its own log directory mounted and
  nothing else. The Hub writes the project into a scratch directory
  inside the tree, reads each command's exit from the cluster, counts
  `builds.timeout` itself, and passes the output on from the log file.
  A finished environment is returned without a pod. A content type's own
  build steps are refused (`plan.tool_unavailable`), a hold for replacing
  too; package versions are not chosen on this kind.
- **Finishing.** The agent has a new request, `finish` (`what:
  "environment"`, `path`, `remove`, the three limits), answered
  `finished` with the counts or `error` with the code
  `agent.finish_failed` and a `refusal` (`content`, `limit`, `io`,
  `no_space`). It removes the build's scratch and makes stage 1's checks
  in the tree it has mounted. The Hub then reads the tree itself, no link
  followed, and compares the counts; the result is written to the pod's
  row (`remote_instances.finish`) before the pod or a directory is
  deleted. An agent that does not answer is replaced by a maintenance
  pod. `finish` for a run's output is not built yet and is answered
  `agent.finish_failed`.
- **Maintenance pods.** `openseat-agent --maintain empty <dir>` and
  `--maintain finish-environment <dir> <limits> [<name>...]` are what a
  maintenance pod runs: the agent's image as the writer's user id, one
  directory mounted, no network, no secret, nothing pushed to it. The Hub
  starts one only when it may not remove a tree itself, or when an agent
  did not finish; at most four at once and one for a space; recorded with
  the new row kind `maintenance`, compared with their plan, and deleted
  by the housekeeping when a stopped Hub left them.
- **A space's directories** are made by the Hub (`2770`, the volume's
  group) and removed by it; `remove_space` and the removal of an
  environment can be repeated.
- **A directory the node made** for a pod whose directory was missing is
  removed once that pod is deleted; one that cannot be removed is logged
  and never mounted.
- **Logs** of instances and builds are read by opening the file again
  for each look, and a symbolic link in a log's place is not followed.
- **The agent opens the application's socket without following a link**
  put at its name (S5 C74).
- **A pod is gone when a fresh look shows it gone.** After the delete
  of a build's pod or a maintenance pod the Hub looks it up by name and
  uid for up to two minutes. Until it is gone its tree and its space's
  directories stay and its user id is held; the call ends with
  `deploy.in_progress` and the housekeeping finishes the removal. The
  housekeeping now also puts right every build's note that no call works
  on, and gives back a held user id that no note names.
- **Build user ids** are claimed by a file `uid-<n>` in
  `kubernetes-envs/` that is written whole or not at all and names its
  holder; an id that a pod of the cluster runs as is not taken. A range
  that is used up refuses the build with `node.at_capacity`.
- **Capacity.** A build (one place for all of its pods) and a
  maintenance pod count in the backend's `max_instances` and
  `max_memory`, as instances do.
- **One space at a time.** Deleting a space ends a running build of its
  environment (`deploy.cancelled`) and waits for every other call with a
  pod of the space; two calls never run two maintenance pods of one
  space.
- **The finishing has a limit**: what is left of `builds.timeout` and
  ten minutes more, the start of a maintenance pod included; past it the
  build fails with `restore.timeout`. When the agent does not answer,
  the build's pod is deleted and seen gone before the maintenance pod
  starts, and the result is in the maintenance pod's row. A result that
  the row does not take fails the build. An environment the Hub may not
  remove is emptied as a build user id taken for that pod.
- **The agent says whether a relay reached the application.** Its report
  has `relay_ack: true`; a Hub that sends `ack: true` in the header of a
  `relay` stream is answered `relay_result` with `ok`, and on a refusal
  the code `agent.app_unreachable`, before any byte flows. The Hub asks
  whenever the agent offers it, so a connection to an application that
  is not there fails as refused and is no stream that only ends. Without
  `ack` the stream is as before.
- The agent refuses `.` and `..` as names to remove in `finish` and in
  `--maintain finish-environment`, and gives a mode to an entry through
  a descriptor of the entry itself, never through a link put at its
  name.
- Not run on a cluster yet. `tests/cluster/kubernetes/files-tests.sh`
  shows, on one, what the tests on one host cannot: another user id's
  closed files, the kubelet's directory, a log read on a second node, a
  pod that still writes after its delete, and the claim by a hard link.
  The environment suites pass through build pods on the tests' cluster of
  host processes; through real pods they are owed with the Hub's image.
### The `kubernetes` kind: images and protections (stage 6, piece 6.1-D2; C18, C19, C20, C28, C41, C46, C47, C49, C57, C58, C62)

- **The protections are established, and the refusal of content is
  lifted.** A `kubernetes` backend no longer refuses every start: it
  establishes its protections at its start, and starts content once no
  protection of the instances' column is pending and neither
  `fs_isolation` nor `distinct_identity` is missing. It does so with
  dry runs of pods that each break one admission rule, and with five
  probe pods of the kind `check`, whose workload is the launcher's
  `probe` mode: see "The protections, and how they are established" in
  [docs/kubernetes.md](./docs/kubernetes.md). `resource_limits` is
  partial on this kind (memory is enforced and a CPU quota is set; the
  number of processes is the node's).
- **The network.** A connection that a probe pod could not make counts
  as refused only beside a positive control: the pod with the network
  connects to the name service that the pod without it cannot reach, and
  the Hub itself connects to its own listener, to the cluster's API, to
  the other pod's agent and to an address of an excluded range. Without
  its control an attempt is not judged and the protection is pending;
  "no route" is never a rule's refusal. An excluded range in which the
  Hub connects to nothing decides nothing and is named in the note beside
  the backend's protections, as are the ranges beyond the eight a pod
  tries. `network_policy` is missing where the network plug-in enforces no
  policy; whether content starts then is the entry's `require`, and with
  the kind's default nothing starts.
- **`peer_isolation` rests on the agent's certificate**, not on the
  network: the Hub refuses another pod's agent offered as an instance's,
  and a pod that speaks to another pod's agent without the Hub's
  certificate must be answered nothing. It is present also on a cluster
  whose network enforces no policy.
- **A rule that is removed shows within five minutes.** The dry runs are
  repeated by the housekeeping. When the cluster would make a pod that
  breaks a rule, `fs_isolation` and `distinct_identity` are missing at
  once, with the reason "the content namespace is not constrained:
  whoever can create pods there can read every space's files". Rules
  that could not be probed three times in a row count as not probed, and
  both protections are pending. The API server's own refusal of a runtime
  class that does not exist is not taken as the chart's rule in force.
- **The volume's root** is probed by a file the Hub writes there
  (`.openseat-check`, which stays), not by the directory of that name,
  which exists and opens in every pod.
- **The record** of what was established carries its inputs in the
  kind's version text (the cluster's version, a digest of the Hub's
  version, the backend's entry, the network policies and the ids of the
  agent's and of every configured image, and the AppArmor label). It is
  taken at the next start only when every input is unchanged and no
  answer in it was missing or pending; the images are examined before it
  is compared, since only a pod shows an image's id. The digest is in the
  text only when the probe that was recorded answered everything by
  itself and no case of the AppArmor profile failed: the Hub keeps, for
  what a probe left pending, the state decided before, and a record made
  so after an input changed read as settled under the new inputs and was
  taken at the next start.
- **AppArmor.** A profile under which a workload cannot signal its own
  child, or under which the launcher is refused the signal that ends a
  workload, makes the backend start no content, with
  `backend.runtime_unavailable` and the reason. A failed case leaves
  `distinct_identity` pending, so its record is never taken and a Hub
  that starts again finds the refusal again. The label every pod's
  agent reports is compared with the expected one: the profile's name in
  `enforce` mode, or for `runtime-default` the label the probe pods
  recorded. A pod that reports another is `backend.pod_mutated`, before
  its environment is sent.
- **Images** are examined by a check pod that runs the launcher's
  self-test in the image. The id is the `image` field of the container's
  status, the same for an index digest and for a platform's digest;
  `imageID` is not read. An image whose programs the node cannot execute
  is `backend.image_wrong_platform`, and an image with no interpreter and
  no tool configured is unusable, since no program of it was executed and
  its platform is not verified. An instance's pod whose status names
  another id than the examined one is stopped as `backend.image_changed`;
  a status that names no image yet is waited for, at a start and when the
  Hub connects to the pod again, in both cases for the time a start has;
  then the instance is ended as `backend.runtime_unavailable`.
- **User ids of builds.** `build_uids` is now handed out one id at a
  time, never to two pods at once; the probe pods and the images' check
  pods take theirs from it, never one that an open row of a build or a
  check pod still in the cluster holds, and an id is free again only when
  its pod is shown gone.
- **The launcher's `probe` mode** has `seq` (several probes in one
  process, an answer each), `procs` (the processes the caller can see),
  `signal` (whether it can signal its own child), `stay` (a workload
  that does not act on `TERM`) and `speak` (a line of plain text sent to
  a listener, and what came back).
- **Fixed, from the review of piece 6.1-D1:** a database error during a
  start on a `kubernetes` backend counted as a crash of the application.
  Only an exit at start and a reason that is the application's count.
- Check pods have no row; the sweep of pods without a row leaves them
  alone, and the kind's housekeeping deletes one that is older than 15
  minutes, also one whose probe was given up half-way.
- The probe pods of instances and of runs are shaped as a build's (an id
  of `build_uids`, the agent's image, a read-only directory): what two
  spaces' own ids and data allow is the conformance cases' on a cluster.
- Not run on a cluster yet. `tests/cluster/kubernetes/protections-tests.sh`
  says what to run on one.

### The images for a cluster (stage 6, piece 6.1-H; C26, C41, C58, C68)

- **`openseat-agent --copy-launcher <destination>`**: what the first
  container of a content pod runs, as the pod builder already wrote it. It
  copies the launcher of the agent's image,
  `/usr/local/bin/openseat-launcher`, into the pod's shared directory:
  under a temporary name beside the destination, mode 0555, synchronised,
  then renamed, so the copy is never partial: whole, or reported as
  failed. The word asks for the mode only as the first argument. A
  destination that is anything but a regular file of the same user is
  refused, and no symbolic link there is followed; that rule is hygiene
  and no boundary, since every container of the pod runs as that user. It
  writes nowhere else, so it works as any user,
  with a read-only root file system and no capability, where the shared
  directory is writable by the pod's group. It exits 0 only when the whole
  copy is at the destination. This settles what C68 (8) left invented: the agent's path, the
  copy mode and the launcher's name stay as the pod builder had them.
- **The agent's image**, `packaging/kubernetes/agent/Containerfile`: the
  agent and the launcher, both static for musl, on no base image. The
  build fails if either has a program interpreter or needs a shared
  library, so the launcher runs in an application's image of any C
  library, or of none. An application's image needs nothing of Open Seat.
- **The Hub's image for a cluster**, `packaging/kubernetes/hub/Containerfile`:
  the Hub, `tini` and the certificate authorities on Ubuntu 24.04, as user
  10001, with the entry point and the directories the chart's StatefulSet
  expects. The image of `packaging/container` stays what it was: the one
  to try the Hub on one machine.
- **`packaging/kubernetes/build-images.sh`** builds both with podman or
  docker for `amd64` or `arm64`, compiling inside the build what git
  tracks of the workspace, and prints their image ids, which are not
  digests. With `--import-k3s` it imports them into the k3s of the
  machine and names them there by digest, so a one-node cluster uses them
  without a registry; the references it prints then are the ones for the
  chart. A build fails if a program it compiled, or the finished image, is
  not of the architecture asked for, and if the Hub does not start in its
  finished image. See "The images" in `docs/kubernetes.md`.

### The `kubernetes` kind, for services: from its review (stage 6, piece 6.1-D1; C20, C25, C35, C50, C55)

- **The operator's word does not open the sweep by itself, and is not
  carried by a backup** (C35). `backend sweep`'s permission stood in for
  both conditions of the gate and was kept in the database alone, so a
  database backed up after the command and restored later deleted every
  pod started since. Now the word replaces the mark of a clean stop only:
  a pod without a row at the first complete list keeps the sweep shut.
  And the word is one value in the database and in the file
  `sweep_allowed.<backend>` of the data directory, which a start
  compares and removes, as it does the mark. In migration 36 (not
  released) `remote_sweeps.allowed` is a text that may be null.
- **`backend sweep --list`** prints the pods without a row, each with
  its UID, its age and its labels, and changes nothing; it is the first
  step the Hub's messages and the documentation name. `--stop-unknown`
  and `--leave-unknown` name each pod the same way. The mark of a stop
  and the word are written to a temporary name, synchronized and
  renamed.
- **`openseat admin status` and `openseat admin backends` show the
  sweep** of a `kubernetes` backend: open, not judged yet, or shut with
  the reason, the number and names of the pods found without a row and
  what to run; a sweep that is shut is also among the warnings. The API's
  backend has a new optional member `sweep`. `openseat-hub check`
  reports a `kubernetes` entry as "not examined yet" and no longer as
  `backend: INVALID`: the entry does not make `check` fail.
- **What is no crash of the application is decided by the reason**, not
  by whether the pod was already deleted (§6). A cluster whose API cannot
  be reached at the create call, a pod that did not start in its time, a
  node that refuses the pod for its AppArmor profile, a pod that is gone
  and a start that was interrupted no longer count as a crash at start
  and no longer make the space back off. Where a pod may be left the
  start answers so (`openseat_exec::error::mark_start_no_crash`), and
  the dispatcher stops the instance and counts no crash.
- **The agent's 64 MiB is counted in `max_memory`** (C50). A kind
  declares what each instance takes beside its spec's limit
  (`Capabilities::instance_memory`, nothing on the other kinds), and the
  dispatcher adds it wherever it reserves and releases memory, for
  instances and runs.
- **Content is refused by name until the protections are established.**
  A pending protection does not stop a start in the set of backends, so
  the kind refuses a start itself while a protection of its instances is
  pending: `isolation.protection_missing`, "starts no content yet". The
  refusal ends when the probes of piece 6.1-D2 establish the
  protections. `survives_hub_restart` is derived for instances only; for
  builds and runs it is pending.
- **Mounts.** A bundle or a data directory of another space than the
  instance's is refused; a directory is looked at from the data
  directory down without following a link; the checks come before the
  space's user id is taken and the log's directory is made; and the
  refusal, the row's detail and the `instance.start_failed` event name
  no path of the Hub and no numeric owner, which are in the Hub's log.
  An image reference that `[[images]]` does not hold is refused, also
  one by digest.
- **`list`** fails when a row cannot be read, and no longer leaves the
  row out; a row written before its pod is `starting` for as long as
  finding pods again gives it, and no longer `lost`.

### The `kubernetes` kind, for services (stage 6, piece 6.1-D1; C24, C28, C31, C35, C39, C52, C55)

- **A Hub with a `kubernetes` entry starts**, inside a cluster. The
  kinds' factory makes the kind from its entry, with the three
  declarations only this kind may make (`location = remote`, `listen =
  tcp`, `storage = volume`). This piece is the kind for services, tried
  on the tests' cluster of host processes and not yet on a real one.
  Environments, a space's directories, runs, the probes of the
  protections and the images' check pods are later pieces: until then no
  space can be deployed to such a backend, every protection but
  `survives_hub_restart` is pending, and `openseat-hub check` says that
  it does not look at the backend yet.
- **Instances**: `start`, `stop`, `list`, `status`, `probe`, `connect`
  and `logs` through the remote kind's machine. An instance's pod mounts
  its bundle, its environment, its space's data and its log's directory,
  each by sub-path; the space's user id is the store's, from
  `space_uids`. `status` is the pod's status (the exit code, `OOMKilled`)
  and never the agent's word. Every method of the backend trait has its
  answer: moves answer `Unsupported`, `move_refusal` takes the volume's
  paths out of an error, the Hub socket is relayed, and the start record
  lasts.
- **Without `require`, a `kubernetes` entry requires** `fs_isolation`,
  `peer_isolation`, `network_policy` and `survives_hub_restart`.
- **`pod_template_file`** is read as one JSON object of at most 64 KiB.
- **A directory the Hub did not make is never mounted** (C55). Before a
  pod is asked for, each directory it would mount must be there, on the
  Hub's own mount, with the Hub's user and the volume's group; the agent
  then reports the owner, group and mode of what it mounted, and a pod
  whose report differs is deleted before the environment is sent. Both
  are `backend.volume_mismatch`. Removing the stray directory, and the
  refusals by mount options, are not built yet.
- **Each reason an instance did not start has its own error code**:
  `backend.no_capacity`, `backend.forbidden`, `backend.pod_mutated`,
  `backend.image_wrong_platform`, `backend.image_changed`,
  `backend.volume_mismatch`, `backend.listener_exposed`,
  `backend.pod_evicted`, `backend.pod_gone`, `backend.start_interrupted`,
  `backend.authority_rotated` and `backend.epoch_ahead`, beside the
  existing `backend.image_missing`. A start refused for one of them is no
  crash of the application.
- **The sweep of pods without a row has its gate** (C35). It is off after
  every start until the mark of the last orderly stop is the same in the
  database and in the data directory (`clean_stop.<backend>`), and the
  first complete list finds a row for every pod. Otherwise nothing is
  deleted, the log names the pods, and the new command `openseat-hub
  backend sweep <name> --stop-unknown` or `--leave-unknown`, run with the
  Hub stopped, says what they are and turns the sweep on for one start.
  Migration 36 adds `remote_sweeps`.
- **From the reviews of the earlier pieces.** A new connection to an
  agent is accepted only when the cluster answered what the pod is now: a
  failed look is retried with the wait of a refusal, and "no such pod"
  ends the instance as `backend.pod_gone` after the grace. An agent that
  accepts connections and closes them is connected to again with the
  same doubling wait. A pod whose record of what was sent cannot be
  written, or is larger than a row holds, is not made. Listings of rows
  no longer read the stored pod. A list whose pages were halved may have
  as many more pages, and a watch that ended cleanly starts its count of
  failures over. A maintenance pod may mount an environment's build tree.
- Online rotation of the agent authority is not wired to a running Hub:
  `rotate-keys --agent-authority` still needs the Hub stopped.

### The client of the cluster and the content pod (stage 6, piece 6.1-C; C28, C35, C42, C49, C50, C55, C56, C57, C60)

- `openseat-exec::kubernetes`: the client of the cluster's API, the pod a
  plan becomes, the comparison of the admitted pod with the planned one,
  and what the cluster's answers mean. The Hub has no kind that uses it
  yet; the `kubernetes` kind is built on it in a later piece.
- **The client** is the Hub's own, on its HTTP stack, with no new
  dependency. Inside a cluster it takes the API's address from the
  environment and the cluster's authority from the service account's
  directory, and reads the account's token from its file again at every
  request, so a token the kubelet replaced is used at once. It creates
  (also as a dry run), gets and deletes pods, lists them and a pod's
  events, and reads the cluster's version. A delete carries the UID it
  expects: a pod of another UID stays. A create is sent once, on a
  connection of its own, and never again.
- **Lists** are read in pages of 250 until the continuation ends. A list
  whose page failed, was cut, or whose continuation the API refused as
  expired is answered as not complete, never as the pods read so far, and
  so is one with a member that is no pod.
- **Watches** start from a list's version, ask for bookmarks and go on
  from the last version seen when the API ends them. "Too old" restarts
  the list in both of its forms, an HTTP `410` and an `ERROR` event with
  `410 Expired` inside an HTTP `200`; after a restart of the API server
  the watch is opened again from the last version, and where that is
  answered as too old nothing is said of any pod until a list was read to
  its end.
- **The pod** of the design's §2 is a function of the backend's settings
  and a plan: a first container that copies the launcher, the agent and
  the application under the launcher; the plan's user id with the
  volume's group; the restricted profile and a read-only root file
  system; the AppArmor profile at pod level, with the node label of its
  loading step as a node selector for a `Localhost` profile; the
  `architecture` selector; a shared directory in memory and `/tmp` on the
  node's disk, both bounded; no service account token, no
  `shareProcessNamespace`, no `fsGroup`, no `hostUsers`. Each directory of
  the volume is a mount of its own by the sub-paths the chart's rule
  admits, every directory of the application is also the agent's, and a
  plan whose mounts would lie one beneath another is refused. The agent
  has 64 MiB of memory and 100 millicores of CPU as a request, and a CPU
  limit only with `agent_cpu_limit`.
- **A base pod definition** gives labels and annotations of the
  operator's own, a priority class, a runtime class, a scheduler, node
  selection, affinity and tolerations. Everything else in it is ignored,
  `shareProcessNamespace` among it, and nothing in it replaces what the
  Hub sets.
- **The comparison.** The admitted pod may differ from the planned one
  only in the fields the API server sets by defaulting, as Step 0 listed
  them on Kubernetes 1.37, in annotations and labels others add, and in the node
  the scheduler chose. Any other field is a difference that names it: an
  added container, init container, ephemeral container or volume, a
  changed AppArmor profile, `shareProcessNamespace`, `fsGroup`,
  `hostUsers`, and a CPU limit a limit range gave the agent, which is
  reported with the limit range's annotation. Quantities are compared by
  their worth. `backend.pod_mutated` now names the fields.
- **Reasons.** Each refusal of the API has its reason: an admission rule,
  the Pod Security level, the Hub's rights and the API's own validation
  are `backend.forbidden`; a quota with no room is `backend.no_capacity`;
  anything that settles nothing is `backend.runtime_unavailable`. A pod
  that cannot be placed, whose image cannot be pulled, whose sub-path the
  kubelet cannot prepare, or that the cluster evicted is read from its
  status and its events. A pod the kubelet or the runtime refuses for its
  AppArmor profile fails with `backend.runtime_unavailable`, naming the
  node and the profile.
- After review:
  - **A pod is compared with what was sent for it, not with a pod planned
    again.** The pod as it is sent, and what its agent must report, are
    written in the instance's row (`remote_instances.sent_pod`, JSON, in
    migration 35, which is not released) with the row itself, so before
    the create call; the create call sends that object. Every later
    answer of the cluster and every report of the agent is compared with
    it, by the Hub that made the pod and by one that finds it again:
    at the create call, after the wait, before the environment and at
    every connection. A change of the settings (the agent's image,
    `agent_cpu_limit`, the AppArmor profile, the base definition) applies
    to pods made from then on, and no pod that runs reads as changed
    after an upgrade. Nothing is left out of the comparison any more:
    the agent's `--authority` arguments are compared like every other
    argument, also for a pod a Hub left behind between the create call
    and its comparison. The stored arguments are those of the pod's
    creation; what the agent trusts after a rotation is in its report and
    is compared with the Hub's set as before. A pod whose row holds no
    such record is not accepted: `backend.pod_mutated`, saying so. A pod
    that is not as it was sent is named as that before it is named as an
    interrupted start. The machine keeps no plans in memory and
    `Remote::set_plan` is gone; `Cluster` gains `planned`, and `create`
    and `differences` take what it gave.
  - A pod the cluster ended before its agent answered fails the start by
    its cause: an eviction is `backend.pod_evicted`, a node that cannot
    run it `backend.runtime_unavailable`, and a pod that exceeded its own
    memory or ephemeral storage is the instance's own end (it exited at
    its start, which counts as a crash), no fault of a node.
  - The same words as the agent's authority argument among another
    container's arguments are a
    difference. A label or an annotation under `openseat.io/` that the
    plan does not have is a difference; other keys stay another's to add.
    A difference at `spec.overhead` says that the pod's RuntimeClass is
    the cause: a class with `overhead` or `scheduling` is not supported
    (`docs/kubernetes.md`).
  - A pod of each kind has only the directories of §5's table: a bundle
    and a space's data in service and run pods, a run's directories in run
    pods, an environment under its build name in its build pod (a
    maintenance pod, §5's exception, has a space's data or a run's
    directories). No mount covers or lies inside the directory of the
    agent's programs, the shared directory or `/tmp`.
  - An image that cannot be pulled is `backend.image_missing` whatever its
    name holds: a pull is looked for before an AppArmor refusal, which is
    known by the kubelet's and the runtime's phrases, not by the word. An
    eviction "The node was low on resource" is the node's
    (`backend.pod_evicted`) also when its text says what a container used
    beyond its request.
  - The client reads an answer up to a bound: 4 MiB for one object and
    32 MiB for a page of a list, and a page beyond it is asked for again
    with half as many items. A token is sent only over TLS checked against
    the authority: the configuration has no form with a token and no
    authority. A watch that fails otherwise than as "too old" is opened
    again from the last version seen, and after three such failures in a
    row the pods are listed again. The events of a pending pod are asked
    at most once in ten seconds, for at most five seconds and two pages,
    and an answer that is not complete says nothing.
  - The agent is told to listen on `0.0.0.0`, which it reads as every
    address of both families; nothing changed, and the builder's text now
    says so. The mount options `nosuid,nodev` are the PersistentVolume's
    and are seen in the agent's report; the documentation says where.
  - Tests: the fixtures are named as what they are (the builder's pod and
    a model of the API's answers, written in this repository), with
    addresses of the documentation ranges. `chart-tests.sh` sends the
    builder's pod to a real cluster as the Hub's account and, with
    `OPENSEAT_TEST_RECORD_DIR`, writes the cluster's answers down;
    `the_pod_a_cluster_admitted_is_the_pod_that_was_sent` compares them
    once they are beside the fixtures, and says that it did not run until
    then. A certificate of the right authority for another name is
    refused.

### The Helm chart (stage 6, piece 6.1-E; C3, C14, C15, C42, C47, C49, C50, C54, C56, C57, C61, C62, C65)

- New chart `packaging/kubernetes/openseat-hub`: the Hub as a StatefulSet
  (one replica; its own block volume for what is not shared; an `emptyDir`
  runtime directory; the pod's name, namespace and UID through the downward
  API; readiness on `/.openseat-hub/serving`), the content namespace with
  the `restricted` Pod Security level and the labels against mesh
  injection, the Hub's service account with the rights of C42 and no more,
  and the claims (two persistent volumes on one NFS export, mounted
  `vers=4.2,hard,nosuid,nodev`, or claims you make).
- The admission rules of the content namespace are built-in
  `ValidatingAdmissionPolicy` objects, one validation per rule so that a
  refusal names it: user ids in the space and build ranges, the volume's
  group only, images by digest (the agent's, an allowed repository prefix
  ending in `/`, or an exact list), no service account token, no volume but
  `emptyDir` and the claim, the claim only by `subPath` under the prefixes of
  the layout, no secret in the environment, the configured AppArmor profile
  only (pod and container level, no annotation), no `shareProcessNamespace`,
  no `fsGroup` or `fsGroupChangePolicy`, no `hostUsers: false`, and, as a
  policy of its own on `pods/ephemeralcontainers`, no ephemeral container
  even for an administrator.
- For NFS without root squashing (C54): a cluster-wide rule that refuses a
  pod in any namespace with an inline `nfs` volume (or a CSI volume with a
  `server` attribute) naming the shared volume's server, and a persistent
  volume naming it other than the chart's two.
- Network policies: only the Hub's pods in, to the agent's port, nothing out;
  pods labelled `open` reach the name service and every address but the
  operator's excluded ranges.
- The AppArmor profile `openseat-content-1`, versioned, in the chart (a
  ConfigMap of its text) and `packaging/kubernetes/load-apparmor-profile.sh`
  to load it on a node and label the node; `cargo xtask` tests keep the
  chart's copy equal to the packaging file.
- `tests/cluster/kubernetes/chart-tests.sh`: installs the chart into a pair
  of test namespaces on a real cluster and shows one `PASS`, `FAIL` or `SKIP`
  line for each item of the proof, then a summary; it removes what it made.
  It has run on a single-node k3s 1.37.3 cluster with AppArmor and on a
  Kubernetes 1.37.4 API server and controller manager.
- `docs/kubernetes.md`: installing; NFS without root squashing and its
  preconditions, with the firewall rule that drops forwarded traffic to the
  server; the agent's CPU; what the network rules do not cover; loading the
  profile and labelling the nodes.
- The NFS rule is an allow-list: every inline NFS volume, NFS persistent
  volume and NFS-CSI volume is refused except the chart's two and what
  `nfsGuard.allowedOtherServers` and `nfsGuard.allowedVolumes` name. The mount
  rule admits one exact sub-path form for each directory of the layout.
  More rules: `runAsGroup`, the seccomp profile, host namespaces and
  privileges, `supplementalGroupsPolicy`, no runtime class.
- `nfsGuard.sharedVolumes`: the operator's own persistent volumes on the
  shared volume's export (`storage.mode: existing`) are admitted only with a
  `claimRef` that names the content namespace's claim or the Hub's, when
  made and at every update, as the chart's own two are.
  `nfsGuard.allowedVolumes` still admits by name alone and is for volumes
  on other servers only; a name in both lists is refused.
- `hub.requireRestrictedNamespace` (on by default): the chart refuses to
  install or upgrade the Hub into an existing namespace without the label
  `pod-security.kubernetes.io/enforce=restricted`, which only the operator
  can set. In `content.subPathPattern` one path component is now written
  `{name}`, not `N`.
- `chart-tests.sh` also shows the shared volumes' `claimRef` cases (none,
  another namespace's, re-pointed by an update, the right ones), the shape
  of the Hub's own network policy and the namespace check;
  `docs/kubernetes.md` says what `hub.networkPolicy.ingressNamespace` must
  be with another ingress controller, that other NFS-capable CSI drivers
  must be added to `nfsGuard.csiDrivers`, and two more lines of the layout
  contract (`envs/<key>`, a run's `work` and `output`).
- The Hub's checks of a data directory against a PostgreSQL database look
  for the SQLite file where `state_dir` puts it, not only in `data_dir`.
- `openseat-types`: `[server] state_dir` (where `hub.db` is; default
  `data_dir`), and the `kubernetes` entry's `apparmor_profile` (default
  `openseat-content-1`) and `agent_cpu_limit` (a Kubernetes quantity of at
  least one CPU), parsed and checked.

### The Hub's side of the agent (stage 6, piece 6.1-B; C21, C27, C28, C31, C32, C51, C52, C53, C58, C65)

- Migration 35, in both dialects and compared statement by statement:
  `remote_instances` (one row per pod the Hub asked for, written before
  the pod is made) and `member_pods` (where each Hub member runs). The
  store's `RemoteRepo` writes a row only for its holder and epoch, and
  gives a row to a new holder with a higher epoch in one step. The two
  tables are left out of a database copy. A row is changed by one
  conditional statement per purpose (`change_remote_instance`), never
  written whole: a closed row is final in SQL, a state moves only from the
  states it may follow, and a stop beside a start cannot be written over.
  The reason's code and its detail are two columns (`reason`,
  `reason_detail`).
- `openseat-exec::remote`: the Hub's side of the connection and what the
  Hub keeps of an instance, written against a `Cluster` and the records,
  with no Kubernetes in it. The Hub has no kind that uses it yet; the
  `kubernetes` kind gives it a cluster in a later piece.
- **The authority** is a P-256 certificate authority among the Hub's keys
  (`agent-authorities.json` in `keys_dir`, mode 0600, written whole and
  moved into place, read with the checks of a key file, and made only
  where no file is, so that two processes at once agree on one authority;
  a backup copies it with the other keys). It issues the
  Hub's certificate for each connection: the member and the installation
  as URI names, `clientAuth`, 24 hours by default and never more than the
  7 days an agent accepts.
- **The connection.** TCP with keep-alive and `TCP_USER_TIMEOUT`, TLS 1.3,
  yamux; `hello` is written first and nothing else is opened before the
  `report`. The agent's certificate must name the instance and, until its
  fingerprint is recorded, the one-time value; afterwards only the
  recorded fingerprint is accepted, and a changed one deletes the pod. A
  connection counts, and the fingerprint is recorded, only when the agent
  has answered. What the agent says between its report and the first
  reader is kept for that reader. An end of stream or an alert where the answer was due is
  reported as refused by the agent and retried after 5 s, then 10 s, up to
  5 minutes; a success resets the wait. A stream the agent opens of a type
  the instance's kind does not use, or before its answer, is refused
  without ending the connection.
- **Epochs.** Each Hub process takes an epoch above every stored one and
  above its wall clock in milliseconds, so a database restored from an
  older copy still gives an epoch the surviving agents accept. A row of a
  member that is gone is taken with the new epoch; the earlier holder is
  answered `agent.epoch_lower` and stands down for good. A holder that is
  answered so while the row is still its own takes the row again above
  the epoch the agent names (`highest_epoch`); an epoch more than a day
  ahead of the clock ends the instance as `backend.epoch_ahead` instead.
  The first such raise is followed by a connection at once; an agent
  that refuses that one too is asked again after the wait of a refusal.
- **Renewal.** At two thirds of its certificate's life, and when the
  signing authority changes, a new connection is opened under a new
  certificate; new exchanges go to it and the old one closes when its
  last exchange ends, or at its expiry. A request that waits for its
  answer and a stream that is being opened count as exchanges, and an
  exchange that meets a connection just closed is made once more on the
  current one.
- **Record first** (§6): the row is inserted as `creating`, `asked_at` is
  set immediately before the create call, a create whose answer is lost
  is looked for by name, the admitted pod and the agent's report are
  compared with the plan before the environment is sent, the pod is read
  and compared again after it was waited for and immediately before the
  environment (a container added meanwhile ends it as
  `backend.pod_mutated` with nothing sent), and an environment above
  1 MiB is refused before anything is made. An instance that is ended
  for a reason is recorded as `stopping` with the reason before its pod
  is deleted, so a delete that fails is finished by the next look. A stop
  tells the agent, stores the exit status from the cluster's own report,
  deletes the pod with its recorded UID as a condition and closes the
  row; with no acknowledgement within the grace plus 10 seconds the pod
  is deleted. Finding pods again concludes nothing from a cut or failed
  list, closes a row whose pod is gone by `get` and by a complete list,
  and deletes a pod with no row only after two complete lists apart;
  this last sweep is off unless the kind turns it on (`sweep_orphans`),
  until the gate of C35 exists (piece 6.1-D1). A
  pod whose agent was never handed the environment, found by another Hub,
  is ended as `backend.start_interrupted`: the environment was only in
  the memory of the Hub that began the start.
- **Messages.** The agent's error codes each have their consequence in
  one list (`agent_fault`); `exec_failed` with `ENOEXEC` is
  `backend.image_wrong_platform`, and `ESTART` and `ESTARTTIMEOUT` are
  `backend.runtime_unavailable`, not the image's fault; `ended` is a hint
  to read the pod's status; a `listener` ends the instance as
  `backend.listener_exposed`; a `signal_refused` is logged and kept with
  the connection's status.
- **Rotation of the authority** (`remote::rotation`), three steps that
  can each be repeated: make the new authority and send it to every agent
  that answers; sign with it once every open instance has confirmed it;
  drop the old one once every open instance has a connection under the
  new one, over that connection. A step that is refused names the
  instances; `replace` deletes their pods as a redeployment does, `now`
  ends the exchanges still open on the old authority's connections, and
  `compromised` always makes a new authority, drops every earlier one
  and replaces every instance of the backend that is not shown to trust
  the new one alone. The agent names the authorities it trusts in its
  `report` and in its answers to `trust_add` and `trust_drop`; the Hub
  compares them at every connection, ends a pod that holds one it did
  not give as `backend.pod_mutated`, and step 3 names (and with
  `replace` replaces) every instance that did not confirm the drop. The
  agent changes its authorities only for a connection whose own
  authority it still holds, in one step with the drop that closes the
  others, so nothing is added by the holder of a dropped authority; and
  step 3 and `compromised` end by asking each agent what it holds over a
  connection made for the question, not by the answer to the drop. Only
  fingerprints (64 lower-case hexadecimal digits) are heard from an
  agent, and only those the Hub gave are written to a row. A pod is
  deleted only by the holder of its row: an end decided on a row that
  another holder took meanwhile deletes nothing. The
  steps count the open rows of every backend and member; a row of
  another is never replaced, and refuses the step.
- `openseat-hub rotate-keys --agent-authority 1|2|3 [--replace] [--now]`
  and `--compromised`: the same steps on the keys directory, with the Hub
  stopped, allowed by what the database records of each open instance; a
  Hub that starts brings each agent to the keys. Step 3 run again names
  the instances that have not confirmed the drop. `--compromised` makes
  a new authority, keeps no earlier one, and records every open instance
  as ending (`backend.authority_rotated`) for the Hub that starts to
  delete. Without a cluster client in the Hub, `--replace` names the
  instances it cannot restart. Without
  the new flags the command adds a secret key as before.
- A test-only **host-pod kind** (feature `host-pod` of `openseat-exec`):
  the agent and the launcher as processes of the host under a cluster
  that can refuse, lose an answer, cut a list or be unreachable. The
  neutral lifecycle cases pass on it with the rows in memory, in SQLite
  and in PostgreSQL; a crash at each point of a start and of a stop ends
  in at most one pod and exactly one row.

### The agent's network side (stage 6, piece 6.1-A1; C27, C28, C32, C49, C51, C52, C53, C55, C62)

- New crate `openseat-agent`: the agent of a content pod, as a library and
  the binary `openseat-agent`. It listens on one port (7443 in a pod) for
  TLS 1.3 only, both sides with certificates. Its own key and certificate
  (P-256, two URI names: the instance and the one-time value) are made in
  memory and never written; the binary makes itself not dumpable before
  anything else.
- The Hub's certificate is accepted only if an authority the agent holds
  issued it, it is valid, it has `clientAuth`, one member name, and the
  agent's installation id. Authorities are added and dropped while the
  agent runs (`trust_add`, `trust_drop`); dropping one closes every
  connection its certificates opened, and a connection is closed when its
  Hub certificate expires.
- yamux over the connection (the libp2p crate, whose streams keep their own
  buffers), the control stream first, one JSON frame per message of the
  design's table. A connection counts only when the agent has answered the
  first message (`hello`, answered by `report`); a stream opened before
  that gets no answer. The agent keeps the highest epoch: a lower one is
  refused for good, and a higher one closes every lower connection at once,
  cutting relays in flight.
- The relay carries HTTP, streams and WebSockets to the application's Unix
  socket, and offers a loopback port for a build's package proxy, each
  connection a `proxy` stream to the Hub.
- The first-contact report gives what the agent runs as (user, groups,
  capabilities, no-new-privileges, seccomp, AppArmor label and mode,
  read-only root, architecture) and every mount with its owner, group and
  mode. `/proc/net` is read every 10 seconds and each listening socket
  beyond loopback, other than the agent's own port, is reported as a
  `listener` message.
- The agent's side of the launcher socket: mode 0600, exactly one
  connection and only before the environment is handed over, every other
  closed at once. The environment goes to the launcher over the socket and
  is on no file; `stop` and its `stop_result`, `started`, `exec_failed`,
  `signal_refused` and `ended` are passed on, and the output is written to a
  bounded, rotated log, synced once a second.
- `openseat_shim::wire`: the frames of the launcher socket, shared with the
  launcher (6.1-A2), in blocking form. The shim may depend on `rustix` and
  `nix` only, so its JSON is written by hand.
- `openseat_agent::testkit`: the Hub's side for tests (an authority, Hub
  certificates with faults, a client that asserts what the agent sends in
  each refusal case). New dependencies: `yamux`, `tokio-util`,
  `x509-cert` and `time`, with `openseat-agent` added to `cargo xtask
  check-deps`. `finish` answers `agent.finish_failed` and `confirm_run`
  answers `agent.not_ready` until the pieces that use them.
- The epoch fence covers `env` and `stop`: both wait for the launcher under
  their connection's token and commit only while that connection is still
  of the highest epoch (the same lock as the admission of a higher epoch),
  so an environment pending on a lower epoch is never delivered. The
  environment may be 1 MiB of raw values (the environment file's limit); the
  launcher-socket `env` frame and the Hub's `env` message may be 2 MiB,
  every other frame is unchanged. A larger environment is refused with
  `agent.bad_message` and does not use up the hand-over.
- Bounds: handshakes that have shown no certificate have a small pool of
  their own (3 s, per source address and in all), authenticated connections
  have slots of their own; a build's proxy connections are capped well below
  the streams of one connection, a surplus fails alone, and with no Hub
  connection a proxy connection waits (120 s by default) for one. The
  report lists at most 64 listening sockets and 256 mounts and counts the
  rest; a notice that was missed through lag is sent again. The agent's own
  listening socket is excluded by inode, not by port. A Hub certificate
  valid for more than 7 days is refused. TCP_USER_TIMEOUT is 90 s beside
  keep-alive. The log is written by a thread of its own, the log directory
  is mode 0700, and the rotation is a placeholder until `openseat_shim::outlog`
  (6.1-A2) replaces it. A full pool of unauthenticated handshakes gives way
to a newcomer (the oldest is cancelled; IPv6 sources count by /64); more
`env`/`stop` requests than the four a connection runs at once are answered
`agent.not_ready` at once; the agent counts a connection's streams and
refuses its own open at the limit; the launcher socket refuses `env` and
`stop` frames at the header.

### The launcher side of the agent (stage 6, piece 6.1-A2; C26, C30, C36, C49, C53, C58)

- `shim exec --socket <agent.sock>` is the launcher of a content pod: it
  connects once to the agent (retrying up to `--agent-wait`, 300 s by
  default), takes the environment from the agent's `env` frame and keeps it
  nowhere else, starts the workload with the signal, sweep and watch code of
  the `podman` kind's `exec`, passes its output and errors as `out` frames,
  and ends with the workload's status after an `ended` frame. `--env`,
  `--log`, `--exit` and `--deadline-file` are not taken with `--socket`;
  without it `exec` is unchanged. The launcher marks itself not dumpable.
- A `stop` frame (C53) sends `TERM` to the workload's group and, as the
  first process of the container, to every other process; `KILL` follows
  when the grace has passed. The answer, `stop_result`, says whether each was
  sent, whether the workload ended, and every signal the system refused. A
  refused signal (`EPERM`, a profile without the rule for signals among a
  container's processes) is also sent as `signal_refused` each time and
  said on the container's output, so the cause is visible. If the socket
  closes, the launcher goes on and drops the output; it does not stop the
  workload by itself. Its own `--deadline` and `--watch` work as in `exec`.
- A command that cannot be executed is `exec_failed` with the kernel's
  answer by name: `ENOEXEC` for a binary of another architecture (C58),
  `ENOENT`, `EACCES`. The program is searched in `PATH` and run with
  `execve`, so the C library's fallback to a shell cannot hide it.
- The library gains what the agent uses: `outlog` (the instance's log in the
  agent's own directory, bounded and rotated as S4 C96 says, cut with one
  line for a build or a run, synced once a second, and the same cut for the
  pod's own output), `deadline` (a run's deadline as time left on
  `CLOCK_BOOTTIME` from the last confirmation, and the mark `deadline`),
  `finish` (the finishing checks of stages 1 and 2a, with the list of a
  run's files and sizes, and a typed refusal kind), `layout` (the shared
  directory and the agent's own, and the check that the second is not
  reachable from the application's container). Nothing is written through a
  link or followed.
- Reporting is by one writer thread and a bounded queue. When the agent does
  not read output for 5 s the launcher drops only `out` frames, counts the
  bytes, and says one line (in its own output and as an `errors` frame) when
  sending goes on; `stop_result` and `signal_refused` go before queued
  output, are never dropped and have no timeout, and the read half of the
  socket is never closed, so a `stop` works after any stall. The connection
  is closed for writing only when a write fails. The output log syncs
  without holding the lock that appends take.
- `signal_refused` and `stop_result.refused` carry `EPERM` or `EACCES`: AppArmor
  answers a denied signal with `EACCES`.
- `stop_result` is truthful: `term_sent` and `kill_sent` are true only when a
  process was sent that signal (not merely not refused); a stop that comes
  after the workload ended is answered `{false, false, true}`. Each signal is
  sent once (as the first process of the pid namespace one `kill(-1)`;
  otherwise one `killpg`, and the first process only if it left its group).
- The start reports its own failures: a helper that dies or fails before
  `execve` (or does not answer in 60 s) is `exec_failed` with `ESTART`,
  `ESTARTTIMEOUT` or the failing call's errno, never `started`. `ESTART`
  and `ESTARTTIMEOUT` are the launcher's own start faults, not faults of the
  image.
- A `stop` that comes before `env` is answered `stop_result{ended: true}`
  and then `ended{code: 143}`, the chosen mark of a stop that found nothing
  to stop. A grace longer than one hour is capped to one hour, and the
  launcher says the capped value. The values of the environment held by the
  launcher are overwritten after the start (the wire reader's frame buffer
  and the standard library's copy cannot be reached).
- `packaging/kubernetes/openseat-content-1.apparmor`: containerd v2.0.4's
  default profile for containers (the daemon's profile rendered as
  `unconfined`; the rules for `runc` and `crun`, which the runtime's own
  `TERM` and `KILL` need, kept) with two deliberate changes: `abi <abi/3.0>,`
  (containerd's own text has none; it makes signals mediated whatever the
  parser's default, and needs `apparmor_parser` 3.0 or later: the 2.13 of
  Ubuntu 20.04 and Debian 11 rejects it, and the node is then not labelled)
  and ONE added rule for signals among the
  processes of the label `openseat-content-1//&unconfined`. The rule for
  tracing is not widened. A test compares the text line by line with
  containerd's rendering. The host test `host_launcher_apparmor` loads it
  and shows the cases of C49 on a machine with AppArmor, after a control
  that shows that signals are mediated; it is skipped by name where
  `OPENSEAT_SKIP_HOST_TESTS=1`.

### The trait for a remote kind (stage 6, piece 6.0-A; C21, C22, C23)

- `Backend::connect` and `DynBackend::connect` return a boxed duplex byte
  stream (`openseat_exec::BoxStream`) in place of a `UnixStream`. The
  `process`, `systemd` and `podman` kinds and the fake kinds wrap their
  socket; the `Scripted` test backends of the dispatch and deploy tests
  follow. Behaviour is unchanged.
- `HubSocketPlace` is an enum: `Local { dir, peer_uid }`, as before, or
  `Relayed`, which names no directory and no user and for which the Hub
  binds nothing. The Hub socket server has a second entry,
  `HubSockets::serve_pinned`, for a stream and the instance its connection
  was pinned to: the instance's context serves it, a stream cannot name
  another, and an instance with no relayed socket is refused. A socket on
  the Hub's host still admits only the space's user.
- `check_declarations` takes the backend's kind. `location = remote`,
  `listen = tcp` and `storage = volume` are accepted as a set, with
  `capacity = own` and `file_work = workload`, for the kind `kubernetes`
  only; each alone, and every other kind, is still refused by name.
- `openseat_exec::fake_remote`: the `process` kind behind a relay with the
  remote declarations and a relayed place, which passes the neutral
  `lifecycle`, `protections` and `runs` cases through the boxed stream.
- `kind = "kubernetes"` and its entry keys (`namespace`, `volume_claim`,
  `agent_image`, `architecture`, `space_uids`, `build_uids`,
  `image_pull_secrets`, `pod_template_file`, `start_timeout_floor`, and
  the required `max_instances` and `max_memory`) are read and checked. A
  Hub with such an entry does not start yet: the kind is built by a later
  piece of stage 6. The default of `require` for the kind (design §1) is
  applied by piece 6.1-D1, with the kind. A `kubernetes` backend must
  declare the whole remote set, and two entries may not share a namespace.

### The shim's library holds `exec`, `signals` and `sweep` (piece 6.0-B)

- The shim's modes `exec` and `relay`, the signal handling and the reaper
  moved from the binary into `openseat-shim`'s library, with their tests
  and no change of behaviour, so that the Kubernetes agent's launcher can
  be the same code (C26 of the stage 6 design). The binary is a thin user
  of the library.

### R document fixtures refreshed; the other browser programs choose a browser

- The lockfiles of the R document fixtures (`quarto-r`, `rmarkdown` and the
  params fixtures) hold the packages an empty library gets from Package
  Manager's latest snapshot, as those of the plumber and Shiny for R
  fixtures do (renv 1.0.3 hashes, R 4.3.3 kept).
- `g5.cjs` and `saml_keycloak.cjs` start their browser through
  `common.cjs`, so `OPENSEAT_TEST_BROWSER` (chromium, firefox, webkit)
  applies to every browser program. Names that resolve to this machine are
  given one by one (Firefox maps no wildcard); WebKit is refused where names
  are needed (those tests are skipped aloud there). The certificate switch
  of `saml_keycloak.cjs` stays Chromium's; the other browsers ignore certificate errors there. Two
  assertions of the host-mode test took Chromium's behaviour for granted (a
  closed window throws; the console names the framed address) and now accept
  Firefox's.

### Isolation check of the host tests, and the `tar` entry (C156, C167)

- A unit test fixes that the root of the Hub socket directories
  (`Layout::hub_socket_root`) follows the namespace's runtime directory.
  The directory `h/u1` that the end-of-run check found under
  `/run/openseat` was not made by a test or by the product: it is made, as
  the installed Hub's user, by section Z of `tests/research/podman-step0b.sh`
  (a rehearsal of the installed layout); it is not part of the host tests.
- `docs/troubleshooting.md` names the effect of `RestrictSUIDSGID=yes` on a
  GNU `tar` that needs `openat2` (Ubuntu 26.04) and the way round (C167).

### A namespace for the systemd kind: host tests beside an installed Hub (C156)

- New key `isolation.namespace` (absent by default; 1-8 small letters or
  digits, starting with a letter; checked when the configuration loads).
  With it every name of the systemd kind derives from the prefix
  `openseat-ns-<namespace>` instead of `openseat`: the units
  `<prefix>-i-`, `-r-`, `-b-`, `-p-` and `-n-`, the deadline timers
  `dl-<prefix>-...`, the unit users `<prefix>-u<id>`, the runtime
  directory `/run/<prefix>`, the directory of network namespaces
  `/run/<prefix>-netns` and the helper's socket
  `/run/<prefix>-helper/helper.sock`. Without the key every name is what it
  was, byte for byte. The key is for tests and is in `hub.toml.example`
  commented; the package's units, socket, tmpfiles and configuration are
  unchanged. The key is not part of the helper protocol and not compared
  between the nodes of a cluster (it names this node's units).
- The helper owns exactly one prefix, the one its configuration names: it
  refuses another prefix's unit names, and lists, stops, gives a deadline
  to and sweeps none of another's units. It refuses to start when the
  socket it is to serve is not its prefix's. Its option `--run-dir` is
  removed: the runtime directory follows from the prefix. Another
  installation's account records are foreign, its `<id>.user` links are
  neither replaced nor removed, and `restore-accounts` holds the space of
  an id that another installation's record holds. `openseat-hub check`
  names the namespace and its names when one is set.
- `scripts/host-tests.sh` runs in the namespaces `t` and `hostile`, with the
  user `ostest-hub` for the tests' Hubs, and no longer refuses to run while
  the packaged services are active: it stops, resets and empties only
  `openseat-ns-*` units and its own `/run` directories, takes user id ranges
  outside an installed `isolation.uid_range`, and fails if the units of the
  default prefix (with their InvocationID) or the entries of `/run/openseat`
  changed during the run. The host tests' support code takes the socket
  and runtime directory from the configuration, refuses one without a
  namespace, and has no default configuration file.
- A lint (`cargo xtask check-kinds`) allows the literals `openseat-i-`,
  `openseat-r-` and `openseat-b-` only in the types' naming code and the
  code of the backend kinds.

### Dashboard: Firefox and WebKit (DB-21)

- The dashboard's browser tests run in Firefox and WebKit as well as
  Chromium: `OPENSEAT_TEST_BROWSER=chromium|firefox|webkit` (default
  chromium) chooses the browser; a weekly workflow runs the other two.

### Dashboard: nodes drained by a review (DB-38)

- The Nodes screen shows a node's state in words: since when it drains
  (`drained_at`, new in the node's answer), its deadline or that it has none,
  whether nothing is left on it, and the versions it lists and cannot start
  (`unavailable_versions`, new in the node's answer, with the space, the
  number and whether a newer release wrote what this one cannot read).
- A new strong review kind `node_drain` (an optional `deadline`): an active
  node has a **Drain** button, shown only where there is another active
  node. The review's page names the node, the deadline and what draining
  does, and its agreement makes the drain of `POST
  /api/v1/admin/nodes/{name}/drain` with the route's own guards and words
  (`node.not_drainable`; a node that drains already, or is not active, is
  refused at preparation with `node.not_drainable`). A node that is another
  start of its name, or was drained by another in between, refuses the review
  (`review.object_changed`).

### Fix: a restart right after an activation on PostgreSQL

- On a database of a cluster a restart no longer fails with
  `node.at_capacity` when it comes right after a deployment, a rollback
  or a stored change of settings. Such a write raises the space's `wanted`
  number after the instance was started, and the node's spec keeps the old
  number until its next poll; the restart reused that spec, its claim was
  refused as stale (C99), and the refusal ended the restart as a host
  without room. The restart now starts its instance from the spec built
  again from the database, number first (C144(2)). A single Hub on
  PostgreSQL met it in `e2e_fastapi`; the deployer's test
  `a_restart_right_after_an_activation_claims_with_the_number_the_activation_wrote`
  shows it on both databases.

### Clean-up: three leftovers of the cluster work

- The store's join rule "alone" (`JoinRule.alone`) and its refusal
  `JoinRefused::NotAlone` are removed, with the conformance checks that
  tested only them. The Hub has not used the rule since C165, and SQLite
  still ends every earlier member on a join.
- The `specs` list that a node published with its heartbeat (C160(2)) is
  removed: nothing read it since C166. It is a part of the published text,
  not a column, so no migration; a node of the release before still
  publishes it and the reader ignores it.
- The PostgreSQL test of sixteen claims without the placement lock is
  deterministic: it holds each claim after the read of the entries, not
  before it.

### 5.2e2 (last change): several members in a release build

- The rule "alone" (C90) is removed: the joining transaction is passed
  `alone = false` in every build, so a build with default features admits
  several members on one database, as the cluster guide describes. The
  test of 5.2a2 that expected a second member to be refused, and the test
  of a silent first member that left with `storage.database_in_use`, are
  removed with it. `three_nodes_on_one_database_are_all_active_and_each_lists_the_three`
  runs in every build and is the proof that three members join without a
  test feature.
- The build feature that let tests admit several members is removed from
  every manifest, workflow, script and document. Its three test hooks (the
  stand-in storage layer `OPENSEAT_TEST_STORAGE_LAYER`, the extra lines for
  the mount table `OPENSEAT_TEST_MOUNTINFO`, and the knob that lets a node
  run without a deadline, now `OPENSEAT_TEST_ONE_NODE_WITHOUT_DEADLINE`) are
  read only by a build with the new test-only feature `test-hooks`, which
  no release has: `scripts/build-release.sh` and `scripts/build-image.sh`
  refuse a Hub with its marker (`OPENSEAT-TEST-HOOKS-BUILD`), as for
  `test-serial`, and `cargo xtask check-deps` refuses a normal dependency
  that turns it on. The cluster tests build with `test-hooks`
  (`test-hooks,test-serial` for `cluster_upgrade`).
- What a start puts right follows the database, not the build: on SQLite,
  where the lock on the database file keeps the Hub the only member and no
  janitor exists, a start takes the work of every earlier row whatever its
  node name (a container created again under a new host name no longer
  leaves its runs `running` for good); on PostgreSQL the work of ended
  members of other names is the janitor's. The unreachable code of the
  rule "alone" is removed from the Hub (`ALONE`, the 35 seconds' wait, the
  check's and `check --upgrade`'s answers about it). The store keeps the
  rule as a primitive that its own tests use.
- A second Hub on a SQLite database is refused with `node.name_taken` (the
  runtime directory of the first) or `storage.database_unavailable` (the
  same file with a runtime directory of its own); the documents say so.
- A cluster test program skips cleanly in a build without `test-hooks`
  (the harness's nodes are started with the knob that a release does not
  read).
- The documents no longer call clustering a preview. The lines marked "two
  hosts" and the host-level tests were not run for this release; they are
  listed in [docs/cluster.md](./docs/cluster.md).

### C166: the spread of a minimum waits for every member that can start

- A claim for a space's minimum, by a node that holds more of the space's
  instances than another active, not draining member, is refused for the
  first 30 seconds when that member can start instances: it publishes
  `can_start` and does not name the version among those it cannot start.
  Whether the member already has the space's spec no longer counts (C166,
  replacing that part of C160(2)). A member gets the spec only at its own
  look or a request, a look and a heartbeat after the others, so one node
  could take two places of a minimum of three on three nodes and the third
  never got one.

### 5.2e2: the database restarted and failed over (tests)

- Tests only. `tests/cluster_database.rs` restarts the database under load
  (each node's entries, leases and runs agree with it afterwards), fails over
  to a standby (a base backup streaming from the first server with
  synchronous commit; the first is crashed, the standby promoted and the
  relays moved within 30 s: no failed request, no member ended, no
  acknowledged write missing in a sweep of every table's ids), and fails over
  to a server whose clock is two minutes ahead with one node stopped 20 s
  before (its runs are not `lost` before the wait has passed on the test's
  clock). The harness gained a standby, a crash, a promotion and relays that
  can be led to another port. The program needs `pg_basebackup` and
  `pg_ctl` beside the server's programs, and `libfaketime` for the third
  test; `OPENSEAT_REQUIRE_CLUSTER=1` makes a missing one a failure.

### 5.2e2 (first part): upgrades across one release

- Each migration is recorded with the serial of the release that added it
  (`0034_release`). A database is refused only when it holds a migration of
  a release more than one ahead of the binary (C13); a node of the release
  before that restarts after the first node migrated starts and serves.
  The joining check and `check --upgrade` use one comparison. The
  guarantee starts with the release after this one: the release before
  refuses schema 34, so the step onto this release is not rolling, and going
  back from schema 34 to it is refused (restore the backup). The tests stand
  in for the release before with a build of this tree of a lowered serial.
- The settings of a space keep, when the Hub writes them again, the fields
  that a newer release wrote and this one does not know, at every depth.
  Requests, the project file and the configuration stay strict. See
  [docs/upgrade.md](./docs/upgrade.md#a-rolling-upgrade-across-one-release-stage-5-piece-52e2).
- `openseat-hub check --upgrade` says in advance whether the binary could
  join the cluster, whether the database holds migrations it does not know
  or that are too new, and which migrations a start would apply.
- A test build (`test-serial`, never in a release) takes the release serial
  from `OPENSEAT_TEST_SERIAL`; `tests/cluster_upgrade.rs` uses it as the
  previous release. The release scripts refuse a Hub built with it.
- Still to come in this piece: the removal of the rule "alone" and of the
  feature that let tests admit several members.

### 5.2e1: the supported balancers (ALB and Traefik), sticky sessions

- The supported balancers of a cluster are an AWS Application Load Balancer
  first and Traefik v3; HAProxy and open-source nginx keep example
  configurations in [docs/cluster.md](./docs/cluster.md#the-supported-balancers)
  and are not tested. The guide quotes a reference ALB configuration
  (`tests/cluster/alb/openseat-alb.json`: target group with HTTP/1.1, health
  check `/.openseat-hub/ready`, duration-based stickiness, listener rules)
  and Traefik's two files (`tests/cluster/traefik/`: sticky cookie, health
  check, forwarded headers, WebSockets), exactly as the files are; a test
  keeps them identical.
- The model is sticky sessions: interactive content runs on any node, the
  balancer's own cookie keeps each browser on one member, and work that must
  happen once for the whole cluster belongs in a scheduled job or script
  ([Sticky sessions and scheduled
  jobs](./docs/cluster.md#sticky-sessions-and-scheduled-jobs)). A space with
  `capacity.nodes = "one"` is not supported behind ELB or Traefik, whose
  cookie the Hub cannot set; leave `cluster.balancer_cookie` unset there.
- `openseat-hub check` of a cluster (PostgreSQL with more than one member
  that is not ended) warns when a space sets `capacity.nodes = "one"`, or
  `defaults.capacity.nodes` is `"one"`, and points to that section. A
  content type's own `nodes` is not read by it.
- Tests: the cluster harness's balancer has an ALB-like mode (its own opaque
  `AWSALB` cookie that a node cannot move, a health check on
  `/.openseat-hub/ready` for which a `404` as a `503` takes a node out and
  moves its sticky browsers, ALB's forwarded headers), and
  `tests/cluster_balancers_alb.rs` runs spaces on any node behind it;
  `tests/cluster_balancers_traefik.rs` runs a real Traefik (the binary named
  by `OPENSEAT_TRAEFIK`, or `traefik` on the `PATH`; skipped with a message
  without one) with the documented files in front of the nodes.

### 5.2e1: `server.forwarded_host`

- New setting `server.forwarded_host` (boolean, default `true`). When
  `false`, the Hub (and the proxy) ignore `X-Forwarded-Host` from every peer
  and route by the `Host` header alone. Set it to `false` behind an AWS
  Application Load Balancer, which passes a client's own `X-Forwarded-Host`
  on untouched; Traefik drops the client's and sets its own, so the default
  is safe there. `openseat-hub check` shows the setting next to the trusted
  proxies, and its warning for a space that needs one node reads differently
  when `cluster.balancer_cookie` is set.
- The Traefik files now redirect `web` to `websecure` and set `secure` on
  the sticky cookie.

### 5.2e1: readiness and draining a node

- `openseat admin nodes drain <node> [--deadline 30s]` and `POST
  /api/v1/admin/nodes/{name}/drain` (administrators only) drain an active
  node. A draining node answers `404` on `/.openseat-hub/ready` and `200`
  on the new `/.openseat-hub/serving`; a node that is not active, or whose
  database has been away longer than `access.max_stale`, answers `503` on
  both. A draining node starts no instance, run or build, gives up its
  leases, is never named the holder of a space on one node, stops an idle
  instance once the other members hold the minimum without it, and
  reports `empty` (shown by `admin nodes`) when it has nothing left. At
  the deadline it stops what is left. A drain is one way; a node stopped
  with nothing left writes `left`. New error code `node.not_drainable`. The only active node is not drained, and the CLI asks first (`--yes`). The database refuses a draining member a lease, a run or a place, and gives its last place in a one-node space together with the holder.
  The state of a member is read under the member's own lock, so that a drain
  cannot commit between a take and its commit. The last active member is
  refused inside the transaction that drains, under the schema's lock. The new
  column `nodes.drained_at` (migration 33) lets a node that was declared gone
  while it drained come back `draining` from the write that activates it, with
  its deadline. A build, or a deployment whose run waits for a node that
  drains, fails with the new error code `node.draining` (503).
  The drain is copied onto a node's new row at the join, so a row that
  crashed while joining, or a gone row that was cleaned, does not lose it;
  when no other member is active a returning drained node comes back
  `active` and records `node.drain_dropped`. A write that takes the member's
  lock sends the 2 second idle limit first, so a frozen node does not hold its
  own declaration up.
  See [Draining a node](./docs/cluster.md#draining-a-node).
### 5.2e1: `server.trusted_proxies` takes ranges

- `server.trusted_proxies` accepts an address or a range in CIDR form
  (`<address>/<length>`), IPv4 and IPv6, as the ruling F19 of the
  forwarding design (kept) and C162(4) say. A peer inside any entry is
  believed for `X-Forwarded-For`, `X-Forwarded-Proto` and
  `X-Forwarded-Host`, in the Hub's listener and in the proxy alike. A plain
  address works as before (a range of one); an IPv4-mapped IPv6 peer
  matches IPv4 entries. A range wider than `/8` (IPv4) or `/32` (IPv6) is
  refused when the file is read, with a message that names the key and
  quotes the entry as written. So are a range with host bits set (the
  message offers the address and the network it may have meant), an IPv6
  entry that overlaps Teredo, 6to4 or NAT64, and a length that is not plain
  digits. `openseat-hub check` lists the entries.
  Behind AWS Elastic Load Balancing, whose addresses change within its
  subnets, list the subnets: [Behind AWS Elastic Load
  Balancing](./docs/cluster.md#behind-aws-elastic-load-balancing).

### DB-37: an administrator cannot lock themselves out

- A change that disables an administrator's own account, takes the
  administrator role from it, or deletes it is refused with `409`
  `user.self_lockout`, whoever else is an administrator, by the API, the
  command line and the dashboard's reviews alike (the check is in the
  authentication service, by user id). A review that would do it is refused
  when it is prepared and again when it is agreed to. Resetting one's own
  password, signing out other sessions and revoking one's own tokens stay
  allowed. The dashboard's own row shows no buttons and says another
  administrator makes such a change. The last administrator's refusal for
  another administrator's change is unchanged.

### Webhooks W5a: the Notifications part of the dashboard

- A space's page has a Notifications part for collaborators and the owner (a
  viewer is shown none), of any kind of space: the host (never the address or
  the secret), what it is told, active or suspended, the last delivery and the
  counts given up and dropped. The owner clears it with a review of the first
  strength, the new kind `notify_clear` (words naming the space and the host;
  the same call as `DELETE /spaces/{name}/notify`, recording `notify.cleared`;
  refused when the notification changed since the review was prepared). Setting,
  a new secret and a test delivery stay with `openseat notify`, whose commands
  the part shows. `GET /meta` lists `notifications` in `features` when
  `notifications.enabled` is set, and the part says when they are off.
  The Hooks part waits for the hooks.
- A review agreed to by an administrator whose fifteen minutes since a sign-in
  by proof ran out after it was prepared is judged by their plain account
  (an owner for the owner's changes, a collaborator for the others) unless they
  give a fresh proof at the agreement; otherwise it makes nothing, with
  `auth.fresh_signin_required`. The kinds that are the owner's alone are one
  function used when a review is prepared and when it is agreed to.
- Clearing a notification by a review is compared and made in one store
  transaction on the notification's revision and the time it was set
  (`clear_notify` takes both), so a notification cleared and set again between
  the review and its agreement is not cleared.

### Webhooks W4: notifications

- A space's owner can set a notification: `openseat notify -s <space> --url
  <https address> --on failure|always`, with `--rotate-secret`, `--test` and
  `--clear`, and `GET`, `PUT`, `POST .../rotate`, `POST .../test` and `DELETE`
  of `/api/v1/spaces/{name}/notify`. The Hub calls the address when a run
  ends (the runs mail is about) and when a deployment succeeds or fails, with
  a body of codes, ids and times, signed with HMAC-SHA-256 over
  `<seconds>.<body>` in `X-OpenSeat-Signature`, and an `X-OpenSeat-Delivery`
  id for dropping a second copy. The signing secret (`oshn_...`) is shown
  once. See [docs/notifications.md](./docs/notifications.md).
- A deployment ended by the cleaning after a node was declared gone, or by a
  newer deployment at its join, calls once (migration 32 marks each deployment whose end was told). Spaces are served by their oldest
  waiting call, and up to two of four places go to failing spaces. An address
  whose host left `notifications.allow_hosts` is given up at send time.
  `Retry-After` waits at least a minute. Rotate and test of a suspended
  notification answer `409` `notify.suspended`.
- New keys `notifications.enabled` (default `false`), `notifications.allow_hosts`
  and `notifications.allow_private_hosts`; all three are items of the node
  likeness check. While `enabled` is `false` nothing is written or sent and
  setting one is `409` `notify.disabled`. `openseat-hub check` reports the
  section and warns when notifications are on with `server.outbound_proxy` set.
- The row of a call is written by the store in the transaction of the end it
  reports (`end_run`, `end_run_as`, and new `end_deployment` and
  `end_deployment_proving`), with the caps of the outbox. The sender runs under
  the `scheduler` lease: by space, one call of a space at a time, four calls at
  once of which two are kept for proven spaces, the space's wait of 1, 5, 30
  minutes and then 2 hours (or a `Retry-After` of at most 2 hours), no
  redirect followed, ten seconds a call, and a call given up after 24 hours
  (`expired`). New events `notify.set`, `notify.secret_rotated`,
  `notify.cleared`, `notify.suspended`, and `notify.failed` and
  `notify.dropped` once per space and hour.
- The `Outbound` client of the integrations takes the key its refusal names,
  and a `post_json` for these calls; the sender depends on a `NotifyPoster`
  port, which the Hub implements over it.

### Webhooks W1: the store and the types of hooks and notifications

- Migration 31 (`hooks`, on SQLite and PostgreSQL; 30 is piece 5.2c3's)
  adds the tables `space_hooks`, `space_notify` and `notify_outbox`, the column
  `runs.hook_id`, and the columns `sources.poll_requested_at` and
  `sources.early_polled_at`. The two poll marks are outside `sources.revision`:
  setting or claiming one never changes it, so a writer that read the source
  before still writes. Nothing writes the new tables yet; the routes, the
  runner and the sender come in later pieces.
- New store repositories `HookRepo` and `NotifyRepo`: hooks with their limits
  (ten run hooks and one push hook a space), the hourly count of calls, the
  outcome of the last call once a second, the early-poll mark and its claim
  (at most once a minute), and a notification with its outbox and the caps of
  the outbox (a space, a dead space, an owner, the Hub; the oldest row goes and
  is counted). A change of a space's owner suspends its notification and
  deletes its waiting rows in the same transaction, also when the owner is
  written by an activation; a notification is written only for the owner the
  space has under its guard (`Conflict` otherwise). The rows of a space go
  with it. When the owner's cap of the outbox is hit, the oldest row of the
  owner's fullest space is dropped (and counted on that space), not the
  oldest of the space that was written to. The three records of a send
  (`notify_delivered`, `notify_retry`, `notify_give_up`) take the revision of
  the notification the sender read and write nothing for another one. The
  hourly count of a hook starts over only for a later hour.
- `delete_tokens_of_user` is now `delete_credentials_of_user`: a user's tokens
  and run hooks go in one transaction and the hooks are returned. Deleting a
  user deletes the user's run hooks too; push hooks belong to their space.
- New types: `HookId`, `DeliveryId`, the hook and notification bodies of the
  API (`api::hooks`), `Run.hook_id`, and the error codes `hook.*` and
  `notify.*`. `openseat-hub rotate-keys` seals the push hooks' secrets and the
  notifications' addresses and secrets again; a database copy carries the new
  tables.

### Webhooks W0b: a run of a newer trigger is read as `unknown`

- New `RunTrigger::Unknown` (`#[serde(other)]`): a client of this release reads
  a run whose trigger it does not know, from a newer Hub, instead of failing to
  read the whole list. `openseat runs` shows it as `unknown`. The Hub never
  stores or sends it, it is not among `RunTrigger::ALL`, and the store still
  refuses a stored word it does not know. The places that match on the
  trigger name it where it matters (a run of an unknown trigger is not
  retried, published or mailed, and needs the `deploy` scope to cancel); the
  gate of a taken run (`take_gate`) and the `matches!` tests keep their `_`
  or `matches!` form, which is safe for a never-stored `Unknown`. The piece that
  adds `Webhook` names it in every `match` (C24). It ships one release before
  the `webhook` trigger, so that a CLI of this release or later can list a
  space's runs once one has come through a hook; an older CLI cannot.

### Dashboard D3d: viewers read runs and logs; tabs by kind (DB-36)

- A space's viewers may read its runs and their logs: `GET /spaces/{name}/runs`,
  `GET /runs/{id}` and `GET /runs/{id}/log`, followed too. They see a run
  without its `params`; starting and cancelling a run stay with collaborators
  and owners. A viewer also gets neutral words in place of a failure's
  talk of the backend or node, and does not see the runs of deployments and
  rollbacks. An administrator's dashboard token with no fresh sign-in is
  taken for a viewer, not a collaborator, on a space of `all_users` or
  `public` visibility (also in `GET /spaces/{name}`'s nodes). A script that
  prints secrets to its log shows them to all its viewers: for `all_users`
  visibility every signed-in account, for `public` everyone.
- The dashboard shows a space only the parts of its kind: a service has no
  Runs, Schedule or Parameters; a document's Start a run has no value fields;
  a viewer sees the Runs part, read only, and a Parameters part with the
  variants only (the declarations are for collaborators); no Schedule. A
  document type an operator defines that serves output is not known to the
  dashboard: it shows value fields, and the Hub refuses them with
  `params.use_variant`.

### Dashboard D4b: integrations, backends, the event log and the server's parts

- The dashboard's **Administration** gains **Integrations**, **Backends**,
  **Nodes**, **Images**, **Content types**, **Events** and **Status**. The
  last-named four and the nodes are read-only.
- New review kinds `integration_create`, `integration_update`,
  `integration_delete` and `backend_state`, all strong, each the only change of
  its review and naming no space. The Hub refuses when the review is prepared
  what the route refuses (a bad template or scope, a name taken, nothing to
  change, closing the default backend) and, at the agreement, refuses
  `review.object_changed` for an integration or backend that is no longer the
  one noted. A client secret is sealed in the review, never shown in words,
  and emptied when the review ends. The create, update and delete routes and
  these reviews share their checks.
- New `GET /events`: the server-wide event log for administrators, with
  `since`, `after` and `limit` (it cannot be followed). It is an
  administrator's read in the dashboard token's table.
- A user is now deleted in one step that keeps an administrator
  (`UserRepo::delete_user_keeping_an_admin`, new `StoreError::LastAdministrator`),
  as a role change already was: two administrators deleting each other can no
  longer leave none. Conformance case on both stores.
- Not on the dashboard: caches (the Hub has no API for them), a node's
  confirmation (there is no route), rebuilds and a content type's reload,
  detect and check. They stay with `openseat admin`.

### Dashboard D4a: administrators, the fresh sign-in, users and groups

- The dashboard gains **Administration**, for administrators only, with
  **Users** and **Groups**. An administrator's reads (users, a user, groups, a
  group, a user's identities) answer a dashboard token only if its session
  proved who the person is within 15 minutes, else `403
  auth.fresh_signin_required`. The `identities` list is now in the dashboard
  token's table as an administrator's read (it was a plain read that the
  handler refused to administrators, `auth.forbidden`).
- New Hub page `/auth/dashboard/fresh`: the **fresh sign-in** that keeps the
  session. The password again (or the host password, or the provider asked
  again where it is set to `fresh_sign_in`) moves the session's `signed_in_at`
  forward in place, so the tokens of its other tabs are fresh too, and returns
  to the dashboard and to the same screen. An account that cannot prove is told
  the command line (`openseat login --admin`). New event `dashboard.fresh_sign_in`.
- New store call `SessionRepo::prove_session` (moves `signed_in_at` forward,
  never back), in both stores, with conformance cases.
- New kinds of review change: `user_create`, `user_role`, `user_disable`,
  `user_enable`, `user_reset_password`, `group_create`, `group_members` and
  `group_delete`, all strong. They are the only change of their review and name
  no space: `PrepareReview.space` is optional, and `Review.space` is replaced by
  `Review.object` for them. The Hub refuses when the review is prepared what the
  route refuses (and what changes nothing), and at the agreement refuses
  `review.object_changed` when the account or group is no longer the one noted.
  A one-time password is shown once on the Hub's page. The table of refused
  routes now has words for the users and groups routes it listed as without.
- A fresh sign-in made through the dashboard also counts as the five-minute
  proof of that session (the tokens page of a provider's account, the approval
  of devices below administrator), as an ordinary fresh password sign-in does.
- The last enabled administrator can no longer be taken away by two changes at
  once: new store call `update_user_keeping_an_admin` counts and writes in one
  step (one statement on SQLite; an advisory lock on PostgreSQL), used by the
  `PATCH /users` route and by the reviews. `reset_password` is written on the
  revision the caller read or the review noted. Words of a review of an account
  or a group give each account and group with its id, make free text visible,
  and the review refuses (`review.object_changed`) an account made again under
  the same name.
- The sqlite pins table is brought up to date (three migration files whose
  header comments were corrected, and `sessions.rs`).

### Dashboard D3c2: addresses, source and mail (stage 3's part of a space's page)

- The space page gains **Addresses**, **Source** and **Mail** (existing API
  only, with one scope change below). Addresses are shown to the owner, who
  adds an alias or a custom domain, takes one off and chooses the primary
  address, each a strong review (the kinds `address_add`, `address_remove` and
  `address_primary` existed). The source is shown with the state of following;
  setting it is a strong review, removing it and turning following off are
  reviews of the first strength. The mail settings of the space are shown, and
  the owner sets them by a review of the first strength.
- New kinds of review change (`POST /api/v1/reviews`): `source_set` (strong),
  `source_clear`, `source_unfollow` and `mail_set` (the first strength), with
  words that give the old and the new source, and each recipient list. The Hub
  refuses when the review is prepared what the route would (the source's
  integration, parts and connection, following; a Hub with no mail, a service,
  lists not allowed), refuses a change that is none, and at the agreement
  refuses (`review.object_changed`) a source or mail lists that are no longer
  what the words gave as old. They are made through the routes' own handlers,
  and are not stored in the space's settings, so they may go beside any other
  change. The table of refused routes now has words for `PUT`/`DELETE` of the
  source, `DELETE` of its following and `PUT` of the mail settings.
- `GET /spaces/{name}/addresses` and `GET /spaces/{name}/access` need the scope
  `read` (they were `deploy`), by DB-35: every read the dashboard's token's table
  lists asks the read scope, which is all the token has for a read. The owner
  role is still needed. A test asks every read of the table with a token of the
  read scope.
- A review that holds an integration attached as the owner's and a source that
  is followed (or is followed now) is refused when it is prepared
  (`source.follow_owner_integration`): the attachment is made first, and the
  source change would be refused after it. A source is set through the route's
  handler with the integration's id the review noted.
- Tests: the table, strengths and words (unit); two review programs; a third
  browser test (`e2e_dashboard_browser`).

### Dashboard D3c1: runs, schedule, parameters and variants (stage 2's part of a space's page)

- The dashboard's space page gains three parts: **Runs** (the list, one run with
  its values and its followed log, start with the declared parameters'
  values, cancel), **Schedule** (shown; pause and resume; set and clear) and
  **Parameters** (the declarations, and the variants with their values,
  schedule and output; render a variant now; pause and resume a variant's
  schedule). They use the existing API only. `docs/dashboard.md` describes
  them.
- A schedule is set or cleared by a review of the first strength: new kinds
  `schedule_set` and `schedule_clear` of the review's changes
  (`POST /api/v1/reviews`), with words beside the schedule handler: the
  schedule's fields, zone and missed-firings choice as old and new, and that it
  lasts until the next deployment. The Hub refuses when the review is prepared
  what the route would refuse (`schedule.not_job`, `schedule.invalid`,
  `schedule.too_frequent`, `schedule.not_set`, a schedule the space has), makes
  it through the route's own handler on the revision the review noted
  (`review.object_changed` when the space changed), and refuses a schedule
  beside any change that would move that revision (settings, access, an
  address, an integration, the owner's approval, a deletion): with secrets only.
  Pausing and resuming stay direct actions of the token.
- The dashboard sends the browser to the Hub's page of a review and, back on its
  page, shows how the review ended and the screen it left; the screen and the
  review's id are kept in the tab's session storage for the trip only.
  `api.ts` has a `send` for the token's own actions and for preparing a review.
- No route of the API changes a document's parameters or a variant (the project
  file declares them; `PATCH /spaces` refuses `variants`), so the dashboard
  shows them and says where they are changed.
- Tests: the table of the token's refused routes, the strength of each kind and
  the words (unit); three review programs on a job space; the build rule; a
  second browser test (`e2e_dashboard_browser`) with one path through each
  section.

### Order 043: fixes of the settings paths and the notes of a change (DB-31)

- What a change of settings made is the settings of the revision it was
  prepared on with its own keys, not the space as read when it starts: a key
  another person stores between the agreement and the start is not covered by
  the owner's approval. The approval is recorded only when the stored settings
  are exactly what the change made; otherwise the change says so in `note`.
- A rollback that keeps the settings no longer writes back settings read
  before the rollout: the space is read again where it is stored, under the
  revision check, so a key another person stored during the rollout stays; the
  instances then follow the stored settings. A job's rollback does the same.
- Settings stored at once (a space never deployed, a job, dispatch-only keys)
  answer with the same note, as `note` of the space in the answer of
  `PATCH /spaces/{name}`.
- The note of a change is kept with the change's row, so it is read after a
  restart and from another member. Migration 29 adds the nullable column
  `changes.note`; a Hub of the release before ignores it.
- A name of an access rule or an integration that a review noted by id is
  resolved once, and the id it resolves to is compared and written in the same
  step (`review.object_changed` when it is another).
- An error of the store while the proof of a host account is checked when a
  strong review is prepared keeps its own error, and is no longer reported as
  a missing sign-in.
- Ending a session on the sessions page, or all the others, ends that
  session's dashboard tokens (DB-32 (3)); a test goes through
  `sign_out_own_session` and `sign_out_other_sessions`.
- Two messages no longer hold a run of spaces. The tests of the release before
  undo migrations 28 and 29.

### Order 042: fixes of the dashboard's browser side (DB-29 (6))

- A dashboard token sent for renewal is never sent again, whatever became of
  the answer: after any failure it is forgotten and the browser goes back
  through the Hub once. A followed stream does the same. A token's life is
  counted from the arrival of its answer on the page's own clock.
- One trip through the Hub at a time; the guard against a loop is cleared by
  the first call that works, not by the exchange. The secret kept for a trip
  is in session storage for five minutes at most and is removed when the trip
  ends or, if abandoned, on the next load.
- A log is appended a text node per line and drawn once a frame; a screen that
  waited while the person moved on no longer draws over the new one.
- The build rule reads tokens, not substrings, and has a table of evasions.
- Smaller: an address with invalid text is a "not found" screen; a body that
  is not JSON fails the exchange; "Sign out at the Hub" links to the Hub's
  front page; `http` links to local hosts only from a local page; the skip
  link works; the words for `auth.fresh_signin_required` and
  `auth.review_required`.

### Piece D3a4: the strong kind of review

- A review has a strength. Reviews of access, addresses, integrations, the
  owner's approval, the deletion of a space, the launch command and its
  environment, the network, the identity of a space and what it passes on are
  **strong**: they are agreed to with the password again (or a sign-in again
  at a provider that asks again, for that review), and the name of the space
  typed. Neither makes a session or a token recently signed in. An account
  that cannot prove itself again is told the CLI command. Migration 28
  adds the table `review_proofs`.
### Order 041: fixes after three reviews (DB-29, DB-30)

- No path of the deployer writes whole settings: a space never deployed and a
  change that applies at once lay their keys on the settings as they stand.
  The merged settings are checked in the write (a merge that is not valid is
  refused as `conflict.revision`); after a rollout that stored another
  person's key, the instances are brought to the stored settings; the owner's
  approval is recorded only when the stored settings are what this change
  made (a change says so in `note`). The settings patch carries a variant's
  parameters of any shape and empty variant tables.
- Adding or replacing a secret is a strong review. The owner's approval is
  shown in words and refused when the state moved; access rules and
  integrations are noted by id; `review.proved` is recorded for password
  proofs; an account whose proof cannot be checked is refused when the review
  is prepared; the typed space name is compared as typed. The page counts
  lines, not changes.

### Order 040: fixes of reviews (DB-28)

- A change of a space's settings is carried as the keys that change; they are
  laid on the settings as they stand where they are stored, so another
  person's change during a rollout stays (the API's own change too).
- A secret that a review noted as there, or not, is checked again in the
  transaction that stores it.
- A review that ran out is emptied alone; one with no changes left cannot be
  confirmed; one left running is emptied when a Hub starts.
- A review whose changes the deployer only began ends `begun`, not `done`.
### Upgrade of the package, and `check` as root

- An upgrade of the package replaces the helper. Before, a helper that was
  running stayed the old program and served the new Hub. The post-install
  script now stops `openseat-helper.service` and starts
  `openseat-helper.socket` again, then restarts the Hub, so that the next
  connection starts the new helper. It does nothing where systemd is not
  running, and is safe to repeat. Instances, their network units and builds
  are units of their own and keep running.
- The message "openseat-helper gave an answer the Hub cannot use: it
  speaks protocol version 6, the Hub speaks 6" was the helper's refusal of
  a caller that is not the Hub's user. The helper answers such a refusal,
  made before it reads the request, in its own newest version, which a
  request of an earlier version took for a mismatch. The refusal is now
  reported with its reason. An answer of another version than the request
  names both versions.
- `openseat-hub check` run as root, with a `systemd` backend, refuses to
  run and prints the command to use as the Hub's user
  (`runuser -u openseat -- openseat-hub check --config ...`). The
  helper's peer check is unchanged. The pages that tell operators to run
  `check` say so.

### Piece 5.2c3 of stage 5: a space on one node

- New setting `capacity.nodes` (`"any"` or `"one"`, also under `defaults`).
  A space on `"one"` has a holder among the members, written by its first
  claim or run and named from the most instances when the setting changes;
  every instance and run of it is on the holder. Another node answers
  `node.space_elsewhere`, stops what it still runs of the space, and sends a
  browser (`subdomain` mode, a page `GET`) to the holder with the cookie
  `cluster.balancer_cookie` (no domain, `Secure`, `HttpOnly`,
  `SameSite=Lax`, address taken from the routed host); a second arrival
  with the short loop cookie `openseat_elsewhere` gets `503`. Every other
  case is `503` with the holder in `X-Openseat-Held-By`. The proxy removes
  an application's `Set-Cookie` of the balancer cookie in both content modes.
- New key `cluster.balancer_cookie`, compared between nodes. A deployment's
  run goes to the holder. `check` warns of such a space in a path mode with
  several members.
- The second member of an installation stays `joining` with
  `node.unconfirmed` until `openseat admin nodes confirm --yes` (API
  `GET`/`POST /api/v1/admin/nodes/confirmation`). Migration `confirm`.
- A node that has no spec of a space the database says is active asks for
  it and makes a request wait.
- The Lows of C155 and C144 that were left: a shrinking give-back count at
  the old number, a user's instance without a place keeps its row in the
  comparison, versions of a deleted space leave the list of those a node
  cannot start, an integration attached while it is deleted, the kinds
  table, `spare_slots` counts a starting instance, the published value is
  read part by part, and the instance count of `admin nodes` needs a fresh
  heartbeat.
- The fix round of the review (C157): a run of a deployment or rollback
  that another node queued is taken by the holder of the space only, and the
  node that asked follows the run's row; whether a space is limited to one
  node is decided alike on every node (`defaults.capacity.nodes` and the
  `nodes` of the operator's content types are compared at joining); a claim
  that does not ask for one node never clears a holder; a draining member is
  never named holder and counts for the confirmation of a second node while
  it runs instances; `check` counts `defaults.capacity.nodes = "one"`; a
  succession locks the placement rows of the spaces it moves first. The
  documents say that a gone holder is not cleared until 5.2d3/5.2e1.
- The second fix round (C158): a node that has no recent answer for a one-node
  space holds the first page request for the claim's answer (a second at
  most), so that a browser reaches the holder by its second request; the
  operator's content type definitions are compared as the name and a digest
  of each file's text, and `content-types reload` is refused where the other
  active nodes record others; a draining member takes no run of a one-node
  space that has no holder; the confirmation of a second node counts a
  draining member that runs only users' own instances.
- The third fix round (C159): a `content-types reload` goes through where at
  least one other active node has the same definition files, or where the
  operator passes `--first` (the event `content_types.reload_first`); a node
  records its files only after they are loaded; a first page waits only for a
  claim that is in flight and asks the space once more after the wait; the
  wait for a run follows the run's row also where the node may not start work.
- The fourth fix round (C160): a minimum is spread one place per node. While a
  space has been below its minimum for less than 30 seconds (counted by the
  node's own looks), a claim for the minimum by a node that holds more of the
  space's instances than an active, not draining member that has its spec is
  refused, in the store and on both databases; after that any node may claim.
  Nodes publish the spaces they have a spec of (`specs`). A start or a join is
  still compared with the oldest active member, as C159 meant (C160(1)).

### Dashboard D2b: the sessions page (order 034, DB-32)

- `/auth/account/sessions` lists the user's own browser sessions: when each
  began, when it was last used, this one marked; how it signed in only
  where the row holds it (the time of a proof, a SAML session's latest
  end). No migration. It is linked from the account page.
- `POST /auth/account/sessions/{id}/end` and
  `POST /auth/account/sessions/end-others` end one session or all the
  others, with the browser session and a form value signed for it, and no
  fresh sign-in. Another person's session is not found. Both are among
  the changing pages that the same-origin guard tests (DB-22).
- Ending sessions also deletes the user's approved device codes that were
  not yet collected; API and Connect tokens stay. "Sign out everywhere
  else" does the same, and so does a change or reset of the password
  (an approval made with the old password gives no token after it).
  New store methods `sessions_of_user` and
  `delete_approved_device_codes_of_user`, on both databases.

### Piece 5.2b2 of stage 5: claims on environments

- An environment's tree is named `<key>.<claim number>`. A deployment that
  needs a build claims the environment in the database first; others wait.
  A rebuild or repair is a new build under a new claim, never in the
  tree's place. Old trees and unrecorded trees are removed by the holder
  of the lease `retention`. Migration 24 adds the tables
  `environment_claims`, `environment_builds`, `old_trees` and
  `cache_claims`; `db copy` copies the first and third and leaves out the
  others.
- A start removes no tree except those of the claims of the members whose
  work it takes: the member it succeeds, the ended members, and work that
  names no member row; the store lets a claim go only for its holder or when its
  holder is ended. Rows that are `building` are judged by the tree they
  record and by their claim. The heal of every key at a start is
  replaced by one heal of what an earlier release left under a bare name
  (`heal_bare`); the Podman housekeeping leaves every claimed tree's note
  alone.
- The tree a rebuild replaces is read by the store when the claim ends,
  so a tree that another member recorded meanwhile is not lost; a number
  that comes again for a new row of a key forgets the old-tree row of its
  name.
- The guard of a claim is made right after the claim is taken and is
  disarmed only after the release has been awaited.
- A deployment that is cancelled while its environment is built lets go
  of its claim at once; before, the claim stayed held by the living member
  and every other deployment of the environment waited for it.
- A start takes the work that names no member row (the `local` of a
  release before the members), as before; it reads the unfinished work
  before the members, so a member that joins between the readings has
  none of it.
- A tree is proved when a deployment that ran from it has succeeded, and
  the database records it in the transaction of that end (the column
  `proved_tree` of `environment_claims`, in migration 24, which is not
  released yet). Until then only the space whose deployment builds the new
  tree names it; every other space, on every node and after a restart,
  gets the last proved tree, which is held while it is the last. The end of
  a build no longer raises the `wanted` number of the spaces that share the
  environment; the proof does, for the spaces other than the deploying one.
  A failed rebuild moves nothing, and the old tree survives the day after a
  restart.
- A proof never goes back: the end of a deployment proves its tree only when
  that is the environment's current tree or has a greater claim number than
  the proved one, so two deployments that end out of order no longer move
  every space to the older tree. A deployment whose succeeded end is written
  late, after a crash, proves under the same rule, and only when its
  environment was not built again after its version was made; otherwise its
  end is written without a proof. The tree that stops being
  the proved one counts its day before removal from the proof, a day that is
  longer than the period of the clean-up pass, since specs on other nodes
  may name it until that pass. The proof raises no space that has a
  deployment under way; that space is moved by the end of its own deployment
  and by the clean-up. A spec reads its space's number before the tree it
  names, so a proof in between leaves a spec that is given again. A space is
  busy for a giving only by what its own node drives, so a deployment on
  another node no longer keeps a space below its minimum from getting a
  place.
- Nothing gives a space its spec anew while it has a deployment or a change
  under way or a giving in flight, also for the Hub's answer to a stale
  placement, and the check is made under the space's gate. The clean-up
  moves the spaces that name another tree than the proved one; what is owed
  is read from the database in each pass, not remembered, and a failed
  reading gives nothing. The follow-up of a deployment's end runs in a task
  of its own.
- A start writes owed ends only for the logs it read before the members,
  and reads the members again before the branch that fails builds and
  rows, so a member that joined meanwhile loses no work.
- An old tree is held by every spec of the node that names it and by
  every instance of the node that runs from it, also where the Hub keeps
  no placement entries (SQLite); a space with no instance keeps the tree
  it would start from. The proved tree is never removed while it is the
  last proved one. The clean-up
  asks again under the tree's lock before it removes one. Old trees and unrecorded trees have a
  day of their own, not the grace of an unused bundle.

### What exists

- `openseat-hub`, the server. One listener serves the Hub's host and every
  space at `<space>.<content domain>`, over HTTP/1.1, with or without TLS.
  Commands: `serve`, `check`, `init-admin`, `detect-interpreters`, `backup`.
- `openseat`, the client. Commands: `login`, `logout`, `whoami`, `init`,
  `deploy`, `status`, `logs`, `events`, `versions`, `rollback`, `settings`,
  `secrets`, `access`, `restart`, `delete`, `content-types`, `tokens`,
  `admin`.
- Deployments in five phases: upload, plan, restore, start, activate. A
  failed deployment leaves the active version serving. Versions are kept for
  rollback.
- Five content types, written in Starlark: `fastapi`, `shiny-python`,
  `streamlit`, `shiny-r` and `plumber`. Python environments are built with
  uv from `uv.lock` or `pylock.toml`, R environments with renv from
  `renv.lock`; an environment is shared between versions with the same
  lockfile.
- Capacity and dispatch: instances with slots for sessions or requests,
  scaling between `min_instances` and `max_instances`, scale to zero, sticky
  sessions, draining of replaced versions, and a back-off for spaces whose
  instances crash.
- Changes of settings and secrets without a deployment. An instance with
  the change must become ready before the old ones are replaced.
- Local accounts with one-time first passwords, the roles `viewer`,
  `publisher` and `admin`, groups, tokens with scopes, and access rules for
  each space with the visibilities `private`, `all_users` and `public`.
- Secrets sealed with a key file; signed sessions and tokens.
- The metadata store on SQLite, with migrations and an event log.
- Adoption of running instances when the Hub restarts.
- Telemetry over OTLP: metrics, spans and the log lines of instances.
- The `process` execution backend, for testing only. It does not isolate
  content.
- The `systemd` execution backend and the root helper `openseat-helper`,
  with unit files and package metadata in `packaging/`. Its protections
  are established by a probe on each host and kept as host tests
  (`scripts/host-tests.sh`), which run against a real systemd.
- The installation test `tests/e2e/install.sh` (target T-1): the steps of
  `docs/install.md` as a script, from `apt-get install` to
  `apt-get remove`. Rehearsed in a systemd in private namespaces with the
  package unpacked there; not yet run with `apt-get` on a normally booted
  host. It found three packaging faults, now corrected: the directory of the
  helper's socket was `root:root`, so the Hub could not reach the helper;
  removal left the network units of instances and the accounts of unit
  users; `init-admin` from a shell made a database readable by others.
- A network namespace for every unit of the `systemd` backend. An instance
  with `network = "allow"` reaches the outside through `pasta` (package
  `passt`, a new dependency), outbound only; a build has no network and
  reaches the Hub's build proxy through a relay to a Unix socket. A port a
  unit binds and its abstract Unix sockets are reachable by nothing
  outside it. The warning about the backend now follows the probe's result
  on the host at hand.
- systemd 252 to 257. The helper reads the running systemd's version,
  refuses to start below 252, and starts units with the properties that
  version knows (systemd 252 of RHEL 9 refused every unit for
  `MemoryPressureWatch`). A network namespace that its unit left behind
  (seen with systemd 257 of Debian 13) is removed by a unit of its own, and
  by a starting helper. The probe also attempts to see the control-group
  tree. The helper warns when `/etc/nsswitch.conf` does not list `systemd`.
  What was run on which platform is in `docs/platforms.md`.
- Operator content types (milestone 2a.4). The Hub loads definitions from
  the directory `content_types.dir` (new key; default
  `/etc/openseat/content-types`) at start and on `openseat content-types
  reload`, without a restart and without touching running spaces. `openseat
  content-types check <file> [--project <dir>]` evaluates a definition in a
  separate process of the Hub with limits of time and memory, and installs
  nothing. Both need the `admin` role; the routes are `POST
  /api/v1/content-types/check` and `POST /api/v1/content-types/reload`.
  A file is refused when it names a built-in type, shares its type's name
  with another file, has an unsupported `api_version`, or changes the kind
  of a type that has spaces; a file with an error leaves the definition
  loaded from it before in use. The directory and its files must belong to
  root or the Hub's user and be writable by nobody else. `api_version = 1`
  is now a compatibility promise for its stable part; of the unstable part,
  `setting(type = "int" | "bool")` and `run(loopback)` are provided, and
  `build`, `health`, `warmup` and `routing(base_path_header)` are refused
  by name. `content-types list` shows the origin of each type, and
  `openseat status` says when a space's type is no longer installed.
  Tested with a Flask fixture (`tests/fixtures/flask`) deployed as an
  operator type on the `process` backend and in a sandboxed unit on the
  `systemd` backend. Measured: a reload of 50 definitions takes 0.22 s.
  See `docs/content-type-authoring.md`.
- Operator content types, after an independent review. A definition that
  is new to the Hub is evaluated in a child process before the Hub
  evaluates it: at start, at a reload and in `openseat-hub check`, as it
  already was for `content-types check`. A text that nests more than 100
  levels is refused before it is parsed; such a text, or a value built
  inside itself, used to end the Hub. The child's address space is 256 MiB
  plus twice `eval_memory`; where the Hub cannot set limits,
  `content-types check` is refused unless the new key
  `content_types.check_without_limits` allows it; the packaged unit has
  `OOMPolicy=continue`. The directory of types must not be below a
  directory that others can write (`/tmp`), and no link on the way to it is
  followed. A plan whose kind differs from its space's is refused at
  deployment. The list of types gives file names and load errors to
  administrators only, and a publisher no longer receives lines of an
  operator's definition when its `plan` fails.
- Operator content types: the unstable parts are provided. `health =
  http_get(...)` is asked at its interval while an instance serves, and
  `health_failures` failures in a row replace the instance; `warmup =
  http_get(...)` is sent once after readiness and before the first
  request; `routing(base_path_header = ...)` puts the space's path prefix
  into a request header; `build = [step(...)]` runs commands after the
  restore, in the restore's sandbox, into an environment that is then
  private to the space and the bundle. No new error codes: a failed
  warm-up is `instance.readiness_timeout` with the cause `warmup_failed`,
  a failed step is `restore.package_build_failed`. New events:
  `instance.warmup_failed`, `instance.health_check_failed`.
- Operator content types: `detect` and `plan` are evaluated in a child
  process of the Hub at every call, so that a value built at run time can
  no longer end the Hub; the deployment fails with `plan.script_limit`.
  The new files of a reload are loaded by one child instead of one each,
  with a child per file only when that one ends. Measured with the optimized program: a `plan` in a child takes
  14 ms, a reload of 50 new definitions 65 ms.
- Operator content types, after a review of the parts above.
  Deployments and detections have separate places for their child
  processes, and `POST /api/v1/content-types/detect` admits two at a
  time, four waiting and two per user; a further one gets `auth.throttled`
  (429) at once. The child that loads new files answers per file, so a
  file that hangs costs the time of one check and is named. The Hub
  checks again the plan a child answers. An instance is stopped at once
  also while a readiness, warm-up or health request to it is unanswered,
  and a request of a starting instance has no longer than what is left of
  `startup_timeout`. The path of every such request must be visible ASCII,
  which is what the probe sends. The size of a build step is counted
  after `{env}` and `{bundle}` are replaced. Which build step failed is
  taken from the status of the helper's relay (90 plus the step's
  number, a range the relay gives no other command and that neither
  systemd nor a usual program ends with) and no longer from
  the build log; the build log and the publisher's message name a step by
  number and program, and the commands are in the Hub's log. The base
  path header a client sent is removed also when the Hub's value cannot
  be set.
- A WebSocket whose upgrade completes after its alias was removed is
  closed at once (the proxy remembers the last 4096 removed addresses).
  Other long responses through a removed alias end at `request_timeout`.
- The documentation in `docs/`, and a test that fails when an error code
  has no entry in `docs/troubleshooting.md`.
- `content.mode = "same-origin"`, the development mode: every space under
  `/s/<space>/` on the Hub's own host, with a warning at start, in `check`
  and in `admin status`. Not for production.
- A test of the sign-in flow and of the separation of origins in a headless
  Chromium (`crates/openseat-hub/tests/e2e_browser.rs`). It found two faults
  that no other test had seen, both fixed: the Hub's pages sent
  `Referrer-Policy: no-referrer`, so a browser posted the sign-in form with
  `Origin: null` and the Hub refused its own form; and their
  `form-action 'self'` made Chromium block the way from the sign-in form
  back to a space on another host.
- `scripts/build-release.sh`: the Debian package for Ubuntu 24.04 with a
  pinned uv, and an archive of the client, each with a SHA-256 file.
- `cargo deny check` passes and runs in CI. The client no longer carries a
  list of root certificates (`webpki-roots`); it uses the system's, as
  before. One advisory is accepted with its reason in `deny.toml`.
- The performance targets, measured once: `docs/performance.md`.
- `tests/e2e/upgrade.sh`: one package version installed over another with a
  space serving, and the way back with the backup restored. So far rehearsed
  in a systemd in private namespaces, not run with `apt-get`.
  `OPENSEAT_RELEASE_VERSION` makes `scripts/build-release.sh` build the same
  source under a second version for it.
- Release signing: `scripts/build-release.sh --sign` writes detached OpenPGP
  signatures of the package, the client archive and `SHA256SUMS`;
  `scripts/verify-release.sh` checks a download with `gpgv` and the public
  key; `tests/e2e/signing.sh` tests both with a key of its own. The project
  has no release key yet.
- The client archive for Linux, macOS and Windows on x86_64 and aarch64:
  `scripts/build-cli-archive.sh`, run on a hosted machine of each by the
  platforms workflow and by the release workflow.
- IPv6 for instances with `network = "allow"`, where the host has a default
  IPv6 route, with a host test on an IPv6 network of its own.
- `tests/soak/soak.sh`: the long run under light load, with a verdict on the
  Hub's memory and on what it leaves on the host; `.github/workflows/soak.yml`
  runs it for hours on the installed package. See `docs/performance.md`.

### Sign-in through a provider (stage 2a, milestone 2a.1)

The first milestone of stage 2a of the specification. Jobs, documents and
the other parts of that stage do not exist yet.

- Sign-in through an identity provider: OpenID Connect (authorization code
  flow with PKCE, `state` and `nonce`; the ID token's signature, issuer,
  audience, expiry and nonce are checked), or plain OAuth 2.0 with a
  user-info address. Any number of providers, in `[[auth.providers]]` of
  `hub.toml`. Local passwords keep working beside them. See
  `docs/sign-in.md`.
- An identity is linked to an account by provider id and subject only,
  never by email address or user name. Accounts are created at first
  sign-in where `create_accounts` allows it, with the role `default_role`
  and without a password. A taken user name fails with
  `auth.username_taken`.
- Groups from the provider: `group_map` names provider groups and the Hub
  group each becomes; a user's membership of them is replaced at every
  sign-in. A group now has a source, and a provider's group cannot be
  edited by an administrator.
- `openseat login` through the browser, with the device authorization grant
  (RFC 8628), when the server has a provider. `--password` keeps the old
  way. The `admin` scope needs the `admin` role and a fresh proof of
  presence on the approval page.
- `openseat admin users link`, `unlink` and `identities`, to let existing
  accounts sign in through a provider.
- `auth.local = "admin_only"`: local passwords for administrators only.
  `auth.session_max`: the longest a sign-in session lasts (default 7 days).
- Limits: one client address starts 300 provider sign-ins a minute and 10
  CLI sign-ins in 10 minutes, and has at most 10 CLI sign-ins waiting for
  approval; an IPv6 address counts with its /64, also for failed local
  sign-ins. 300 and not fewer because the people of an office or a campus
  share one address and a start costs the Hub one small record; at 30, one
  page that reloads locked a whole network out. At most 10 000 CLI
  sign-ins wait for approval at one time: a further one from an address
  that is not over its own limits is accepted, and the oldest waiting
  one of the address with the most ends early. When the table of
  addresses that started provider sign-ins is full, a start from an
  address not in it is allowed and not counted, so that filling the table
  locks nobody out.
- Deciding on a CLI sign-in no longer clears the count of wrong codes of
  the browser session that decided: an attacker's own approvals do not
  buy more guesses.
- A provider's discovery document is fetched by one request at a time; the
  others wait for its answer. A failed fetch is remembered for 3 seconds,
  and an answer never replaces a newer one.
- A token whose scopes are only `run` cannot list, create or revoke
  tokens.
- The token scope `run` and `run:<space>`. Nothing needs it yet. A token
  from `openseat login` now has `read`, `deploy` and `run`.
- New error codes: `auth.provider_unavailable`,
  `auth.provider_misconfigured`, `auth.provider_error`, `auth.no_account`,
  `auth.username_taken`, `auth.account_disabled`.
- `openseat-hub check` reports each provider: the redirect address to
  register, and whether the provider is usable.
- The second migration of the database. A stage 1 database is upgraded in
  place when the Hub starts; a test does this with a database of the first
  layout. Take a backup first (`docs/upgrade.md`): there is no way back
  but the backup. Migrations now run with a check that no row is left
  referring to nothing.
- New dependencies of `openseat-auth`: `reqwest` (over rustls, with ring)
  for requests to providers, and `jsonwebtoken` 9 to check ID tokens.
  The telemetry exporters share that HTTP client, which now has TLS built
  in and must find a choice of cryptography before it is made;
  `openseat-telemetry` makes the choice (ring) itself. The telemetry tests
  found this.

Tested against a test provider that runs inside the tests
(`crates/openseat-hub/tests/sign_in.rs`, `tests/common/idp.rs`), not
against dex as the design planned, because the tests must run without a
container runtime. Not tested against any real identity provider. The test
provider signs with ES256 only. (Tests against dex came later; see
"Verification after stage 2a".)

### Jobs: scripts and documents (stage 2a, milestone 2a.2)

See `docs/jobs.md`, which also lists what was and was not tested.

- Five job content types: `script-python`, `script-r`, `script-bash`,
  `quarto` and `rmarkdown`. A job runs to completion in the sandbox of an
  instance, without a socket.
- Runs: `openseat run [--follow] [--wait]`, and `openseat runs` with
  `show`, `log`, `cancel` and `outputs`. `--follow` and `--wait` exit with
  the script's exit code. Routes: `POST` and `GET
  /api/v1/spaces/{name}/runs`, `GET /api/v1/runs/{id}`, `POST
  /api/v1/runs/{id}/cancel`, `GET /api/v1/runs/{id}/log`, `GET
  /api/v1/spaces/{name}/outputs`.
- `[job]` in `openseat.toml`: `run_timeout`, `concurrency` (`skip`, `queue`
  or `allow`) and `retries`. `[retention]` gains `runs_kept` and
  `outputs_kept`.
- Documents are rendered by their deployment, in the `start` phase. A render
  that fails makes the deployment fail and leaves what was served.
- The Hub serves a document's rendered files itself, at the space's
  address, after the access check: `GET` and `HEAD` only, `nosniff`, an
  `ETag`, `Cache-Control: private, no-cache`, no path that leaves the
  output, and no link followed.
- The output of a run is checked before it is published. Links, special
  files, set-user-id files and hard links are refused
  (`run.output_refused`), as is an output beyond `limits.output_size` or
  `limits.output_files` (`run.output_too_large`). On the `systemd` backend
  the root helper makes the check.
- On the `systemd` backend a run is a unit with its time limit as a
  property and its result in a file only root writes. A run outlives a stop
  of the Hub; the Hub reads the result when it is back.
- `[[tools.installed]]` in `hub.toml` lists Quarto and pandoc; `openseat-hub
  check` runs each and compares the version. `[limits]` gains
  `concurrent_runs`, `runs_per_space`, `run_queue`, `run_timeout`,
  `output_size` and `output_files`.
- New error codes: `run.already_active`, `run.queue_full`, `run.failed`,
  `run.oom_killed`, `run.output_refused`, `run.output_too_large`,
  `run.timed_out`, `run.cancelled`, `run.lost`, `plan.tool_unavailable`.
- The database migration `0003_jobs.sql`. A stage 1 database is upgraded in
  place; plans stored by stage 1 still start.
- `openseat init` detects the job types. `openseat status` shows a job's
  state, its served output and its last run.

Changed after a review of this milestone:

- On the `systemd` backend the helper hands a run's output over as a copy
  that root makes, not by changing the owner of the run's files. Every run
  of a space has the same user, so a second run could hold the first run's
  files open and change them after the hand-over. The limits now count the
  bytes that are copied. For a short time an output is on the disk twice.
- The Hub removes trees through open directories and never follows a link
  below the top, also when a directory is swapped for a link meanwhile.
- The helper refuses a request that pairs a run's id with the instance id
  of another run.
- Cancelling the run of a deployment or a rollback needs the `deploy`
  scope. A token with only `run` is refused.
- A run's log holds at most 64 MiB. A run that writes more is stopped and
  fails; the log is cut and says so in its last line.
- `runs_kept` is at most 1000 and `outputs_kept` at most 100.
- The index a content type names with `outputs(index = ...)` is one file
  name, without `/`.
- The job types put `./` before the script or document they run, so that a
  file name that begins with `-` is not read as an option.
- The deployment log takes a render's output without line ends in pieces
  of 64 KiB instead of keeping it in memory.
- Deleting an account that a run still refers to is refused with a message
  that says so and names `--disable`.
- The helper no longer holds its one lock while it walks, copies or
  removes a run's files.
- The helper also records a run's instance id in the run's directory on
  the disk, as the file `started` with the line `<run id> <instance id>`,
  written beside and renamed into place before anything else of the run
  exists. A run that was going when the host restarted can so be finished
  as `lost` and its directories removed. A record that is missing, cut
  short or not of this run binds nothing: the run's status and removal
  are then answered and not refused for good. The Hub ends a run as
  `lost` after 30 status questions in a row that the helper refused.
- The Hub tries the removal of a run's directory again when it fails, and
  sweeps `runs/` at start and once an hour for directories of runs that
  are over or unknown. A sweep goes on where the one before stopped, and
  counts removals and failures apart: directories that cannot be removed
  no longer keep the same first ones from being the only ones tried.
- Known limit: the 64 MiB limit of a run's log holds only while a Hub
  runs. See `docs/jobs.md`.
- `scripts/host-tests.sh` takes `OPENSEAT_TEST_QUARTO` and
  `OPENSEAT_TEST_PANDOC`, and builds where `CARGO_TARGET_DIR` says. CI
  installs Quarto 1.11.9 and pandoc 3.9, each pinned by checksum.

Not verified in this milestone: a run killed for its memory was never
observed, because the machine the tests ran on has no memory controller for
units (a host test for it came later; see below). Nothing starts a run on a
schedule. `openseat-hub backup` does not include outputs.

### Fixed

- The memory probe of the `kubernetes` kind left `resource_limits` of the
  instances pending ("the probe gave no answer") in about one
  establishment in five on a one-node k3s (containerd, cgroup v2): with
  `memory.oom.group` the kernel ends every process of the container, the
  launcher too, and containerd reported 137 with `Error`, not
  `OOMKilled`. Such an end is still not counted as the limit (C70); the
  probe is now made again at once in a fresh pod, up to three in one
  establishment, each only once the pod before is shown gone and its user
  id given back (C71). A container cannot see its pod's or a sibling's
  control group (`/sys/fs/cgroup` is its own), so no evidence beside the
  launcher's word could count the kill. The release build no longer warns
  of an unreachable `else` in the kind (without the `host-pod` feature).
- On the `podman` backend a run that was stopped at its moving deadline
  was recorded as a failure with exit code 143 (`run.failed`), not as
  stopped at its deadline (`lost` with `"detail": "deadline"`): the
  content was blamed for what the node's silence did. The kind took the end at the
  deadline only from the shim's exit record, which the Hub cannot read on
  a real host (the record is the space's file, mode 0640); the tests with
  the fake runtime, where the record is readable, never showed it, and the
  conformance case on a real Podman (`RUN-DEADLINE`) first reached the
  kind with the fix below. The kind now decides it from what is its own:
  the deadline it wrote into the file beside the run's socket, which the
  run cannot change, had come when Podman says the container ended, and
  the container ended by `TERM` or `KILL`. A record that is read and
  claims the deadline counts as before. Not verified on a real Podman in
  this change: the case is held with the fake runtime
  (`a_run_ended_at_its_moving_deadline_reads_so_without_the_shims_record`)
  and awaits a run of `scripts/podman-tests.sh`.
- The conformance suite on a real Podman failed its two cases of the moving
  deadline (`ends_a_run_at_its_moving_deadline`, `RUN-DEADLINE`, and
  `ends_an_instance_at_its_moving_deadline`) since the run's case was added
  in piece 5.2c2. The fault was the test's, not the kind's: the wrapper
  that names the image in each spec (`WithImage` of `podman_conformance`)
  passed on the kind's capabilities, which say a deadline moves, and not
  `move_run_deadline`, `move_instance_deadline` and `deadline_before_start`,
  so the suite got the trait's answer for a kind without one, `NotGoing`,
  and no deadline file was ever written. The wrapper passes them on, with
  `images_listed`; a test that needs no Podman holds that it does.
- The mail library `lettre` is 0.11.26, which mends five advisories
  (RUSTSEC-2026-0665 to 0669) published against 0.11.25.
- Streamlit and the R types did not start under the packaged Hub: it runs
  with `UMask=0077`, so the launch script it wrote into an environment could
  not be read by the instance's user. The mode is now set. Found by the long
  run on the installed package; the host tests start the Hub with another
  umask.
- The Hub's unit is ordered after the helper's service, so that an upgrade,
  which restarts both, starts the new Hub against the new helper.
- A probe on a busy machine could report attempts as not made and so leave
  a protection unestablished until the Hub was restarted. The cause: the
  helper asked systemd about a probe unit whose start was still queued, was
  told `inactive`, and took the unit for ended. Such a unit now counts as
  starting. Beyond that, an attempt that was not made has an outcome of its
  own, `not_attempted`, and is never counted as refused: the helper starts
  the probe unit again, twice at most; the Hub probes again on a timer while
  a required protection is undecided for that reason alone; and
  `openseat-hub check` lists such attempts apart and exits 1.
- A probe took a connection for reaching its listener when something else
  on the host listened on the same port, and so reported a protection as
  broken that held. The listener of a probe now says a token of its probe,
  and only a connection that received it counts as made; an answer from
  anything else counts as refused.
- A unit that systemd could not set up (statuses 200 to 243) was reported
  as a failed build step when its status was 201 to 208. The relay's
  statuses for a failed step are now 91 to 98.
- A deployment that was cancelled or ran out of time while a process
  evaluated its content type kept one of the four places for such
  processes until that process's time limit. The process is now ended and
  the place is free at once.
- An instance that counted as crashed for its failed health checks was
  killed at once, also while it answered a request: the visitor got an
  answer that was cut off after its head. Such an instance is now asked
  to end and given `stop_grace`, like an instance that is stopped for any
  other reason, when it has a request or a session in hand. Another
  instance is started at once, as before.
- `openseat-hub backup` wrote `hub.db` and `layout_version` with mode 0644.
  Every file of a backup now has mode 0600.
- Removing the package left the runtime directories of the instances it
  stopped in `/run/openseat/i`. `prerm` clears them. A runtime directory
  whose unit is gone is now cleared through the helper, which can remove
  what the instance's own user left there.
- The helper no longer reports the listening socket that R and Streamlit
  leave behind as suspicious when an instance stops.
- The Hub's resident memory rose by about 5 MB an hour under light load
  (found by the five-hour run on the installed package). The memory in use
  was level; the C library kept freed memory in per-thread arenas. The
  packaged unit now sets `MALLOC_ARENA_MAX=2`, which made the rise about a
  third as large in a run of 3 hours 30 minutes (1.8 MB an hour, flattening);
  that the rise ends is not shown. The unit also fixes the C library's trim
  and mmap thresholds at 128 kB, with which a run of 3 hours
  30 minutes passed every rule (0.43 MB an hour, `process` backend), and so
  did the five-hour run on the installed package when made again (0.34 MB an
  hour, level +1.9 %). See `docs/performance.md`.

### Addresses and users (stage 2a, third milestone)

- Every address of a space is a row of one table, and its value is unique
  there. A space has the address made from its name and up to
  `limits.aliases_per_space` aliases (default 5). `openseat addresses list`,
  `add`, `remove` and `set-primary`, and the API routes under
  `/api/v1/spaces/<name>/addresses`. An alias serves at once and stops
  serving at once when removed. See `docs/addresses.md`.
- The primary address is what a space is shown under and what its
  application is told in `OPENSEAT_URL`. Changing it replaces the instances
  by the usual sequence; when the new instance does not become ready, the
  old primary address stays.
- `content.mode = "host"` with `content.host`: every space on one content
  host, a space at `/s/<space>/` and an alias at `/<alias>/`. Spaces are not
  protected from each other in this mode; the Hub warns at start, in `check`
  and in `admin status`. One content session covers the host, and access is
  checked per space on every request. Paths with an encoded separator or a
  dot segment are refused with `400`.
- In `host` mode the Hub's page hands the code of the content-session flow
  to the content host in a posted form, sent by the viewer with a
  "Continue" button, to `/.openseat/callback` at the root of that host. The
  code is never in an address there, so a publisher's page cannot read one
  and use a viewer's session outside the viewer's browser. In every mode the
  callback answers with a redirect only, a code is used up by its first
  presentation, and a refused sign-in is shown at `.openseat/refused`. The
  Hub's own responses carry `Cross-Origin-Opener-Policy: same-origin`.
- Under a prefix the proxy now also puts the prefix in front of the paths in
  `Location`, `Content-Location`, `Refresh` and `Link` that are the
  application's own, writes a path under the space's own address with the
  alias in use, removes `Domain` from an application's cookie, leaves out a
  cookie with the `__Host-` prefix (logged once for each space), and removes
  `Clear-Site-Data`. This applies in `same-origin` mode too.
- A path whose first segment inside a space is empty (`//host/x`) answers
  `404` in every mode and is not forwarded.
- An alias and the name of a new space cannot have `--` as third and fourth
  characters. Existing names stay valid.
- Removing an alias closes the WebSockets opened through it.
- In `subdomain` mode the content-session flow returns to the address the
  request came in on, and a content session is good at that address only.
- `identity = "start"`: one instance for each user, told its user in
  `OPENSEAT_USER` and `OPENSEAT_GROUPS`. `max_instances` users are served at
  once; an instance with nothing open makes room for a new user, and is
  stopped after `idle_timeout`, but not within 30 seconds of serving its
  user. `wait_limit` and, once the spec has been seen to work, the crash
  back-off are counted for each user. A user who is disabled or loses access
  has their instance stopped within half of `access.cache_ttl`. A changed
  spec replaces
  a user's instance when that user has nothing open. Refused on a public
  space, on a script or document, and with `min_instances` or `spare_slots`
  above 0.
- Content types state `strip_prefix` and `path_prefix` in `routing()`. A
  type that cannot run under a prefix fails with `plan.mode_unsupported`
  where spaces are served under one.
- New error codes: `conflict.address_taken`, `conflict.address_limit`,
  `plan.mode_unsupported`. New event: `settings.new_spec_not_ready` for a
  space with one instance per user.
- The database migration `0004_addresses.sql`. A database of the earlier
  layouts is upgraded in place. A sign-in to a space that was under way
  during the upgrade is refused once.
- The description of the server that the API gives can now say
  `content_mode: "host"`. A client older than this change does not read it.

Not tested in this milestone: `host` mode in a real browser and over TLS;
Streamlit in `host` mode (both tested later, see "Verification after
stage 2a"); one instance per user with a type that counts
sessions, against the real programs.

### Verification after stage 2a

- Sign-in against a real identity provider: dex 2.46.1, which signs with
  RS256 (`crates/openseat-hub/tests/sign_in_dex.rs`, configuration in
  `tests/e2e/idp/dex.yaml`). The code flow with PKCE, accounts and groups
  from dex, `openseat login` through the device page, a refused client
  secret and a changed issuer. CI runs dex from its official image, pinned
  by digest; elsewhere the tests skip without `OPENSEAT_TEST_DEX` and say
  so. What was not tested against dex is in `docs/sign-in.md`.
- Fixed: a client secret that the provider refused could be found nowhere
  but on the visitor's page. `openseat-hub check` reports such a provider as
  usable, yet the page sent the operator to it, and the event
  `sign_in.provider_refused` held only the code, not the check that failed,
  although `docs/troubleshooting.md` said it named it. The page now names the
  client id and secret, every failed sign-in through a provider is a line
  in the Hub's log with its reason, and the event holds the reason.

- Browser tests in headless Chromium of the pages of stage 2a: the
  sign-in through a provider and the device page of `openseat login`
  (`crates/openseat-hub/tests/e2e_browser_sign_in.rs`), and `host` mode
  over TLS (`crates/openseat-hub/tests/e2e_browser_host_mode.rs`): the
  "Continue" button and the `Origin` the browser sends with it, spaces and
  an alias under their prefix with their files, WebSockets (Shiny for
  Python, Streamlit) and a redirect, the cookies as the browser keeps them,
  and a page on the content host that tries to read, frame or post the
  viewer's code, all refused. The Hub serves TLS there with a certificate
  the test makes. No fault of the product was found by them.
- The tests in a browser share their helpers (`tests/common/browser.rs`,
  `tests/browser/common.cjs`); `Hub::start_until` starts a Hub that plain
  HTTP cannot ask, such as one that serves TLS.

### Tests of what stage 2a had left unverified

- A host test of the limits of a run on systemd: the space's `memory`,
  `pids` and `cpu` are properties of the run's unit, without swap; where
  the control groups have the controllers, a script that allocates past
  64 MiB ends as `run.oom_killed`, read from the unit, publishes nothing,
  and the space runs again; a run cannot start more processes than its
  limit, or get more processor time. The development machine has none of
  the controllers, so only the hosted `host` job holds runs to them.
- A host test of the warm-up and the health check of an operator type on
  systemd: the warm-up comes first, and an instance that turns unhealthy
  while it answers a slow request finishes it and is replaced. Run without
  the stop grace of the fix above, the test fails with a `502`.
- Host tests that render a Quarto document with Python (on the run's own
  loopback interface), a Quarto document with R and an R Markdown document
  in the run's unit with `network = "deny"`, and serve them; each document
  tries the outside and is refused. The R ones fall under
  `OPENSEAT_SKIP_R_TESTS`.
- `tests/e2e/upgrade.sh` takes `OPENSEAT_E2E_OLD_SOURCE`, the source of the
  old package, and checks that the old Hub applied that source's migrations
  and the new Hub all of its own. CI runs it a second time, from a package
  built from the last commit of stage 1: the upgrade applies migrations 2
  to 5 to a database with a space in use, the space is answered at its
  address in `addresses`, a job is deployed, the local administrator signs
  in again, the job runs, and the way back restores the backup.
  `docs/upgrade.md` says that tokens from before jobs have no `run` scope,
  so publishers sign in again. The upgrade from stage 1 passed in a
  rehearsal in a systemd in private namespaces with a stand-in for
  `apt-get`; it has not yet run in CI.

### Changed after the review of stage 2a

- A probe no longer takes a connection that was accepted and stayed
  silent for reaching its listener, nor for being refused. From the host,
  the helper then asks who holds the port. A port held by another program
  of the host means that something else answered; a port held by the unit,
  or by nothing on the host, means that the unit was reached; a holder
  the helper cannot name leaves the attempt `unknown` after a second wait.
- The tokens of a probe run reach the probe unit on its standard input,
  no longer as arguments of its command, which every user of the host can
  read.
- A run counts toward being given up only when the helper says it does
  not know the run under these ids (the new code `other_run`). Other
  errors neither count nor clear the count; a run whose status cannot be
  read at all, 30 looks in a row, is given up once its time limit has
  surely ended it. A run
  that was given up is not tried again whatever `retries` says, and its
  output is never published, also when its unit ends later. Its message
  says whether the unit could be stopped. See `docs/jobs.md`.
- A run killed for its memory whose unit could not write its result is
  `run.oom_killed`, from systemd's own record, no longer `run.lost`. The
  hosted aarch64 machine showed it.
- A run whose output finds the disk or a quota full, while the helper
  copies it or the Hub stores or publishes it, ends `failed` with
  `storage.no_space`. It is not tried again, and the space keeps serving
  what it served.
- The pending sign-ins of `openseat login` are capped at 100 for one /24
  of IPv4 or /48 of IPv6 together. When all 10 000 places are taken, the
  code that makes room comes from the wider network with the most waiting,
  at most 60 a minute; beyond that a start gets `auth.throttled`. The
  event `device.pending_full` tells the operator, at most once a minute.
  The database has a fifth migration, `0005_device_prefix.sql`.
- The limit on sign-ins through a provider counts a newcomer to its full
  table of addresses with its /24 or /48 network, and no longer lets it
  through uncounted. The table is looked through for ended counts at most
  20 times a minute.
- `docs/sign-in.md` says that failed passwords are counted per user name
  and /64; `docs/jobs.md` that a script with `retries` must be safe to run
  again. `docs/host-mode.md` is new and in the README's table.
- Tests: a run waits for room in the host budget; `openseat status`,
  `current_output` and `last_run` after runs; the stop of an idle instance
  of one user, with its cause and its time; the exact status of a reserved
  path in `host` mode. `tests/e2e/stage1-client.sh`, run by the `package`
  job of CI, drives the client of stage 1 against this Hub: sign in with a
  password, deploy, status, logs, delete. Run once on a development
  machine, it passed and needed no change.

### Stage 2b, milestone 1: custom domains

- An address of the kind `domain`: a host name of its own for a space,
  served at its root in `subdomain` and `host` mode.
  `openseat addresses add <space> <name> --domain`, and
  `POST /api/v1/spaces/<name>/addresses` with `"kind": "domain"`. Remove
  and set-primary take a domain too. See `docs/custom-domains.md`.
- New configuration: `content.custom_domains` (`"off"`, `"admin"`, or a
  list of suffixes), `content.certificates`,
  `content.tls_terminated_upstream`, `content.reserved_labels` and
  `limits.domains_per_space` (default 3).
- New error codes: `address.domain_not_allowed` (403) and
  `address.invalid_domain` (400). One domain beyond the limit is
  `conflict.address_limit` (409). Attaching and removing are the events
  `space.address_added` and `space.address_removed`, with the caller and
  the kind.
- The listener picks a listed certificate by the server name, an exact
  name before a wildcard. With custom domains on, a name that is not the
  Hub's, not a content name and not covered gets no certificate. A domain
  shows `"certificate": false` ("no certificate") in the address list
  then.
- On a TLS connection a request whose `Host` differs from the server name
  is answered `421`, for every host, except from a trusted proxy.
- With `content.tls_terminated_upstream`, domains are served to peers in
  `server.trusted_proxies` only, and found from `Host`.
- Content sessions at a domain have `__Host-` cookies and belong to the
  space and that address, in both modes. The code of the flow comes back in
  a redirect to the domain, also in `host` mode.
- The origin rule takes the origins of all the space's addresses that can
  be served as the space's own.
- In `host` mode, a space with a domain answers `404` under `/s/<space>/`
  and at its alias paths. Its first domain becomes its primary address; the
  CLI says both before it attaches.
- A listed certificate that cannot be used is reported at start and by
  `openseat-hub check`; the Hub starts. `check` warns when a listed suffix
  is also the suffix of the Hub host.
- The database migration `0006_custom_domains.sql` adds an index. A
  database of stage 2a is upgraded in place.
- A client older than this change still adds aliases. It cannot list the
  addresses of a space that has a custom domain.

#### Changed after the review

- A name under the content host of `host` mode cannot be attached: a page
  there could set cookies for the content host. When the last domain of a
  space is removed, its addresses on the content host are opened before
  the proxy serves them again, so a WebSocket that arrives at that moment
  is not dropped.
- In `host` mode the content host's origin is no longer an own origin of a
  space with a domain: a page of another space there cannot send it
  credentialed requests or open a WebSocket at its domain.
- With custom domains on and no `content.tls_cert`, the content names get
  the Hub's certificate again, as before the milestone.
- A content session presented at an address it was not issued for counts
  as no session: a browser goes through the content-session flow for that
  address (it was `403`), an API client is answered `401`.
- WebSockets open at `/s/<space>/` or at alias paths close when the space's
  first domain is attached in `host` mode.
- A parent of the Hub host, of the content domain or of the content host
  is refused with `address.invalid_domain`; `check` warns also when a
  listed suffix is a parent of the content domain or content host.
- A client reads an address of a kind it does not know and shows its word,
  so that the next new kind does not break it. The limits of older
  clients and of a Hub rolled back to stage 2a are documented.
- Under `content.tls_terminated_upstream` a domain's URL, `OPENSEAT_URL`
  and the content-session redirect use the default port of the scheme.
- Documented: a domain moved to another space keeps the browser's cookies
  of the earlier application.

Not tested in this milestone: a real browser at a custom domain, and a real
proxy in front of the Hub.

### Stage 2b, milestone 2: integrations and Git

- Integrations: OAuth 2.0 clients of external services, with the templates
  `github` (an OAuth App), `gitlab` (with `base_url`) and `oauth2`, of kind
  `user` or, for `oauth2` only, `service`. `openseat admin integrations
  create|list|show|update|delete|disconnect`; the client secret is read
  from a file and never shown again. See `docs/integrations.md`.
- Connecting on the Hub's pages: `GET /auth/account` and
  `POST /auth/integrations/<name>/connect|confirm|decline|disconnect`, with
  the callback at `/auth/integrations/<name>/callback`. PKCE, a sealed flow
  cookie bound to the sign-in session, and a confirmation page that names
  both accounts before anything is stored. At most three connections wait
  for confirmation per user, ten minutes, in memory only.
- `openseat integrations list|connect|disconnect`, and
  `GET /api/v1/users/me/connections`.
- Tokens are sealed and bound to their table, row and column; refreshed one
  at a time per connection with a compare-and-set on a generation; a
  refused refresh makes the connection `broken`; tokens are revoked where
  the service offers it. Client-credentials tokens are kept in memory only.
- A space's Git source: `openseat source show|set|clear` and
  `/api/v1/spaces/<name>/source`. Setting it needs a sign-in with
  `openseat login` within 15 minutes (`auth.recent_signin_required`).
- `openseat deploy --from-source`, with `--accept-source` and
  `--expect-repository|--expect-ref|--expect-path`;
  `POST .../deployments` with `from_source`. The ref is resolved to a
  commit (branch first, then tag), the archive downloaded with the caller's
  token, the top directory dropped and `path` kept, and the result checked
  as an uploaded bundle. Deployments and versions show the repository, ref
  and commit. See `docs/deploy-from-git.md`.
- The Hub's calls to services: HTTPS only, the named hosts and download
  hosts only, no loopback, link-local or private address unless listed in
  `integrations.allow_private_hosts`, 10 s and 1 MiB per call,
  `server.outbound_proxy`, redirects only for downloads (three at most, to
  the download hosts, without the token).
- New configuration: `server.outbound_proxy`, `limits.source_download`
  (default 1 GiB), `[integrations]` with `allow_private_hosts`, `ca_file`
  and `download_hosts`; `[integrations.testing]` for tests only.
- New error codes: `integration.not_found`, `integration.invalid`,
  `integration.kind_mismatch`, `auth.recent_signin_required`,
  `source.invalid`, `source.not_set`, `source.changed`,
  `source.connection_missing`, `source.not_found`, `source.too_large`,
  `source.rejected`, `source.unavailable`.
- `openseat-hub rotate-keys` encrypts every stored secret again under a new
  key.
- Every page of the Hub host now takes its style from `/auth/style.css` and
  sends `default-src 'none'; style-src 'self'; frame-ancestors 'none';
  form-action 'self'`, with the hosts of spaces (sign-in pages) or the
  services (account page) added to `form-action`.
- The database migration `0007_integrations.sql`.

Not tested in this milestone: the real GitHub and GitLab, a real browser,
and telemetry received by a collector (the scan for tokens covers the log,
the events and every answer the tests recorded).

#### Changed after the review

- From the second reading: an entry of a fetched archive that is not a
  file is written without data, whatever size it claims; a connection
  that waited more than ten minutes is revoked at the service also when
  the user confirms or declines it late; the command line remembers who
  deployed from a source, so another user of the same profile is asked.
- A deployment from a source names the integration it expects as well as
  the repository, ref and path; a source moved to another integration is
  `source.changed`. `openseat deploy --from-source` sends it, and takes
  `--expect-integration` with the other `--expect-*` options. A request
  that names no integration (an older CLI) is `400` `request.invalid`.
- `openseat deploy --from-source` remembers, per profile and space, the
  source last deployed from (in `deployed-sources.toml`), and asks, or
  needs `--accept-source` without a terminal, only when someone else set
  the source since. `--expect-*` is the way for CI.
- The CLI waits up to 45 minutes for a deployment from a source. The fetch's
  work directory is removed when its request ends, also when the request is
  cancelled, and leftovers are removed at start; the repack stops when its
  request ends. A deployment without `wait` is refused with
  `deploy.in_progress` before anything is fetched; the source is stored
  with the deployment's row in one write; a bundle fetched for a deployment
  that could not be created is removed.
- A download sends the caller's token with its first request only: a
  redirect, even to the API host, gets none. It must end within the new
  `limits.source_download_time` (default 10 minutes, 10 s to 30 min).
- A repacked entry's size is the entry's own, which may come from a PAX
  record. A ref may not have a part `.`.
- `source show|set|clear` against a Hub without the route says the Hub is
  older than the CLI.
- The address rule judges the IPv4 address inside NAT64, 6to4 and
  IPv4-compatible IPv6 addresses, and refuses `64:ff9b:1::/48`,
  `198.18.0.0/15`, `192.0.0.0/24` and `240.0.0.0/4`. With
  `server.outbound_proxy` the rule is checked against the Hub's own
  resolution: the proxy must enforce it, and `openseat-hub check` and the
  start warn. `integrations.ca_file` is trusted for every outbound call
  (documented).
- Changing an integration's scopes raises its connections' generation, and
  a refresh stores tokens only for a connection still `ok`: a refresh in
  flight cannot undo `reconnect_needed`. A refresh answered without a
  refresh token keeps the stored one. An `expires_in` out of range is kept
  in range.
- A token from the device flow was signed in when its code was approved,
  not when the CLI fetched it (`device_codes.decided_at`, in migration 7).
- At most three pending connections per user also when callbacks arrive
  together; tokens of a flow that fails after the exchange are revoked.
- Events `connection.started`, `connection.declined` and
  `connection.revoke_failed`; deleting a user asks the services to revoke
  that user's tokens.

### Stage 2b, milestone 3: the Hub socket

- Every instance and run has its own Hub socket, in `/run/openseat/h/<instance>/s`,
  named in `OPENSEAT_HUB_SOCKET`. On the `systemd` backend its directory is
  the Hub's user's with the space's group, mode 0750, and is bound
  read-only into that unit only. The Hub serves a connection only from the
  space's user (its peer credentials), binds the socket again after a
  restart, and removes the directory when the unit ends or, at start,
  when no unit is left for it. See `docs/hub-socket.md`.
- HTTP/1.1 with JSON on the socket; a body of at most 16 KiB; 10 requests
  a second with bursts of 20 per socket and five times that per space.
  Requests: `POST /v1/integrations/{name}/token`, and, with the space's
  self-access, `GET /v1/space`, `/v1/space/instances`, `/v1/space/versions`
  and `POST /v1/space/runs` (trigger `self`).
- Attaching integrations: `openseat integrations attach|detach|attached`,
  as `viewer`, `service` (administrators) or `owner` (jobs):
  `GET /api/v1/spaces/{name}/integrations`, `PUT|DELETE
  /api/v1/spaces/{name}/integrations/{integration}`,
  `POST /api/v1/spaces/{name}/owner-approval`, `GET
  /api/v1/users/me/grants` and `DELETE /api/v1/users/me/grants/{id}`. In `host`
  mode a space attached for viewers needs a custom domain.
- Consent: `GET /auth/connect`, `POST /auth/consent` and
  `POST /auth/grants/{id}/withdraw`; the grants on the account page and in
  `openseat integrations grants [--withdraw]`. The pages cannot be framed
  and check everything they are given. A grant lapses when the viewer
  connects another account or other scopes, the space changes owner, or
  the integration is detached or attached another way.
- The owner's approval: a job's owner token is handed out only while the
  space's version, settings and secrets are the owner's or approved with
  `openseat integrations approve`.
- `openseat settings -s <space> --self-access on|off`.
- Attaching, detaching, approving and self-access need a sign-in within the
  last 15 minutes.
- The metric `openseat.integration.token_requests`.
- Migration 8 (`0008_hub_socket.sql`): attached integrations, grants, and
  each space's self-access and approval, and units that may still run
  after their run ended.
- The helper's protocol is version 2. The helper still answers a request
  of version 1 in version 1, which cannot name a Hub socket directory.

#### Changed after the review

- The owner's token is judged for the whole space, since its units share
  one user and can reach each other's sockets: it is handed out only while
  the approved state is the current one, was approved by the current owner
  through an attachment the owner made, the owner's account is enabled, no
  deployment is under way, and every instance and run of the space was made
  from that state. A unit whose state the Hub does not know withholds it.
- A Hub socket closes a request that has not arrived whole within 10
  seconds and a connection after 60 seconds, serves one request per
  connection, takes at most 8 connections per socket and 40 per space, and
  waits longer after each failed accept, up to 5 seconds.
- An integration for viewers in `host` mode needs a custom domain at every
  use, not only when it is attached; the consent page checks it too.
- `POST /api/v1/spaces/{name}/owner-approval` takes the `state` the owner
  was shown and answers 409 `conflict.revision` when it changed. The
  space shows which parts changed, by whom and when, and `openseat
  integrations approve` prints them and asks before approving (`--yes`
  skips the question).
- A grant is stored only if, inside the same transaction, the
  integration is still attached for viewers, the space has the same
  owner and the viewer's account and scopes are the ones consented to.
- The consent page names the people and groups who can change the space
  and how many administrators can; it shows an error rather than a page
  it could not complete. A form given for another account or another
  attachment is shown again.
- The metric's `integration` label is an attached integration's name or
  `unknown`; database errors are logged and answered with a fixed message;
  the identity token gets one message whatever is wrong with it.
- A return path with `..` segments is refused. Grants show the account by
  name and its id. The owner can detach any integration; an administrator
  can detach a `service` one. A space's update checks the title and the
  self-access permission before it stores anything. Removing the last
  custom domain says that viewer tokens stop.
- Attaching as `owner` carries the `state` the owner was shown, like an
  approval (409 `conflict.revision` when it changed, 400 without it), and
  approves it only while nothing was ever approved for the space: neither
  attaching another integration nor detaching and attaching again approves
  a collaborator's change. `openseat integrations attach --as owner` shows
  the state and what changed, by whom, and asks first (`--yes`).
- The owner's approval names what changed where the Hub knows it: the
  number of the active version, and the names (never the values) of the
  settings and secrets a change named. Changes of settings and secrets
  record those names in their events.
- A run cancelled between being recorded as running and its unit
  existing is stopped once the unit exists: the task that looks after the
  run stops it at each look while its record says cancelled.
- The unit of a run the Hub gave up or ended without being able to stop
  it still counts for its space, as a unit of unknown state, until a later
  stop succeeds or its time limit has surely ended it. Such units are kept
  in the new table `stray_units` of migration 8, so this holds across a
  restart.
- A deployment under way is looked for among all the space's deployments
  that are not over, not only the newest.
- `docs/hub-socket.md` and `docs/jobs.md` say that the owner's approval
  does not cover the space's data directory, which every version's units
  can write and the approved code may read.
- An instance started for one user (`identity = "start"`) is sent the
  identity token `X-OpenSeat-Identity` of each request's viewer, as stage
  2b §5 expects, so that it can ask for that viewer's token; it still gets
  no `X-OpenSeat-User` or `X-OpenSeat-Groups`.
- `limits.hub_socket_connections` (4096 by default) caps the connections
  open at once on all the Hub sockets together; one beyond it is closed at
  once.
- `PATCH /api/v1/spaces/{name}` stores the settings first, with the
  revision the caller read, and the title and self-access only once the
  settings were accepted: a refused request changes nothing.
- The test of overlapping runs checks exact statuses, that the
  unapproved run's own socket is refused, and that the unapproved run is
  refused when it asks on the approved run's socket.
- The owner's own change approves only the part it changed (the version
  with the settings, the settings, or the secrets); a part the owner never
  approved is no longer filled with its current value, which could be a
  collaborator's the owner never saw. This is stricter than §6 of the
  design, where the owner's change records the whole resulting state.
  Attaching as `owner` approves the state the owner was shown while the
  space has no complete approval by its current owner, not only while
  nothing was ever approved; a previous owner's approved parts do not
  count for the new owner.
- A run whose row says it was cancelled ends `cancelled`, however else
  it ended: one whose start failed after the cancellation is no longer
  ended `lost` and tried again, and one cancelled between the Hub reading
  its end and storing it is no longer recorded `succeeded`. The store
  does not publish the output of a run marked cancelled, so a cancelled
  run publishes nothing; a cancellation that arrives after the output
  was published comes too late, and the run stays `succeeded`
  (`docs/jobs.md`). A run cancelled before its unit is started is not
  started.
- A run's time limit is stored with the run when it starts (the column
  `runs.time_limit` of migration 8). The Hub's bound on the run and on its
  unit once it is a unit of unknown state uses it, so a lower
  `run_timeout` set while the run goes, also across a restart of the Hub,
  no longer gives the run up or forgets its unit early.
- A start that fails may have made the unit (a helper whose answer came
  too late): the Hub stops it, and if that fails records it as a unit of
  unknown state and does not try the run again.
- `limits.hub_socket_connections` must be at least 160, 4 times the 40
  connections one space may hold; a configuration with less is refused.
- `PATCH /api/v1/spaces/{name}` stores the title and the self-access
  together, in one update that checks the space's revision (the one the
  caller read, or the one the request's settings left), and no longer
  reads the space again and retries on a conflict. A request that sets
  them together with settings that restart the instances (`202`) is
  refused with `400` `request.invalid`. Self-access raises the space's
  revision.
- `docs/hub-socket.md` says that the time a unit of unknown state counts
  ends by the wall clock, so a clock set forward ends it early.
- Tests: a cancelled run whose start fails, a run cancelled while its end
  is stored, a time limit lowered while a run goes and the Hub restarts,
  a failed start whose unit cannot be stopped, and the exact bound of
  such a unit.
- The approval keeps the time each part was last approved (columns
  `approved_version_at`, `approved_settings_at` and `approved_secrets_at`
  of `space_hub`, in place of `approved_at`), and the owner is shown every
  change to an unapproved part since that part's own approval: a later
  approval of another part no longer hides who changed it and what.
- `PATCH /api/v1/spaces/{name}` stores the title and the self-access in
  the same transaction as settings that apply at once, on the revision the
  caller read: a conflict stores nothing, so the CLI's one retry sends the
  whole request again safely. Settings that restart the instances are
  refused with `400` `request.invalid` while a title or a self-access is
  given, also when a deployment in between makes them need a restart,
  before any change starts; the request no longer answers `409` after
  starting the change.
- A start that fails with an error that does not show that no unit was
  made (any error but `run.failed`, such as a helper whose answer did not
  come in time) counts as a unit of unknown state until its time limit
  has surely ended it, also when the stop that follows finds nothing,
  since the unit may appear afterwards; it is stopped again from time to
  time, and the run is not tried again. Before, a stop that found nothing
  counted as stopped and the run was tried again beside a unit that could
  still appear.
- A Hub socket that refuses a request for its rate logs it, at most once
  a second per socket: which allowance refused (the socket's or the
  space's), what it held, the time since a request last took from it, the
  requests the socket admitted in the last second and the refusals since
  the last such line. No token or identity is in it.
- The Hub socket test shows the Hub's log with every unexpected answer on
  a socket. That log explained a `429` `request.rate_limited` seen three
  times on a fast host without systemd: after the Hub's restart the test
  made 22 requests on one socket in 0.3 seconds, more than the allowance
  of 20. The test now makes its requests no faster than the allowance
  refills, except where it tests the limit. The Hub was right.
- `docs/hub-socket.md` says that `limits.hub_socket_connections` at its
  least, 160, lets four spaces fill it.
- Migration 8 (`0008_hub_socket.sql`) was changed during this milestone,
  before any release: a development database already at version 8 does
  not match it and must be made again.

### Found on a first installation on Ubuntu 26.04

- On one Ubuntu 26.04 host (kernel 7.0, systemd 259, Python 3.14 only)
  the package built on Ubuntu 24.04 was installed with `apt-get`. The
  `pasta` profile of AppArmor that Ubuntu 26.04's `passt` ships refused
  `pasta` the namespaces under `/run/openseat-netns`, so every network
  unit failed and `check` reported 27 attempts not attempted, saying only
  that the probe unit ended or ran out of time. With the line
  `/run/openseat-netns/{,*} r,` added to that profile by hand, `check`
  reported all six protections present, and FastAPI, a Python script job
  and Shiny for Python (its WebSocket through Caddy) were deployed and
  worked (`docs/platforms.md`).
- The package's own profile was tried on that Ubuntu 26.04 host with
  Ubuntu's file restored: `pasta` ran under `openseat-pasta`, `check`
  reported 40 attempts refused, and with the profile unloaded `check`
  named the network unit, quoted `pasta` and gave the command to load it.
- After a reading of the change: the lines quoted from a network unit's
  journal have their control characters replaced by `?`, and the program
  that reads the journal is ended after two seconds.
- The package ships an AppArmor profile for `pasta` of its own,
  `/etc/apparmor.d/openseat-pasta` (a configuration file), loads it at
  installation where AppArmor is enabled and unloads it on removal; the
  network units ask systemd to run `pasta` under it (`AppArmorProfile=`,
  ignored where AppArmor or the profile is absent). No file of `passt` is
  changed. Not yet run on any host with AppArmor.
- A network namespace that cannot be made is named. When a network unit
  fails at its start, or after it started and took its probe unit with it,
  the probe's checks and the helper's log say that the network namespace
  of that unit could not be made, quote what `pasta` wrote to the journal
  (read with `journalctl`) and, where AppArmor is enabled and `pasta` was
  refused, name the fix: load the package's profile, or the line to add.
  An instance whose network unit fails at its start gets the same reason.
- Probe attempts not made for the same reason are named together where
  a protection is judged, and `check` gives the reason once and "the same
  reason as above" for the others.
- `docs/install.md` describes the Ubuntu 26.04 installation and the
  reverse proxy that was run there: Caddy in front of `127.0.0.1:8080`,
  with on-demand certificates limited by an `ask` endpoint to single-label
  names under the content domain. `docs/troubleshooting.md` has an entry
  for `pasta` refused its namespace.

### Stage 3b, step 1: Hub API additions, usable without the extension

- A space may be created without a type (`POST /spaces` with no `type`, or
  an empty one). It lists with an empty `type` and `kind`, answers
  `space.not_deployed`, takes a title, refuses settings, a schedule and
  mail with `409 space.no_type`, and takes the type of its first
  deployment.
- External names and numbers: `POST /spaces` takes `external: {"name"}`.
  A space so made gets `external: {"name", "id"}`; the number is never
  given again, even after a deletion. One owner cannot have two spaces
  with the same non-empty external name (`409
  space.external_name_taken`).
- `GET /spaces` takes `id`, `external`, `external_name`, `external_id` and
  `role=collaborator`; `owner=me` means the caller.
- Foreign bundles: `POST /spaces/{name}/foreign-bundles?format=` holds an
  archive of another program, checked as it arrives with the rules of an
  upload, under `<data_dir>/held/<space id>/<id>.tar.gz`. A space holds
  one; a new upload replaces it; it is kept for an hour. An unknown format
  is `400 foreign.format_unknown`. `POST /spaces/{name}/deployments` with
  `foreign_bundle_id` converts it in a new first phase, `convert`, with
  the converter of its format, and stores the result as an ordinary
  bundle. The table of converters is empty in this release; tests add
  one. A generated file wins over the archive's file of the same name,
  and the log says so. A deployment from a held archive stops a space
  following its branch (`superseded`), with the notice as the log's
  first line.
- `keep_settings` on a deployment, as on a rollback; `openseat deploy
  --keep-settings`. An owner's deployment or rollback with it approves the
  version only, not the settings (C29).
- `PUT /spaces/{name}/secrets` sets and removes several secrets in one
  change; `openseat secrets set` with several names uses it.
- `GET /interpreters` lists the Python and R versions and the tools, without
  their paths.
- `/auth/spaces/<id>`: a read-only page of a space for a signed-in person.
- `[compat] connect_identity` in the project file is read and stored with
  the settings; nothing acts on it yet.
- `openseat status` shows the external name and number.
- Migration 0012: `spaces.external_name`, `spaces.external_id`, the table
  `foreign_bundles`, and a deployment without a bundle until its
  conversion.
- The clean-up deletes a space without a type that a client made (one with
  an external number) a day after its last upload or deployment, and held
  archives after their hour, except one a deployment is converting.
- Error codes: `space.no_type`, `space.external_name_taken`,
  `foreign.format_unknown`, `foreign.not_held`, and six `connect.*` codes
  that later pieces produce.

Departures from the design, where it was silent or simpler was safer:

- A space without a type is stored with an empty type and the `service`
  kind as a placeholder; the API shows both as empty.
- Only the person who uploaded a held archive may deploy it; anyone else
  gets `foreign.not_held`, like a deployment after its hour.
- A converter does not know the space's name, so the Hub writes the
  project file itself, or renames the one the converter adds.
- An archive without a lockfile that would need packages resolved fails
  with `connect.resolve_failed`; resolving is a later piece.
- `keep_settings` is refused for a deployment from a Git source.
- The batch takes `force`; removing a secret that is not set is no error.
- A conversion that fails keeps the held archive, so the client can
  deploy again without uploading.
- Links in a held archive are not kept in the converted bundle.
- A held upload marks the space as used (`updated_at`), so that the
  clean-up counts from the last upload after the archive is gone.

### Stage 3b, milestone 1, piece A: the Connect extension, tokens and registering

- `[extensions.connect] enabled` (off by default) mounts the Posit Connect
  extension under `/__api__` on the Hub's host. It acts only through the
  Hub's own API, inside the process, with the caller's token. The Hub
  admits the extension's requests only to eleven of its routes
  (`users/me`, `interpreters`, listing, creating and changing spaces,
  secrets, foreign bundles, and starting and reading deployments); any
  other is `403 auth.forbidden`, whatever the token. Each such request is
  recorded in the event `extension.request`, with the token's id, the
  operation and the publisher's address.
- A second form of token, `connect`: 32 letters and digits, stored as a
  hash like any token. It is taken only under `/__api__` while the
  extension is on; elsewhere it is `401 auth.invalid_credentials` without
  a lookup. Scopes `deploy`, or `read` with one `deploy:<space>`; 90 days
  by default; only for oneself; needs a sign-in within the last 15
  minutes. With the extension off, `409 connect.disabled`. `GET /tokens`
  and `POST /tokens` gain `form`.
- `auth.token_max_lifetime` (default `365d`, at least a day) bounds every
  token created from now on.
- Sign-in sessions record when their person signed in. The account page
  gains "Tokens for Posit Connect's clients": the list, a revoke button
  each, and a form that needs a session signed in within 15 minutes and
  otherwise sends the person to sign in again and back.
- Registering: `server_settings` (Connect `2025.05.0`), `v1/user`,
  `users/current` and `me` (with the account's number as `id`), the
  settings Publisher reads, and `POST /tokens` answered `501` with the
  steps. Anything else is `501` in Connect's form. The metric
  `openseat.connect.requests` counts by route, with `other` for the rest.
- Users have a number, never given again (`number` in `GET /users/me`).
- The proxy removes from requests to spaces an `Authorization` header that
  carries a Hub token of either form.
- CLI: `openseat tokens create --connect --label <text> [--expires
  <duration>] [--space <name>]`; `--expires` also takes a duration; `tokens
  list` shows the form.
- `openseat-hub check` says whether the extension is on.
- Migration 0013: `tokens.form`, `users.number` with the counter
  `user_numbers`, `sessions.signed_in_at`.

Departures from the design, where it was silent or simpler was safer:

- A default expiry (30 or 90 days, and the tokens of `openseat login` and
  of the device sign-in) is cut to `auth.token_max_lifetime`; only an
  expiry asked for is refused.
- A Connect-form token cannot be made for another user, even by an
  administrator.
- A Hub token (`ost_`) is also taken as a key under `/__api__`.
- The audit record of an extension request is an event, `extension.request`,
  one per inner request, refusals included.
- The `server_settings` endpoints that need a key check it by reading the
  caller's account.
- Every `401` of a key, and every `404`, has one fixed text, so that an
  answer does not tell which keys or items exist.
- `/__api__/content/{guid}/` and the content requests are left to the next
  piece.

#### Changed after the review

- `openseat secrets set` with one malformed name fails with
  `settings.invalid` again, as before the batch. With several names, a
  malformed one is a usage error (exit 2), since it is most likely a value
  given as an argument.
- A space without a type answers `409 space.no_type` to a run, a schedule,
  mail and attaching an integration as its owner, instead of calling
  itself a service. A deployment that fails before a typeless space has a
  type is counted with the content type `none` in the metrics.
- `/auth/spaces/<id>` reads only the end of the newest deployment's log.
- The `convert` phase: a path in the archive's description that cannot be
  in a bundle, and a link named among the files kept, refuse the archive
  with `deploy.bundle_rejected` and a message for the publisher, instead of
  `deploy.interrupted` or an internal error. A conversion that takes too
  long fails with the new code `foreign.convert_timeout`, not
  `plan.script_limit`.
- The batch secret request goes through the batch's own rules whatever the
  number of names: `{"unset": ["X"]}` with `X` not set succeeds instead of
  replacing the instances and then failing with `request.not_found`. A
  batch that only removes secrets that are not set changes nothing,
  replaces no instance and approves nothing. One request names at most 100
  secrets (`400 request.invalid`). The single-secret routes keep their
  strict answers.
- `[compat]` describes the bundle, not the owner's choice: a deployment
  from a foreign bundle takes it from the generated project file even with
  `keep_settings`, so a Connect publish to a space first deployed with the
  Hub's CLI turns `connect_identity` on. An ordinary deployment with
  `keep_settings` keeps it. `[compat]` is no part of the settings the
  owner approves: it changes only what the proxy tells the application.
- Held archives: a space holds one per uploader, so a collaborator's upload
  no longer replaces the archive another person's deployment is about to
  use. A person's new upload replaces only their own, and never one that a
  deployment not yet over names, nor one that a deployment waiting for the
  space's lock (`--wait`) names. A space holds at most 8; the next upload
  is refused with `409 deploy.in_progress`. The clean-up keeps an expired
  archive while a deployment needs it. Migration 0012 no longer makes
  `foreign_bundles.space_id` unique.
- The `convert` phase records the stored bundle on the deployment before it
  deletes the held archive, so a restart at any moment leaves either the
  archive or a deployment that names its bundle. Files under `held/` that
  no row names (left by a crash) are deleted at start, and by the clean-up
  once five minutes old; unfinished uploads and conversions there an hour
  old go too.
- The clean-up of spaces without a type looks at each space again under
  its lock, keeps one with a deployment not over, an unexpired or claimed
  archive, or an upload under way, and reports a space it cannot delete
  and goes on with the others.
- `docs/upgrade.md` says that a client of an earlier release cannot read a
  space without a type (`kind` empty) or a deployment without a bundle
  (`bundle_id` null, state `converting`): upgrade the client with the Hub.

#### Changed after the second review

- The proxy removes `Authorization` when any piece of it, split at spaces,
  tabs and commas, begins with `ost_` or `osc_` or is 32 letters and
  digits, whatever the scheme. An application whose own credentials have
  that shape loses them unless the caller uses `X-OpenSeat-Auth` or the
  space sets `pass_authorization`.
- `X-OpenSeat-Auth: Bearer <token>` (or the bare token) carries the
  caller's Hub token to a space instead of `Authorization`, which then
  reaches the application unchanged, except one with an `ost_` or `osc_`
  piece. It comes before a Hub token in `Authorization` and before the
  session cookie; one that is sent twice, malformed, unknown, expired or of
  Connect's form is `401 auth.invalid_credentials`, also on a public space.
  It is never passed on. It is read for content only, not by the Hub's API.
- `[session] pass_authorization = true` passes a client's `Authorization`
  to the application without `X-OpenSeat-Auth`, for public spaces whose
  callers have no Hub token. A value with an `ost_` or `osc_` piece, or a
  piece that is a Connect key the Hub issued (also revoked or expired, or
  when that cannot be checked), is still removed. Authentication is as
  before. Migration 0013 keeps the hashes of Connect keys that are gone.
- The event `extension.request` is recorded for a resolved caller and for
  the gate's own refusals; a wrong key's `401` is counted in the metric
  only.
- An asked expiry up to five minutes beyond `auth.token_max_lifetime` is
  cut to the maximum instead of refused, since `--expires 365d` is counted
  on the client's clock.
- The account page offers lifetimes within the maximum, lists only tokens
  that have not expired, with their last use, says when its list could not
  be read, and states the label limit in bytes. An account linked to an
  OpenID Connect provider signs in again there, with `prompt=login` and
  `max_age=0`, before the page makes a token.
- `GET /users` reads each user's number with the user rows.

### Stage 3b, milestone 1, piece B: content items, names, environment, the content check

- Content items through the Connect extension: `POST /__api__/v1/content`
  makes a space without a type, with the client's name as its external
  name; `GET /v1/content/{guid}`, `GET /v1/content` (with `?name=`, exact,
  the caller's own content only) and `PATCH /v1/content/{guid}` (the title
  only; `name`, `description` and runtime fields are ignored and never
  rename anything). R's lookups `GET /applications?filter=account_id:<n>&
  filter=name:<name>&count=&start=` and `GET /applications/{id}` answer as
  R pages them; another user's number gives an empty list, an unknown
  filter `400`.
- Space names made from the client's name: lower case, other characters
  as `-`, `c-` before a leading digit, at most 50 characters. A clash with
  an existing space tries `-2` to `-9`, then random suffixes; an empty,
  reserved or unusable name (Publisher sends `""`) gives `content-` and six
  random characters. A second item of the same non-empty name for one
  owner is `409` (`space.external_name_taken`).
- `GET` and `PATCH /v1/content/{guid}/environment`: variables are the
  space's secrets, set and removed (`"value": null`) as one change through
  the batch request; answers list names only, never values. `CONNECT_` and
  `OPENSEAT_` names are refused with `settings.reserved_name`.
- `/content/{guid}/` and every path below it on the Hub's host: with a key,
  `200` and a short text when the space has an active version, else `404`;
  never forwarded to the space. Without a key, a `302` to
  `/auth/spaces/<guid>` for every well-formed guid, made without a lookup.
- A guid of a space that does not exist, was made with the Hub's tools, or
  where the caller is not owner or collaborator, is the same `404` on every
  content, environment and check request.
- The Hub's gate admits the extension's requests only with the query keys
  the extension sends to each route, and refuses paths with `.` or `..`
  segments or an encoded slash, backslash, dot or `%`.
- `GET /spaces` items gain `owner_id`, `created_at` and `revision`.

Departures from the design, where it was silent or simpler was safer:

- `DELETE /v1/content/{guid}` stays `501`, as the request table says;
  content is deleted with `openseat delete`.
- `last_deployed_time` is the space's last change while it has an active
  version: the list of spaces has no time of activation.
- Lists gather at most 1000 items; `applications` answers at most 1000 per
  page.
- A `PATCH …/environment` names at most 100 variables, the Hub's batch
  limit; the last mention of a name wins. Its answer lists the names as
  they will be once the Hub's change of the secrets is done, which may be
  after the answer.
- The content check answers `GET` and `HEAD` only; other methods get the
  not-found form.

### Stage 3b, milestone 1, piece D: upload, deploy, tasks, identity

- `POST /__api__/v1/content/{guid}/bundles`: the archive is passed to
  `POST /spaces/{name}/foreign-bundles?format=connect` as it arrives, never
  kept in memory, raw or chunked, with any `Content-Type` or none. A
  `multipart/form-data` body is `400` `connect.upload_unsupported` (C15);
  a body that does not begin as gzip is `400`; the size is bounded by
  `limits.bundle_size`, refused before a byte is read when
  `Content-Length` says so. An upload may take at most 30 minutes and wait
  at most a minute for its next bytes; a user sends at most two at once.
  An upload that ends early or is refused leaves nothing held.
- `POST /__api__/v1/content/{guid}/deploy` `{bundle_id}`: a deployment
  from the held bundle with `keep_settings`; the answer `202`
  `{"task_id": <deployment id>}`. `"activate": false` is `400`
  `connect.draft_unsupported` (C15); a missing `bundle_id` is `400`.
- `GET /__api__/v1/tasks/{id}?first=&wait=`: the deployment's log as
  lines (the space's name first, then the conversion's lines, each
  phase's start and end, and the build's lines), `last`, `finished`,
  `code` and `error` (`<hub code>: <message>`). When the deployment has
  ended, the last lines name the version, its address and the space's
  page, or the error and the page's log. `wait` follows the log until a
  new line or the end, for at most 20 seconds; it counts towards the
  Hub's limit of followed streams per user, past which a poll answers at
  once. A task is found only for an extension-made space the caller may
  deploy to; anything else is the uniform `404`.
- `[compat] connect_identity`: the proxy adds
  `RStudio-Connect-Credentials: {"user": …, "groups": […]}` for a
  signed-in viewer of a space that has it on (every space published
  through the extension). Names beyond ASCII are written as JSON escapes.
  Connect's variables (`CONNECT_SERVER` and the rest) are still not set.
- The inner route `GET /spaces` takes the query key `q`, with which a
  task finds its space by the name its deployment gives.
- Tests: `crates/openseat-hub/tests/connect_deploy.rs`, with the recorded
  publishing journeys replayed, and the real `rsconnect-python` and R
  `rsconnect` when `OPENSEAT_RSCONNECT` and `OPENSEAT_RSCRIPT` name them.

### Hardening: deployment logs, uploads, task polls

- Following a deployment's log (`GET /deployments/{id}/log?follow=true`)
  no longer reads the whole log: the follower reads it a page of 1 MiB at
  a time on a thread for blocking work, then the events as they are
  written, without losing or repeating one between the two; a follower
  too slow for the channel, or one that sees a gap, reads the file again
  from its last id. A read without `follow` finds its first event by a
  binary search over the file that reads only each line's id, and reads
  off the runtime's threads, so a page costs the same at the end of a long
  log as at its start. Reopening a log after a restart counts its events
  without keeping them. The logs of instances, builds and runs are
  separate code, read from a byte offset, and were not affected.
- Uploads of bundles of this Hub (`POST /spaces/{name}/bundles`) are
  bounded as those of foreign bundles were, by one mechanism for both,
  with places of their own for each kind: `limits.uploads_per_user` (2)
  of one user and `limits.concurrent_uploads` (32, up from 16 for foreign
  bundles) of everyone, `429` `auth.throttled` beyond. An upload takes at
  most `limits.upload_time` (30 minutes), sends some bytes in its first
  minute and at least `limits.upload_min_per_minute` (64 KiB) in every
  minute after it, in place of the bare minute without bytes, which let a
  byte a minute hold a place for half an hour; a slower one is `408`
  `request.timeout`, and what arrived is removed. A place is held until
  the thread that unpacks or checks the archive has ended. The settings
  are in `[limits]`, checked by `openseat-hub check`.
- A connection the Hub closes is closed politely: after its answer, what
  the client still sends is read and dropped (at most 64 MiB, for at most
  10 seconds) before the socket is closed, so that a client which sends a
  large body before it reads gets an early refusal and not a reset. The
  refusals of uploads no longer read a part of the body themselves.
- Connect extension: a user's ninth task poll at once waits up to three
  seconds (never more than its `wait`) for a place and otherwise answers
  that nothing is new, instead of `429`, which the clients take as the
  end of the deployment. When a deployment's log is gone, the end
  lines of a task begin where the client asks and are no longer lost.
- CI installs rsconnect-python and its dependencies at exact versions with
  hashes (`.github/requirements/rsconnect-python.txt`) and R's `rsconnect`
  and `shiny` from a dated Package Manager snapshot. The tests of the
  real clients fail instead of skipping where `OPENSEAT_REQUIRE_CLIENTS=1`,
  which the CI step that runs them sets.
- Not changed: the `name` filter of the spaces list reads access rules
  only for a space that exists; the small difference in time this makes
  is accepted.

### Hardening, follow-up: uploads, polite close, logs, task polls

- Changed for the CLI: `openseat deploy` uploads are bounded by
  `limits.upload_time` like all others. Its default is now 2 hours (it
  was 30 minutes), so that a bundle of 1 GiB arrives over a slow link.
  The Hub warns at start, and does not refuse, when `limits.bundle_size`
  divided by `limits.upload_time` is above 1 MiB a second. When the
  connection is reset or closed during an upload, the CLI says that the
  Hub may have refused it as too slow or too long and where the limits
  are set; a `408` it can read shows the Hub's message, which now names
  the settings.
- The pace of an upload counts only the time spent waiting on the
  client: the time the Hub spends passing bytes to the thread that
  unpacks them no longer counts against the client.
- The polite close lingers only when a request body was left unread, as
  the framing guard knows where each request ends; never for an upgraded
  connection (a WebSocket); for at most 256 connections at once, beyond
  which a connection is closed at once; and with a buffer of 8 KiB made
  only when lingering begins. An idle connection is closed at once.
- Connect extension: the most uploads of one user is
  `limits.uploads_per_user`, no longer a fixed 2. Its own reading of the
  rest of a refused body (2 seconds, 1 MiB) is removed; the listener's
  polite close covers it.
- Connect extension: a poll beyond the per-user limit always waits the 3
  seconds for a place before it answers that nothing is new, even with
  `wait=0`, so that a client cannot spin. A Hub answer that breaks off
  while the extension checks whether a log is empty is an error of the
  poll, not an empty log.
- Deployment logs: a read of a page that fails on its thread is tried
  once more, then logged; the follower ends with an error and the stream
  ends, so that the client resumes after its last event, instead of the
  failure reading as the end of the log. A read without `follow` answers
  an error. Reopening a log counts its events on a thread for blocking
  work, and a file that does not end with a line break gets one first,
  so that the next event is not joined to a partial line.
- Accepted: a client that keeps to exactly `limits.upload_min_per_minute`
  holds its place until `limits.upload_time` ends. Raise
  `upload_min_per_minute` to free places sooner.

### Stage 3b, milestone 2: documents and the `static` type

- A built-in job type `static` (in the Hub's core, not the extension):
  finished files served as they are. Settings `directory` (default `.`)
  and `index` (default `index.html`, a name in `directory`). A
  deployment copies the directory into the output with
  `/bin/cp -R -P -- <directory>/. {output}`, without an environment, and
  the output is served with the rules of every job's output: access
  first, `nosniff`, `ETag`, `Cache-Control`, no path out of the output.
  A link in the directory is copied as a link and the output refused
  with `run.output_refused`; a page the bundle lacks, or an `index` with
  `/`, fails the plan with `plan.invalid_project_file`. `openseat init`
  offers it for an `index.html` and no lockfile, below every other type.
- The Connect converter publishes the document modes: `quarto-static` as
  `quarto`, `rmd-static` as `rmarkdown` and `static` as `static`; the Hub
  registers it with the `static` type on. For `static` the log says what
  is served beyond the pages (`manifest.json` and the project file when
  the page is at the top; the count of files outside the page's
  directory otherwise) and that the manifest's interpreter is not used. A
  manifest with `has_parameters` is logged: the document is rendered
  with its defaults. `jupyter-static`, the Shiny document modes and every
  other mode stay `connect.mode_unsupported`.
- `openseat init` takes `quarto-static`, `rmd-static` and `static` from a
  Connect manifest as a hint of the type.
- Tests: `crates/openseat-content/tests/jobs.rs` (the plan and detection),
  `crates/openseat-ext-connect/tests/convert.rs` (the document modes and
  hostile pages), `crates/openseat-hub/tests/static_type.rs` (a `static`
  bundle deployed and fetched through the proxy, access, a refused link,
  and the recorded finished HTML of both of Connect's clients through
  the extension).

### Stage 3c, piece 3c.2-B: fixes from the security review of sign-in with host accounts

- A success gives back its own count on the address counter and on the
  provider's budget: an office behind one address no longer locks itself
  out after 20 sign-ins, and the budget counts failures only.
- Beyond the budget, attempts from unknown browsers pass a bucket (5 at
  once, one more every 10 seconds); the answer says sign-in with host
  accounts is being slowed down because of many failed attempts.
- The password exchange counts as a known browser when it carries a valid
  token of the same account; `openseat login --provider` sends the stored
  token of the Hub. The API's `429` names the browser as the way that
  still works, and the API's error answers now carry `Retry-After` from
  `retry_after_seconds`.
- One check of a name at a time and four of an address: another gets the
  new code `auth.busy` (`503`, `Retry-After: 5`) and is not counted. A full
  queue answers `auth.busy` too.
- Known browsers, the token of the exchange and the host password typed
  again have 30 failures a name an hour; then the name's counter applies
  to them. Five wrong passwords typed again for the `admin` scope end the
  session. Signing out takes the account out of `openseat_known`.
- Plain HTTP carries a host password only from a loopback peer with no
  forwarding header to a Hub whose `hub_host` is a loopback name; the
  device page passes how the request came. A `pam` provider on a plain
  HTTP Hub also needs a loopback `listen`.
- `openseat login --provider` refuses plain HTTP to another machine, and a
  provider the Hub's meta does not list as `pam`.
- The counters of a name also apply to the account name the program
  answers with. The failure that uses up a counter's free failures is
  answered as throttled, as its delay starts.
- The visitor no longer sees the socket or the reason when the program
  cannot be used; the Hub's log has them. Refusal events answered without
  the program are capped at 10 a minute for the provider, the rest counted
  in `sign_in.refused_suppressed`. A refusal makes the same look-ups for
  every name. `TokenRequest`'s `Debug` shows neither name nor password.

### Stage 3c, piece 3c.2-B: sign-in with host accounts

- A provider of `type = "pam"` in `[[auth.providers]]`: the accounts of the
  Hub's host, checked by `openseat-pam` over its socket (`socket`, default
  `/run/openseat-pam/pam.sock`). At most one; it takes no client, and is
  refused unless the Hub serves HTTPS or its `hub_host` is a loopback
  name. Its recorded issuer is `pam:<machine id>`.
- The sign-in page shows a second form for it, posted to
  `POST /auth/signin/<id>`. `POST /api/v1/auth/token` takes `provider`, and
  `openseat login --password --provider <id>` uses it. A host password that
  arrived over plain HTTP from another machine is refused with `400`.
- An identity is the pair `<uid>:<name>` from the program's answer; a uid
  or name linked under another pairing is refused with the new code
  `auth.account_mismatch` (`403`) and the event `sign_in.account_mismatch`.
  Group names with a control character are dropped.
- Throttles in `login_attempts`, without a migration: a name from one
  address, a name from any address, an address with any name, and a
  budget of failures per hour for the provider (`failure_budget`, default
  200), with the event `sign_in.failure_budget_exceeded`. A browser that
  signed in to the account before (the cookie `openseat_known`, 90 days)
  passes the name's counter and the budget.
- At most 16 requests at the program at once, 4 of them kept for known
  browsers and for the `admin` scope; others wait up to 10 seconds, and an
  answer may take 25.
- The `admin` scope of a device request is granted to an account whose only
  way to sign in is a host account by typing the host password again.
- `openseat-hub check` asks the program for its version and warns about
  the PAM stack.
- New metrics `openseat.pam.wait.duration` and
  `openseat.sign_in.budget_exceeded`. Sign-ins with host accounts (the
  form, the password exchange and the password typed again for the
  `admin` scope) are counted in `openseat.sign_in.attempts` under the
  provider's id, with the outcomes of the other providers.
- `GET /api/v1/meta` names the provider's `kind`, `pam`, as for the
  other providers.
- Tests: `crates/openseat-auth/src/pam/tests.rs` and
  `crates/openseat-hub/tests/sign_in_pam.rs` against a stand-in program;
  `crates/openseat-hub/tests/e2e_pam.rs` against the real program, the
  sixth program of `scripts/host-tests.sh`.

### Stage 3d, milestone 1: parameters of a job

- A project file declares parameters in `[params]`: a name, a type
  (`string`, `integer`, `number`, `boolean` or `date`), a default and, for
  strings and integers, `choices`. At most 32. The declarations are
  checked in the plan phase (`params.invalid`) and stored with the
  version. A space without `[params]` has the plan, and the spec hash, it
  had before.
- Every run gets every parameter, given or from its default. The script
  types get `OPENSEAT_PARAM_<name>` variables; `quarto` and `rmarkdown`
  get a JSON file, `.openseat-params.json`, at the top of the run's copy
  of the bundle. No value is ever on a command line. `quarto` with Python
  needs `papermill`; a bundle with Quarto's `_freeze/` or a cache is
  refused with parameters declared. Every run of a job gets
  `OPENSEAT_VARIANT`, empty until variants exist.
- A foreign bundle keeps the declarations of the active version.
- Values for one run of a script: `openseat run <space> --param
  name=value`, or `{"params": {...}}` in `POST /spaces/{name}/runs`. They
  are checked against the active version's declarations
  (`400 params.invalid`, naming the parameter, never the value). A
  document takes none (`409 params.use_variant`). On a space with an
  integration attached as `owner`, only the owner gives values
  (`403 params.owner_only`).
- A run's complete values are stored with it and shown with it (`params`
  in a run, `openseat runs show`); the event `run.queued` names the
  parameters given, never their values. A retry keeps the values, the
  version and the requester.
- A run with values given by anyone but the space's current owner gets no
  state, so while it runs no unit of the space is given the owner's
  token (`integration.owner_approval_needed`), even if the integration
  was attached after the run was asked for; its retries too.
- `GET /spaces/{name}/params` and `openseat params <space>` show the
  declarations.
- Migration 0015 (named 14 in the design; stage 3c took 14):
  `versions.params`, `runs.params` and `runs.params_given`.
- A parameter may not be named `n`, `y`, `yes`, `no`, `on`, `off`,
  `true` or `false`, in any case, which R's YAML reader turns into
  booleans. A date is of a year from 0001 to 9999. A directory named
  `.openseat-params.json` at the top of a bundle fails the plan phase.
  Stored declarations are read by their structure only, so a rule added
  later leaves old versions readable.
- The Hub refuses to start on a database that has a migration but lacks
  one numbered below it (made by a development build), and names the
  missing number.
- Tests: `crates/openseat-types/src/params.rs`,
  `crates/openseat-content/tests/params.rs`,
  `crates/openseat-deploy/tests/params.rs` (values, refusals, the owner's
  token withheld from a collaborator's run and its retry),
  `crates/openseat-hub/tests/e2e_params.rs` (the fixtures with their
  defaults, a script run with values, hostile values, no value in a
  command line, and the owner's token against the stand-ins).

#### Changed after the review

- Whether a run with values may have the owner's token is judged at each
  request against the space's owner of that moment, not once at launch:
  a run with the earlier owner's values loses it when the space gets
  another owner (M1).
- `openseat run --param` against a Hub older than parameters fails and
  names the run that Hub started with the defaults, so that it can be
  cancelled (M2).
- A queued run, and a retry, read their stored values by structure, as
  stored declarations are read; only given values are checked strictly,
  when the run is asked for (L1).
- `docs/jobs.md` says that a run with a collaborator's values withholds
  the owner's token from every unit of the space, and that the owner can
  cancel it (L2).
- On a space with an integration attached as `owner`, a collaborator's
  values are refused with `params.owner_only` before any other check
  (L3).
- A request whose `params` names a parameter twice is refused
  (`400 params.invalid`, naming the parameter) (L4).

### Stage 3d, piece 3d.2-A1: variants in the settings and the store

- A project file of a document declares variants in `[variants.<name>]`:
  values for some parameters, and a schedule. A name is lowercase
  letters, digits and single hyphens, at most 40 characters. At most
  `limits.run_queue − 1`, and never more than 32; a space over a lowered
  limit keeps its variants and adds none. The plan phase, and a rollback
  that keeps the settings, refuse variants that break a rule
  (`variants.invalid`, naming the variant and the parameter, never a
  value). The variants are settings: the owner's approval covers them,
  and a space without them has the settings digest it had before. The
  event `variants.changed` names the variants added, changed and
  removed. The schedules of variants are checked but do not fire yet.
- A run of a variant (`{"variant": "<name>"}` in `POST
  /spaces/{name}/runs`) renders the variant's complete values; with
  values as well it is refused (`params.invalid`); an unknown name is
  refused (`404 variants.unknown`). `OPENSEAT_VARIANT` names it. Its
  output is published to the variant only, and only while the variant's
  complete values are those it rendered; when they change, the variant
  has no output until a run with the new values publishes. `concurrency`
  applies to each variant; `limits.runs_per_space` and
  `limits.run_queue` to the space. A failed run of a variant mails the
  default's `on_failure`; a successful one sends no mail yet.
- Migration 0016 (named 15 in the design): `runs.variant`,
  `outputs.variant`, `mail_outbox.variant`, the tables `variant_outputs`
  and `variants_gone`, and `schedules` and `space_mail` keyed by space
  and variant. Every existing row is the default's.
- Tests: `crates/openseat-types/src/settings.rs`,
  `crates/openseat-store/src/conformance/runs.rs`,
  `crates/openseat-store/tests/sqlite_conformance.rs` (the upgrade),
  `crates/openseat-deploy/tests/variants.rs`.

### Stage 3d, piece 3d.2-B: schedules and mail of variants

- A variant's schedule (`schedule`, `timezone`, `missed` in
  `[variants.<name>]`) fires runs of that variant, by the rules of the
  space's own schedule: its own mark and pause, the same rule for missed
  firings, `concurrency` for that variant alone, and a firing that finds
  the queue full is refused (`schedule.firing_refused`, `run.queue_full`)
  and not made up. The events `schedule.firing_refused`,
  `schedule.firings_missed`, `schedule.clock_reset`, `schedule.paused`,
  `schedule.resumed` and `schedule.changed` name the variant. A variant
  that leaves the settings loses its schedule's row; one that comes back
  starts afresh, not paused.
- The schedules of a space, its own and its variants', share one budget
  of `limits.schedule_firings_per_day` firings a day. A deployment, a
  rollback or a schedule set through the API that goes beyond it is
  refused (`schedule.too_frequent`), though each schedule alone would
  pass. Schedules kept as they were are not checked again after the
  operator lowers the limit.
- A variant has mail settings of its own, set by the owner as the
  space's are. The end of a variant's run uses them. A variant without
  its own mails its failures to the default's `on_failure` list and its
  successes to nobody. The mail names the space and the variant in its
  subject and body and links to the variant's address,
  `<space address>/.openseat/variants/<name>/`; it names no value. The
  limits of mail stay the space's, shared by the default and its
  variants. This replaces the mail of a variant's run of piece 3d.2-A1.
- The deployer and the store gain the functions the API and the CLI of
  piece 3d.2-C call: a variant's schedule shown, listed and paused, and
  its mail settings read and set. No route or command yet.
- Tests: `crates/openseat-types/src/settings.rs`,
  `crates/openseat-mail/src/compose.rs`,
  `crates/openseat-store/src/conformance/schedules.rs` and `mail.rs`,
  `crates/openseat-deploy/tests/scheduler.rs` and `tests/mail.rs`.

### Stage 3d, piece 3d.2-A2: the refresh, retention and the seven days

- Each activation of a document's version, by a deployment, a rollback
  or following, queues one run of each variant with the trigger
  `refresh`, in the update that makes the version active. A refresh run
  has no requester and sends no mail. A full queue and `concurrency` do
  not refuse or hold it; it waits for `limits.runs_per_space` and the
  server's slots. It is never tried again. The same update cancels the
  queued refresh runs of other versions, which could never publish.
- A variant keeps the output it serves and the one before; the default
  keeps `outputs_kept`. The disk a space can use is
  `(outputs_kept + 2 × variants) × limits.output_size`.
- A variant that leaves the settings is not served. Its complete values
  are recorded, and its output and mail settings are kept for seven
  days. If it comes back within them with the same complete values, both
  are its own again; with other values, both are deleted. After seven
  days the hourly clean-up deletes them. The event `variants.purged`
  names the variant and why, never a value. A variant that a Hub of
  piece 3d.2-A1 removed without a record counts as removed at the first
  clean-up after the upgrade.
- Changed after the review of piece 3d.2-A1: a run of a variant whose
  stored values are no longer the variant's in the present settings runs
  without the owner's token, at its start and at every token request;
  with both `variant` and values, the owner's rule is checked first; a
  store error after an activation no longer fails the deployment; the
  values a variant has now are read by their structure, so that a rule
  added later does not drop every variant's output.
- What can still refuse a run of a variant with `run.queue_full`: runs
  that already wait, such as retries, runs of `concurrency = "queue"`,
  and refresh runs.
- Tests: `crates/openseat-store/src/conformance/runs.rs`,
  `crates/openseat-store/src/sqlite/variants.rs`,
  `crates/openseat-deploy/tests/variants.rs`,
  `crates/openseat-deploy/tests/params.rs`.

### Stage 3d, piece 3d.2-C: serving, API, CLI and documents for variants

- A variant is served at `<address>/.openseat/variants/<name>/`, under
  each of the space's addresses and in every content mode, after the
  space's own access check and with its rules. Files come from the
  variant's current output only, with the headers of the default's and
  an `ETag` of their own output. The address without its final `/`
  redirects. A variant without output shows a "no output yet" page
  (`404`). A name that is not a valid variant name is `404` without any
  lookup; so is an unknown variant, a removed one, and every name on a
  service.
- Nothing under `/.openseat/` reaches an application, also when the
  first segment is written with escapes such as `/%2Eopenseat/` (other
  spellings: see the changes after the review of 3d.2-C).
- `OutputLocator::current` answers `NoSuchVariant` for a name the space
  does not have, apart from `NoOutput` (M2 of the review); on a variant
  path every answer but an output is `404` after the access check.
- `GET /api/v1/spaces/{name}/variants` (`viewer`, `read`) lists each
  variant with its complete values, schedule, address and what it
  shows. `openseat variants [SPACE] [--values]` prints it.
- `openseat run --variant <NAME>`. Against a Hub older than variants the
  command fails (since the review of 3d.2-C, before asking for a run).
- `GET .../outputs` has `variant` in each output and takes `?variant=`
  (`""` for the default); `current` says what the default or its variant
  serves. Outputs of a variant not in the settings are not shown (L2,
  L3). `openseat runs` and `openseat runs outputs [--variant]` show the
  variant.
- `openseat status` and `GET /spaces/{name}` describe the default
  rendering only: a run of a variant is not the space's last run (L3).
- `PUT` and `DELETE /spaces/{name}/schedule?variant=<name>` are refused
  with `request.invalid`: a variant's schedule is set in the project
  file. `GET`, `pause` and `resume` take `?variant=`, as `GET` and `PUT
  .../mail` do, each with the default's role and scope. `openseat
  schedule --variant` shows, pauses and resumes a variant's schedule, and
  `openseat mail --variant` shows and sets its mail; both first check
  that the Hub knows variants, so an older Hub never acts on the
  default's instead. The variants list shows each schedule's state.
- A variant's mail settings say whether they are the variant's own
  (`own`, `variant`), and the CLI says where its failures go. A change
  sends `If-Match` with the variant's name, `apac:1`; a revision read
  for another variant is refused with `conflict.revision`.
- `openseat runs` shows the trigger `refresh` of the runs an activation
  queues.
- Documents: `docs/reports.md` (new), and variants in
  `docs/project-file.md`, `docs/schedules.md`, `docs/mail.md`,
  `docs/cli.md`, `docs/jobs.md`, `docs/from-connect.md`,
  `docs/upgrade.md` (the sixteenth migration) and
  `docs/troubleshooting.md`.
- Tests: `crates/openseat-proxy/tests/variants.rs`,
  `crates/openseat-deploy/tests/variants_status.rs`,
  `crates/openseat-hub/tests/e2e_variants.rs`, the owner's approval in
  `crates/openseat-hub/tests/integrations.rs`, and the CLI in
  `crates/openseat-cli/tests/cli.rs`.

### Stage 3d, piece 3d.2-A2: changed after its review

- A variant's value given as text for a typed parameter, such as
  `year = "2027"` for an integer, is taken as `openseat run --param`
  takes it, and the settings hold it as its type. Before, such a
  variant was deployed but never refreshed nor published, and its runs
  got no owner's token. Settings written before keep their text until
  the next deployment or rollback.
- A variant that a write of the settings other than an activation
  removes, such as a deployment as a service, is recorded as removed,
  with its values. A variant removed with no record that comes back is
  recorded first, so its output and mail settings return only with the
  values they were made for.
- A space keeps the output and mail settings of at most 32 removed
  variants. An activation that removes more deletes those of the
  variants removed longest ago, with their files; `variants.purged`
  says so with the cause `too_many`. Before, a space whose variants were
  renamed at every deployment used more disk at each one.
- Floats are read back exactly as they were written (`serde_json`'s
  `float_roundtrip`), so that a variant whose value is such a float
  publishes and comes back.
- A queued run of the same variant, version and values stands in for a
  refresh only if it waits for no later time, as a retry may.
- A refresh run does not start while a deployment of its space is under
  way, when the owner's token is withheld; it starts once the
  deployment is over.
- A space over a lowered `limits.schedule_firings_per_day` may change
  its schedules as long as they do not fire more often than before.
- The warning of a schedule that could not be looked at names the
  variant.
- Tests: `crates/openseat-types/src/settings.rs`,
  `crates/openseat-store/src/sqlite/variants.rs`,
  `crates/openseat-store/src/conformance/runs.rs`,
  `crates/openseat-deploy/tests/variants.rs`,
  `crates/openseat-deploy/tests/scheduler.rs`,
  `crates/openseat-hub/tests/integrations.rs`.

### Stage 3d, piece 3d.2-C: changed after its review

- `openseat run --variant` first asks whether the Hub knows variants. An
  older Hub is never asked for a run, so it never starts, publishes and
  mails a run of the default instead (M1). A run a Hub still answers
  with as the default's fails the command and is named, as before.
- `docs/reports.md` states the disk a space's outputs may use: the output
  served and the one before it, outputs kept for ten minutes after they
  leave service, outputs stored but not published until the next
  pruning, and the outputs of at most 32 removed variants for seven
  days, which are not listed (M2).
- Tests: the hostile values of the verification plan, given as a
  variant's values, reach an R Markdown document, a Quarto document with
  knitr and one with Jupyter as those exact strings and run nothing
  (M3). They run where Quarto, pandoc and R are, as the other tests of
  parameters through documents.
- In every content mode, a path with a dot segment (`.` or `..`, also
  percent-encoded once or twice, also before a `;`) or a backslash (also
  `%5C`) is refused with `400` before anything else, as `host` mode
  already did. A first segment that means `.openseat` once decoded once
  or twice, cut at `;` or at a NUL, or with an overlong UTF-8 form
  undone, is reserved like `/.openseat/` itself: none of these reaches an
  application (L1). An application behind a space that read `..` in its
  own paths no longer gets such requests.
- `?variant=` with an empty value on the schedule and mail routes is
  `400 request.invalid`, not the default's; so is a misspelt field such
  as `?varient=` on the schedule, mail and outputs routes (L2). The CLI
  refuses a `--variant` that cannot be a variant's name before sending
  anything, for `run`, `runs outputs`, `schedule` and `mail`.
- The test of a variant added by a collaborator drives real deployments,
  the collaborator's and then the owner's with `keep_settings` (L4).
- `docs/reports.md`: the example of a variant's mail also names its
  failure mail, and says why (L5).
- The CLI replaces invisible format characters (bidirectional controls,
  zero-width characters, the byte order mark and the like) in what it
  prints from the Hub, as it did control characters (L6).
- `docs/troubleshooting.md`: the entry on a variant's address that is not
  found no longer has a heading the guide's test takes for an error code.

### Stage 3c, piece 3c.2-A: `openseat-pam`, the host-account check

- `openseat-pam`, a new root program, not yet used by the Hub: started by
  systemd once per connection of `openseat-pam.socket` (at most 16), it
  takes one request from the Hub's user only, applies the limits of its
  own root-owned `/etc/openseat/pam.toml` (uid floor and ranges, root,
  `openseat-` names, `nologin` shells, `allowed_groups`, empty passwords),
  asks PAM through the pinned `nonstick` crate (`pam_authenticate`, then
  `pam_acct_mgmt`), and answers 3 seconds after the request when it
  refuses and no sooner than half a second when it accepts. A watchdog
  kills it after 20 seconds. It logs PAM's result names, never a password
  or PAM's messages.
- Its binary protocol in `openseat_types::pam_protocol`.
- The package installs the program, its units, `/etc/pam.d/openseat`
  (`pam_unix` alone, a configuration file) and `/etc/openseat/pam.toml`;
  it does not enable the socket. It now depends on `libpam0g`.
- Building the workspace needs libpam's development files
  (`libpam0g-dev`, `pam-devel` on Rocky): `openseat-pam` links libpam, and
  only it may depend on `nonstick`.
- The host tests run the program under its real units against real
  accounts (`tests/host_pam.rs`, `tests/e2e/host/pam-accounts.sh`).

### Stage 3c, piece 3c.2-A: changed after its review

- `openseat-pam` allows one check at a time per account: a lock on
  `/run/openseat-pam/u/<uid>` (root's, made by tmpfiles), taken before PAM
  and held until the answer is written. A second attempt meanwhile is
  refused at the usual time. A Hub that has been taken over can no longer
  use all 16 places on one account.
- Members of `sudo`, `wheel`, `adm`, `admin` and `root` (or of any group
  with id 0) are refused unless the new key `allow_admin_accounts = true`
  of `pam.toml`. The journal names the reason; the Hub sees a refusal.
- An account whose id also belongs to another name is refused.
- The program checks that `/etc/pam.d/<service>` is a regular file of
  root's that nobody else may write, before it reads a request; otherwise
  it closes the connection, which the Hub reports as unavailable. Linux-PAM
  would use `/etc/pam.d/other` for a missing file.
- A refusal is now written 4 seconds after the request, not 3, one
  constant shared with the tests. A refusal written late is logged with
  the delay.
- A PAM conversation batch with more than one hidden prompt is failed
  whole, before any answer is filled.
- Group names with control characters are left out of the answer, and
  counted in the log; the protocol refuses them.
- The unit gives the program an empty, read-only `/run` with only the
  journal, `/run/systemd/userdb` and the locks bound in; it hides the Hub's
  keys and data and `/root`, and sets `ProcSubset=pid`, `TasksMax=16`,
  `MemoryMax=256M` and `MemorySwapMax=0`. The include drop-in now binds
  `/run/faillock` with `BindPaths=` and lists SSSD's paths (not tried).
  Only the host tests in CI can show that the unit still works.
- The host tests' accounts get a new random password each run, expire by
  themselves after tomorrow, and `pam-accounts.sh` runs only with
  `OPENSEAT_PAM_TEST_ACCOUNTS=create-and-remove`; a run fails if an
  `ostest-` account remains.

### Stage 3c, piece 3c.1-A: the SAML core

- `openseat_auth::saml`, not yet wired into the Hub: reads an identity
  provider's metadata (exactly one provider), makes the HTTP-Redirect
  request and its tracker, checks a POSTed response, and gives only what
  the signed assertion says, with the Hub's own checks (single values,
  group limits, `ForceAuthn` freshness, `SessionNotOnOrAfter`,
  `validUntil`). It rests on the pure-Rust `saml` crate, an alpha pinned
  to `=0.1.0-alpha.5`, which only `openseat-auth` may use.
- The research's 61-case attack set is a permanent test, with the
  generator and test-only keys in `crates/openseat-auth/tests/fixtures/saml/`.

### Stage 3c, piece 3c.1-B: sign-in through a SAML provider

- A provider of `type = "saml"` in `[[auth.providers]]`, with
  `idp_metadata_file`, `subject` (the persistent name id by default) and
  the attributes for the user name, e-mail, display name and groups. It
  needs a Hub served over HTTPS. `check` warns about a subject that can
  change, and prints the Hub's metadata and assertion consumer addresses.
- The addresses `GET /auth/saml/<id>/metadata` (the Hub's metadata, and
  its entity id) and `POST /auth/saml/<id>/acs`, the only POST the
  origin rule lets in from another site. A post is bound to the browser
  that started the sign-in: its `RelayState` names a waiting sign-in of
  the table `saml_requests`, and the cookie
  `__Host-openseat_saml_<key>` holds its nonce. A refused post ends
  nothing; the page says only that the sign-in failed, the log why.
- One transaction finishes a sign-in: it takes the waiting sign-in,
  records the assertion's id until it expires (a response posted again is
  refused), and stores the session. A session made from an assertion
  ends at its `SessionNotOnOrAfter` (`sessions.not_after`).
- `ForceAuthn` for the `admin` scope of the device flow and for actions
  that need a recent sign-in. A SAML device approval takes the user from
  the waiting sign-in, since the provider's post carries no session
  cookie.
- Limits: ten waiting sign-ins per client address and 10,000 in all,
  30 posts a minute per address, bodies of at most 256 KiB, and at most
  ten refusal events per provider a minute, the rest counted in one.
- Metrics `openseat.sign_in.attempts` and `openseat.saml.refusals`.
- Migration 14: the tables `saml_requests` and `saml_assertions`, and the
  column `sessions.not_after`.
- Tests: `crates/openseat-hub/tests/sign_in_saml.rs` runs the stored
  signed responses through the Hub in process.

### Changed after the security review of 3c.1-B

- Waiting SAML sign-ins: 100 per client address, 200 per /24 of IPv4 or
  /48 of IPv6, 10,000 in all. A start beyond a cap is no longer refused:
  the oldest waiting sign-in of the address, else of the network, else of
  the network with the most, makes room. Migration 14 gains the columns
  `client_prefix` and `refusals`.
- Posts to the assertion consumer address: only those refused before the
  cookie check count against the address, 120 a minute; a browser with
  the cookie of its sign-in is served past that. A sign-in is deleted
  after three refused responses that came with its cookie. At most eight
  responses are checked at once; a post that waits two seconds gets `503`
  with `Retry-After`.
- The waiting sign-in is claimed before the account is looked up, so that
  of two responses at once only one creates the account or replaces its
  groups.
- A SAML approval of the `admin` scope takes the account its sign-in
  names, whatever expired session cookie comes along; a live session of
  another account refuses it.
- The provider's metadata file is opened once, without following a link,
  and checked on what was opened; a directory that others can write to is
  refused.
- `POST /auth/saml/<id>/acs` for an id that is no SAML provider's answers
  `404` before reading the body.
- A WebSocket opened through a space is closed when its content session
  or token ends, as known when it opened.

### Stage 3c, piece 3c.1-C: SAML tested against Keycloak, and its documentation

- A CI job, `keycloak`, starts Keycloak 26.8.2 from an image pinned by
  digest, imports the realms of `tests/e2e/idp/keycloak/`, and runs
  `crates/openseat-hub/tests/sign_in_keycloak.rs` with Chromium. The tests
  skip without `OPENSEAT_TEST_KEYCLOAK`; with
  `OPENSEAT_REQUIRE_KEYCLOAK=1`, as in CI, they fail instead.
- What the tests sign in through a real browser and a real Hub over HTTPS:
  groups mapped; a second sign-in that removes a group; sign-out and
  sign-in again; `ForceAuthn` on the `admin` scope of a device approval,
  and the scope granted; a changed response, a response posted again and
  a response of one sign-in posted to another, all refused with their
  reasons; a sign-out posted from another site refused; the Hub's
  metadata imported into Keycloak through its administration API; a
  session that ends at `SessionNotOnOrAfter`; a changed `entityID` in the
  provider's metadata putting the provider out of use, with
  `auth.provider_misconfigured`. They check that the cookie
  `__Host-openseat_saml_<key>` is `SameSite=None`, is sent with the
  cross-site post, and that the post passes the origin rule with
  `Origin: null`.
- Test helpers: `tests/browser/saml_keycloak.cjs`; `common.cjs` takes extra
  browser arguments; `common::start_command` starts a CLI login from any
  command.
- Documentation: the SAML section of `docs/sign-in.md` (set-up, the
  subject, the entity id, certificate rollover, recent sign-ins, a
  Keycloak guide, notes for Entra ID and Okta, not tried);
  the `saml` keys in `docs/configuration.md`; every refusal reason and the
  `misconfigured` state in `docs/troubleshooting.md`; the fourteenth
  migration in `docs/upgrade.md`.
- Found with Keycloak: it sets `AuthnInstant` to the time of each
  response, even when it answers from its own session without asking for
  a password. `ForceAuthn` is honoured: Keycloak asks for the password
  again. See the next section for what the Hub does about it.

### Stage 3c, piece 3c.1-C: a SAML sign-in is recent only with `ForceAuthn`

- A session made through a SAML provider counts as a recent sign-in only
  when the request asked for `ForceAuthn` and the answer's `AuthnInstant`
  is within five minutes, as before. The ordinary sign-in does not ask for
  `ForceAuthn` and its session no longer counts as recent, whatever its
  `AuthnInstant` says. The token form for Posit Connect's clients then
  sends the person to sign in again with `ForceAuthn` once; the `admin`
  scope always did. An answer to `ForceAuthn` with an old `AuthnInstant`
  is still refused (`not_fresh`). The flag is read from the stored
  request; no column was added.
- Tests: `sign_in_saml` (an answer without `ForceAuthn` gives no recent
  sign-in, one with it does, and its assertion is still used once);
  `sign_in_keycloak` (the token form, opened with the session of a
  sign-in Keycloak answered without the password, asks for the password
  again and then opens).

### Stage 3c: one rule for a recent sign-in

- A token from `openseat login` through the browser counts as a recent
  sign-in only when its approval proved one: the page asked for the
  password again or sent the person to sign in again at the provider, or
  the approving session's own sign-in was within the last 15 minutes. Its
  sign-in time is that proof's, no longer the time of the approval. An
  approval by an older session, such as a stolen session cookie, gives a
  token that never counts. Decision IM-54 changes so.
- `openseat login --fresh` (field `fresh` of `POST /api/v1/auth/device`,
  sent only when true): the approval page asks for the same proof as for
  the `admin` scope, from an account of any role: the local password, the
  host account's password, or a forced sign-in at an `oidc` or `saml`
  provider. A plain `openseat login` asks for nothing more.
- An ordinary sign-in through an `oidc` provider no longer counts as
  recent from `auth_time` alone: only the forced one (`prompt=login`,
  `max_age=0`) does, as for SAML's `ForceAuthn`.
- `auth.recent_signin_required` says which case it is and to run
  `openseat login --fresh`.
- The event `device.approved` says whether the approval proved a recent
  sign-in (`recent_sign_in`).
- Migration 14 gains the columns `device_codes.fresh` and
  `device_codes.signed_in_at`.
- Tests: `openseat-auth` (device tokens from a recent, an old and an
  unproved session, and with `fresh`); `sign_in` (a session cookie 16
  minutes old, `openseat login --fresh` with a password and at an `oidc`
  provider with the real CLI, an ordinary `oidc` sign-in that is not
  recent); `sign_in_saml` (`fresh` through SAML); `sign_in_keycloak`
  (`openseat login --fresh` against Keycloak, then a Connect-form token).

### Stage 3a, milestone 3: following a branch

- A space can follow its Git source: `openseat source set ... --follow`
  makes the Hub poll the ref and deploy each new commit with the account
  of the person who set it, the source owner. Setting the source without
  `--follow` turns it off; `openseat source unfollow` turns it off too,
  and any collaborator may. See `docs/deploy-from-git.md`.
- `[sources]` in `hub.toml`: `follow` (default `true`), `poll_interval`
  (default `"5m"`, at least `"1m"`) and `follow_max_idle` (default
  `"90d"`).
- A task under the lease `scheduler` polls each followed source once per
  interval, at a moment of it that depends on the space. Before each poll
  it checks that the source owner is enabled and may deploy to the space,
  has a working connection, and signed in in person within
  `follow_max_idle`; otherwise following stops (`owner_lost_access`,
  `connection_missing`, `owner_inactive`) and nothing is asked of the
  service. A `403` or `429` holds that connection back for its
  `Retry-After` (at most a day) or an hour; an hour without an answer
  records `source.unreachable` once.
- A new commit is recorded as tried, fetched by its id and deployed with
  the trigger `follow`. A commit that fails for the bundle's or the
  caller's fault is not tried again; for the operator's or the Hub's, up to
  three tries. `source.follow_failed` records each failure, and the source
  owner gets one mail about a commit given up when mail is on.
- A rollback or a deployment of an upload turns following off
  (`superseded`), and a followed deployment that reaches its start phase
  after such a change ends `cancelled`. Following and an integration
  attached as the owner's are never combined (`source.follow_owner_integration`);
  a followed deployment never counts as the owner's approval.
- The Hub records each user's last sign-in in person: a browser sign-in,
  or a token of `openseat login`.
- New error codes `source.follow_disabled` and
  `source.follow_owner_integration` (`409`). New events
  `source.follow_failed`, `source.follow_stopped` and `source.unreachable`.
- Migration 11 (`0011_follow.sql`): the follow columns of `sources`,
  `deployments.trigger`, `users.last_signin_at`, `mail_outbox.commit_id`
  and `mail_counts.follow`.
- API: `PUT .../source` takes `follow`; `DELETE
  /api/v1/spaces/{name}/source/follow`; sources carry `follow`,
  `tried_commit`, `tries`, `tried_given_up` and `stopped_reason`;
  deployments and versions carry `trigger`.
- CLI: `source set --follow`, `source unfollow`; `source show` shows
  following; `versions` shows each version's commit and trigger;
  `rollback` says when it turned following off.
- A followed deployment checks the source owner again at its start phase:
  one disabled, removed or otherwise no longer able to deploy during the
  fetch and the build stops following with the reason of the check, and
  the deployment ends `cancelled`.
- A look only asks where each ref points, each answer bounded by 30
  seconds; the fetch of a new commit and the creation of its deployment
  run in a task of their own, at most one per space and four at once on
  the Hub, so one large repository holds back no other space.
- A try that made no deployment, because a person's deployment of the
  space started or following changed during the fetch, does not count. A
  followed deployment cut off by a restart is a failed try, with
  `source.follow_failed` and, at its third, the mail; a commit whose
  third try was cut off before its deployment existed is given up at the
  next poll the same way.
- A `401` to a poll stops following with `connection_missing`. A refusal
  (`403`, `429`) counts as a failure to answer: after an hour of them,
  `source.unreachable` is recorded.
- A person's deployment from the source records its commit as tried only
  once it exists: one that is refused no longer cancels a followed
  deployment. A failed followed deployment records its give-up before it
  is stored as ended, so no poll in between tries the commit again. A
  rollback stops following only once it is accepted.
- The mail about a commit given up goes to the source owner while they may
  deploy to the space, administrators included. Neither the space's limit
  nor the Hub's holds it back or counts it; it has a bound of its own, 12
  per space and hour, apart from the run failures' (`mail_counts.follow`).
- Turning following on records the sign-in it was checked for as the
  source owner's last one.

Departures from the specification:

- The migration is the eleventh, not the eighth.
- The try is recorded on the source before the fetch, and the deployment
  is created afterwards only if the source still names the same person
  and commit, not in one update: a fetch can take minutes, and the
  deployment's row is made only once its bundle exists. The polled commit
  is fetched by its id, so the commit deployed is the one recorded.
- The source keeps `tried_given_up`, so that a commit given up for the
  bundle's fault is told from one that may be tried again.
- A followed deployment checks at its start phase that following still
  names it, and otherwise ends `cancelled`; a cancelled followed
  deployment is given up without a mail.
- `openseat source unfollow` stops following with the reason
  `unfollowed` and records `source.follow_stopped`.
- An account with no sign-in recorded, as every account right after the
  upgrade, counts as `owner_inactive`; turning following on records the
  sign-in in person it requires.
- The source owner is checked once more when a followed deployment
  reaches its start phase, not only before each poll.
- The mail about a commit given up goes to a source owner who is an
  administrator without a role on the space too, and has a bound of its
  own per space and hour.
- `Retry-After` is read in seconds only; a date counts as absent.
- The CLI takes the space with `-s` as its other `source` commands do.

### Stage 3a, milestone 2: mail

- The Hub mails people when a run of a script or a document ends. The
  operator names an SMTP server in the new `[email]` table of `hub.toml`
  (`host`, `port`, `encryption` = `tls`, `starttls` or `none`, `ca_file`,
  `username`, `password_file`, `from`, `allowed_domains`); without `host`
  mail is off. The certificate and its name are always checked; `none` is
  accepted only for a loopback host; the password is read from its file
  and appears in no log. Connecting and sending one mail each time out
  after 30 seconds. See `docs/mail.md`.
- `limits.mail_per_space_per_hour` (default 200) and
  `limits.mail_per_hour` (default 2000).
- A space's owner sets whom its runs are mailed to: `on_success` and
  `on_failure`, lists of `owner`, `collaborators`, `viewers` and
  addresses in the allowed domains, at most 20 addresses per list.
- A run that ends and will not be retried, started by a schedule, the API
  or the space itself, writes one outbox row per entry in the update that
  records its end. A task under the lease `scheduler` works out the
  recipients when it sends, mails each person once per run, serves the
  owner, collaborators, addresses and viewers in that order, drops the
  rest at a limit (`mail.rate_limited`, once per space and hour), never
  drops the owner's failure mail for the space's limit, tries again after
  1, 5 and 30 minutes and then every 2 hours, gives up after 24 hours and
  records `mail.send_failed` without an address.
- Users switch all mail off and on with `openseat account mail off|on` or
  on the account page. The user of the API gains `mail_off`.
- New error codes `mail.invalid`, `mail.recipient_not_allowed` (`400`),
  `mail.not_configured` and `mail.not_job` (`409`).
- Migration 10 (`0010_mail.sql`): `space_mail`, `mail_outbox`,
  `mail_counts` and `users.mail_off`.
- API: `GET` and `PUT /api/v1/spaces/{name}/mail`,
  `PUT /api/v1/users/me/mail`, `POST /api/v1/admin/mail/test`.
- CLI: `openseat mail`, `openseat account mail on|off`,
  `openseat admin mail test <address>`.
- `openseat-hub check` reports the mail settings and refuses a password
  or certificate file it cannot use.
- New crate `openseat-mail`, on `openseat-types` only, sends with
  `lettre` over rustls. `deny.toml` allows the `0BSD` licence, of
  `quoted_printable`, which `lettre` uses.

Departures from the specification:

- The migration is the tenth, not the seventh: the numbers of the
  specification are three behind those of the implementation.
- An outbox row keeps what its mail tells of the run (version, result,
  reason, start and end), so that a run pruned by retention is still
  mailed, and the addresses already dealt with for the run, so that a
  mail tried again never goes twice to one person.
- The owner's failure mail does not count against the space's hour,
  besides being exempt from its limit; it counts against the Hub's.
- A listed address whose account switched mail off gets no mail.
- The test mail goes to any single plain address, not only to one in the
  allowed domains: only an administrator can send it.
- A Hub whose mail settings cannot be used starts with mail off and says
  why in its log.

### Stage 3a, milestone 2: changed after its review

- An address may no longer hold `%` or `!` before its `@`: some servers
  relay a mail on to another address with them (`mail.invalid`).
- `openseat admin mail test` ends with exit code 1, not 4, when the mail
  was not sent: 4 means that the Hub cannot be reached.
- A space's mail settings have a `revision`, `0` when none are set.
  `PUT /api/v1/spaces/{name}/mail` takes it in `If-Match` and answers
  `409` `conflict.revision` when it is no longer the stored one;
  `openseat mail` sends the revision it read.
- The retry of a failed run is stored in the update that records the
  run's end; if it cannot be stored, the run's failure mail is written
  there instead. Before, a crash between the two left neither.
- A space has at most 500 outbox rows waiting; the end of a run beyond
  that writes none and records `mail.rate_limited` (with `outbox_full`)
  once per space and hour.
- A Hub whose mail settings cannot be used still writes outbox rows;
  they fail as with a server that cannot be reached and are given up
  after 24 hours with `mail.send_failed`. Without `email.host` no row is
  written.
- The Hub's limit no longer applies to the owner's failure mail, and the
  mail does not count against it: spaces that fail often cannot use the
  Hub's hour up, or hold this mail back, for the others. The outbox's cap
  per space does not apply to it either. An address counts as verified
  only when it comes from the claim `email`. These mails are bounded on
  their own instead: at most
  12 per space and hour (`mail_counts.exempt`), the rest dropped with
  `mail.rate_limited`.
- The addresses already mailed for a run are written after each mail, on
  every row of the run, and a look at the outbox stops between two mails
  once its 10 seconds or the lease run out: a stop mails nobody twice but
  the mail being sent, and one large run no longer holds other runs' mail.
- A row whose recipients cannot be worked out is tried again and given
  up after 24 hours with `mail.send_failed`.
- `mail.rate_limited` names the hour in which the mails were dropped, the
  one they were counted in.
- Migration 10 gains an index on `mail_outbox.run_id`.
- The Hub records whether a user's address is verified: their sign-in
  provider sent `email_verified: true` with it when the account was
  made, or an administrator set it (`users.email_verified`, in migration
  10; an existing account linked to a provider counts as not verified).
  With the new key `email.verified_addresses_only = true` (default
  `false`) a user is mailed only at a verified address. `openseat-hub
  check` says how many enabled accounts have an address that is not
  verified.
- A listed address that is the address of a disabled account gets no
  mail, as one of an account that switched mail off. The two are compared
  with ASCII letters in lower case, in the local part and the domain.

### Stage 3a, milestone 1: the scheduler

- A script or a document can run on a schedule: `schedule`, `timezone`
  and `missed` in the `[job]` table. Five cron fields read in an IANA zone
  (UTC by default); a step only on `*` or a range; three-letter month and
  day names; `0` and `7` are Sunday; with both day fields restricted,
  either matching fires. `@` words, `?`, `L`, `W`, `#` and a seconds field
  are refused. See `docs/schedules.md`.
- Clock changes: a fixed time that does not exist fires once at the first
  instant after the gap, and one that happens twice fires once; `*` and
  `*/n` in the hour field fire in real time. Zone data is built in.
- New error codes `schedule.invalid`, `schedule.too_frequent` (`400`),
  `schedule.not_job` (`409`) and `schedule.not_set` (`404`), from the plan
  phase of a deployment and from the API alike.
- `limits.schedule_firings_per_day` in `hub.toml` (default 288, from 1 to
  1440): the most firings on a day without a clock change.
- Migration 9 (`0009_scheduler.sql`): the `schedules` table with each
  schedule's mark, pause and next firing, and `runs.scheduled_for`. A firing moves the
  mark and creates its run in one transaction, on the condition that the
  mark is still earlier, so a restart or a second Hub process on the same
  database does not start it twice.
- The Hub's scheduler looks every five seconds, under the lease
  `scheduler`, at the schedules that are due. A firing starts a run with the trigger `schedule` and
  `scheduled_for`, under `[job] concurrency` as a request does; a refused
  firing records `schedule.firing_refused`. Missed firings are skipped or,
  with `missed = "run_once"`, the newest one runs; both record
  `schedule.firings_missed`. A mark more than an hour ahead of the clock
  records `schedule.clock_reset`. A failed scheduled run is retried as
  `retries` says.
- API: `GET`, `PUT` and `DELETE /api/v1/spaces/{name}/schedule`, and
  `POST .../schedule/pause` and `.../schedule/resume`. Runs carry
  `scheduled_for`.
- CLI: `openseat schedule` shows, sets, clears, pauses and resumes a
  schedule and says that the project file is the lasting place. `status`
  shows the schedule, `runs show` the firing time, and `rollback` prints a
  line when it changes the schedule. A deployment that changes or removes
  a schedule writes a notice in its log; deployments, rollbacks and the
  API record `schedule.changed`.

Changed after the review:

- Departure from the specification: the daily limit counts the firings
  of a day without a clock change, the matching minutes times the
  matching hours, worked out from the fields. The specification counts
  every local day of the coming year, which refused `*/5 * * * *` in any
  zone with clock changes (300 firings on the long day) and walked a
  year of firings in the request and the plan phase. A schedule that
  never fires is found from its day and month fields.
- The scheduler looks every five seconds, not every second, and reads only
  the schedules whose next firing is due, kept in the new column
  `schedules.next_at` of migration 9; a look with nothing due reads no
  space. It renews its lease every ten seconds, not at every look. A
  stored schedule that does not parse is reported once per change of its
  row and then not read again until it changes.
- A firing is dealt with without a run only for the refusals of
  `concurrency` and the queue, and for a space without an active version.
  Any other error of starting its run, such as a failure of the database,
  leaves the mark, and the next look tries again; it used to lose the
  firing as if it had been refused.
- Resuming a schedule moves its mark to the time of the resume in the
  same update. A firing of the paused time could start when no look had
  come during the pause.
- A change of a schedule's fields or zone never moves its mark back. After
  a clock set back, changing a schedule and changing it back started a
  firing already dealt with.
- `PATCH /api/v1/spaces/{name}` (`openseat settings set` and `unset`)
  refuses `job.schedule`, `job.timezone` and `job.missed` with
  `settings.invalid`, naming `PUT .../schedule`, and any other change of
  the settings keeps them. A change of other settings deleted the
  schedule with its mark and pause, and a schedule set there skipped the
  checks and the event `schedule.changed`. A schedule is now set only by
  a deployment and by `PUT .../schedule`.
- Pausing and resuming record `schedule.paused` and `schedule.resumed`
  with the user, shown by `openseat events`.
- `PUT` and `DELETE .../schedule` store the settings on the revision of
  the space they read and answer `409` `conflict.revision` when it changed
  in between, as other changes of settings do; they could overwrite a
  concurrent change.

### Not in this state

- Anything after the first milestone of stage 3a (the scheduler): mail
  about runs, following a branch, and the stages after 3a.
- A sign-in test against a real identity provider other than dex.
- HTTP/2.
- A published or signed release: the project has no release key.
- Packages for Debian 13, RHEL 9 and aarch64. The helper's host tests pass
  there (`docs/platforms.md`); no package is built.
- A 24-hour run, and a reading of the helper and the build proxy by a
  person other than their author.

### Stage 4, piece 4.0-A

The neutral acceptance suite (C46): the end-to-end tests that name no
mechanism run on the backend `OPENSEAT_TEST_BACKEND` names. Tests,
their harness, scripts and CI only; the Hub is unchanged.

- `OPENSEAT_TEST_BACKEND` unset, or `process`: the `process` backend, as
  before; the same tests run. `systemd`: the systemd backend of a host
  that `scripts/host-tests.sh` set up, with the helper's data directory,
  interpreters, tools and user range. Any other value fails the test and
  names the variable; the `check` job shows that with `podman`.
- The neutral files: `e2e_fastapi`, `e2e_sessions`, `e2e_per_user`,
  `e2e_jobs`, `e2e_hub_socket`, `e2e_unstable_parts`, `e2e_variants`,
  `e2e_scheduler`. A part that names a mechanism of the `process`
  backend asks `common::mechanism_only`, which on `systemd` prints
  `SKIPPED (names a mechanism)` and what it is: the `TESTING ONLY`
  notices, the refusal of a public space, a process found by its command
  line, a run that reads or links a file of the test's, a setuid file in
  an output, and the test speaking on a Hub socket as the space's user.
- On `systemd` each test empties the helper's data directory first and
  deletes its spaces at its end (`common::delete_spaces`), also when it
  fails: the tests of a run share the directory.
- `scripts/host-tests.sh` builds the eight programs and runs them as the
  Hub's user with `OPENSEAT_TEST_BACKEND=systemd`, after the host tests,
  or alone with the name `neutral`. The `host`, `aarch64` and `userland`
  jobs run them so.
- The configuration of a Hub on the helper, `host_config` and
  `missing_controllers` moved from `e2e_systemd.rs` to `tests/common`.
- `docs/platforms.md` says what the neutral suite is and where it runs.
- Fixed: on the `systemd` backend a Quarto document with Python chunks
  in a space with `network = "allow"`, the default, failed to render:
  "Kernel died before replying to kernel_info", after "Address family
  not supported by protocol". The run's unit allowed no netlink sockets,
  with which Jupyter and ZeroMQ list the interfaces before they bind to
  the loopback address; only `network = "deny"` had them. A run that asks
  for a loopback interface now has netlink with either setting. Found by
  the neutral suite's first run on a host.
- The test of output limits in `e2e_jobs` plants an output beyond the
  limits that check it: on `systemd` the helper's, which
  `scripts/host-tests.sh` now writes (`output_size = "16MiB"`,
  `output_files = 500`), and the same numbers on `process`.

### Stage 4, piece 4.2-B

- The image to try the Hub, **for testing only: content is not isolated**
  (`packaging/container/`). Ubuntu 24.04 pinned by digest; `tini -g` as
  its first process; the Hub as user `openseat`, 10001, with no process
  as root and no file with a set-user-id or set-group-id bit; the
  distribution's Python 3.12, the package's pinned uv, the Hub and the
  client from the release build. Its configuration, owned by root and
  read-only to the Hub's user, has one `process` backend, data and keys
  on the volume `/var/lib/openseat`, the listener on every address of the
  container at port 8080, `localhost` as the Hub's host and same-origin
  mode, and no credential. It runs with a read-only root, no capability,
  `no-new-privileges` and a memory-backed `/tmp`. Its labels, `check`, the
  start log and its README say it is for testing only.
- `scripts/build-image.sh` builds it from the release binaries, without
  compiling in the image, and saves it as
  `openseat-hub-testing_<version>_amd64.image.tar.gz` with its checksum.
  `scripts/test-image.sh` checks the labels, the user, `tini`, the set-id
  bits and the configuration, runs it as above, deploys the FastAPI
  fixture with the client from outside, reads its page, checks that
  `survives_hub_restart` is reported missing and that no process of the
  fixture remains, zombie or not, after its instances are stopped, and
  stops it.
- CI: a job `image` builds and tests the image with the runner's Docker
  and keeps the archive with the run. The release workflow adds the
  archive and its checksum to the release's artefacts. Nothing is pushed
  to a registry (Q62). x86_64 only.
- `init-admin` runs in a container of its own on the volume before the
  Hub starts, not with `docker exec` beside the running Hub: one process
  holds the database at a time.
- Documentation: `packaging/container/README.md`; "Trying the Hub in a
  container" in `docs/install.md`; the image in `docs/platforms.md`.

### Stage 5, piece 5.1-A: the store made ready for a second database

- New cases of the storage conformance suite, written against the
  store's interfaces only, so that a second database runs them unchanged:
  - Values come back as written: the largest and the smallest integer,
    an empty text, a text with a character of every Unicode plane, every
    byte value in a sealed value, and JSON whose text a JSON column would
    change (keys out of order, `1e-7`, integers at the edges of 64 bits,
    an escaped U+0000). Each of the store's flags is read back set and
    clear.
  - Names are listed in the order of their bytes (`B Z _x a b é`, with
    `e` and a combining accent before `é`) and are equal only when their
    bytes are.
  - A text that holds U+0000, and a text above the cap of 1024 bytes in
    an indexed column that outside input fills, is either kept or refused
    with the new `StoreError::Invalid` and nothing written. The
    implementation says which, in `conformance::Expectations`, and the
    suite holds it to that. SQLite keeps both, as before. The long texts
    do not compress, so that a database that compresses an index entry
    before it measures it cannot pass by that; a text at the cap is kept
    by every store.
  - Races, round after round, up to 200 rounds or 1.5 seconds each: the
    Hub's own hourly mail count and a space's; sign-in attempts counted
    for one name and for the Hub in one step; a space's foreign bundles
    at their limit; version numbers; one deployment at a time; a device
    grant given once; device codes and SAML sign-ins from twelve networks
    in four prefixes, under every cap at once; an activation against a
    change of settings; output published while it is deleted; a variant
    purged while it comes back; following against an `owner`
    attachment; a grant against a detach or a disconnect.
  - Shorter races, up to 0.5 seconds each and at least 50 rounds: a
    delete of an account or a group against an insert that refers to it;
    the members of one group, and the groups of one user from one source,
    replaced by several writers; an alias removed, and a sign-out, against
    a content session made there; old runs pruned against a retry of one;
    a space deleted against a deployment's start; mail settings written
    from one revision; an activation against a publication; rebuilds
    started at once; a space's backend, and the configured backends,
    recorded at once.
  - Two methods that read, decide and write without a guard, kept in the
    SQLite test file, fail the mail count and the foreign bundle races.
- A race of a version made active while it is deleted, and a case that
  deletes a version and then tries every way to make it active. Both run
  for every store.
- A case that changes a space's settings and then activates a version
  with the space read before: it is refused and writes nothing.
- A description of a schema (tables, columns with their defaults,
  indexes with their conditions, uniqueness rules, references with their
  actions, CHECK constraints) and a comparison of two, with
  `SqliteStore::schema` reading SQLite's. Conditions and defaults are
  compared in a normal form, so that two databases' spellings of one rule
  are equal and two rules are not. A flag is a kind of its own: on SQLite
  the columns of `model::FLAG_COLUMNS`, whose rule that they hold 0 or 1
  belongs to that kind.
- `StoreError::Invalid` answers `400` `request.invalid`. No SQLite method
  returns it.
- New error codes, given by nothing yet: `storage.database_in_use`,
  `storage.database_moved` and `storage.database_unsupported`, each with
  its entry in `docs/troubleshooting.md`.

#### Fixed

- SQLite could make a deleted version, or another space's version,
  active: a deployment racing a delete, or a rollback to a version just
  removed, left the space pointing at nothing. Each write of a space's
  active version now checks it in the same transaction. A deployment
  then ends with `deploy.interrupted` and asks to deploy again; a
  rollback answers `request.not_found`.
- A space is no longer inserted with an active version: no version of
  it can exist yet, so the store refuses one with `NotFound`.

#### Changed after the review

- An activation checks how many rows its compare-and-set changed, and
  when none did it is refused as a conflict and writes nothing. This is a
  guard for a store with several writers. On SQLite, with one writer, the
  revision read earlier in the same transaction already refuses a stale
  space, so no installation met it; a test with a trigger that makes the
  update change no row shows the guard alone.
- The CHECK reader of the SQLite schema skips SQL comments: an apostrophe
  in one no longer opens a quote.
- Every race gives up after 60 seconds with a failure, so that a store
  that deadlocks fails instead of waiting for ever. The SAML race holds
  the total of waiting sign-ins to the cap exactly.
- The entries of `storage.database_in_use` and
  `storage.database_unsupported` in `docs/troubleshooting.md` follow the
  plan: the wait of a starting Hub, the schemas in use, and the `PG*`
  variables.

### Stage 4, piece 4.1-A: the interface of several backends

- A protection not yet established is `Pending`, with its reason. The
  `systemd` backend declares every protection pending until its probe has
  run, after a probe that could not be run, and for a protection the
  probe left undecided because attempts were not made. Only an attempt
  that succeeded, or could not be judged, makes a protection missing.
  `Pending` meets no requirement. Text output shows `PENDING: <reason>`;
  the record shows `pending`. `openseat-hub check` and the start log say
  `PENDING` where they said `PARTIAL` or `MISSING`, with the same reason,
  in these cases: the host could not be probed (the helper is down, or
  `check` was run as root), on all six lines; `pasta` is not installed
  (`network_policy`, and `peer_isolation` through `peer-abstract-socket`
  and `peer-tcp-port`); a probe unit ended or ran out of time before an
  attempt, on a busy host; the peer unit was not ready; the memory probe
  was not reported as killed for running out of memory
  (`resource_limits`); a unit did not report its uid
  (`distinct_identity`); a unit was gone before its control group could be
  read (`survives_hub_restart`). This is wording only. No protection is
  lost: a `PENDING` one is not present, as before, and every decision,
  `check`'s exit code and its `result:` line are unchanged. The `process`
  backend's lines are unchanged.
- A backend declares where it runs, how instances listen, where its
  storage is, how output is read, who does the file work, what its
  capacity is counted against, its platforms, and whether it is for
  testing only. Each has every value of the design; a stored record
  without them reads with the values of this host. `process` declares
  itself testing only.
- The declarations answer whether a backend is unprotected
  (`distinct_identity` missing or partial, or `fs_isolation` missing, for
  instances or builds; never a pending one), and which required
  protections refuse an instance of a version already deployed (missing
  or partial only).
- The interface gains, each with a default so that no implementation
  changes: `space_data_empty`, `hand_over_space` and `take_space`, which
  every real kind answers as unsupported until moves are built;
  `establish`; `housekeeping`, in which the `process` kind rotates its
  instances' logs, moved from the Hub; and `kind_version`.
- `Environments` moved from `openseat-deploy` to `openseat-exec`, with its
  implementations; `openseat-deploy` re-exports it.
- `openseat_exec::set::Backends`, not yet used by the Hub: named backends,
  each operation routed by what the store records for the space, the
  version, the run or the environment, or by the backend that started or
  listed an instance on this node. A name that is not configured is
  refused as missing, something recorded on no backend as unassigned, and
  nothing falls through to another backend. Operations that start or
  prepare something refuse a stopped backend; those that stop, list, read
  or remove do not. Removing a space or an environment with no recorded
  backend removes nothing. `Records` is what it reads; an implementation
  in memory serves tests.
- `openseat_exec::kinds::make` builds a backend from its entry and refuses
  a kind that declares `remote`, `tcp` or `volume`.
- The fake backend: every declaration settable, the three operations of a
  move recorded and scriptable, a constructor that declares a stream of
  output and a capacity of its own, and `Environments` from what a test
  gives it.
- The conformance suite asks every kind for the three operations of a
  move: a kind that has them passes a round trip, any other answers
  unsupported for all three.

### Stage 4, piece 4.1-A: changed after its review

- `Backends` decides where an instance runs once, by its version when it
  starts or by the backend that lists it after a restart, and never
  changes it. Hub socket directories are routed by the version and kept
  apart: they never decide where an instance runs. Before, a directory
  made by the space's record could send a later `stop` to the wrong
  backend.
- An instance is forgotten once stopped, once its run is removed, and when
  its start fails. The last 4096 forgotten are still found, so that a
  second stop reaches the same backend.
- `list` and `hub_socket_dirs` answer per backend and never fail as a
  whole. A caller holds the spaces of a backend that failed to list,
  starts no replacement and treats nothing as gone until it lists again.
- `hand_over_space` and `take_space` name the backend: a move's two
  directions cannot share one record.
- A protection left out of the declarations counts as missing:
  `unprotected` and `refuses_instance` fail closed.
  `check_declarations` refuses a declaration that leaves one out, or
  lists no way to listen.
- Every backend takes its builds' turn from one Hub-wide limit
  (`builds.concurrent`): `kinds::make` takes the shared `BuildSlots`.
- `start` and `start_run` read the backend's state again once the unit
  exists, and stop it at once if the backend was stopped meanwhile.
- A run whose version is recorded on no backend answers `instance.lost`,
  so the runner gives it up after its time limit instead of asking for
  ever. A stopped or missing backend still answers "ask again".
- Planning, resolving, discarding a resolution and checking the platform
  of an environment are routed by `Backends`; removing one runs off the
  runtime's threads.
- `Backends::new` refuses two backends of one name and a default that is
  not configured. A stored declaration without `testing_only` is refused.
- `docs/install.md`, `docs/troubleshooting.md`, the install test and the
  host test of the `systemd` backend treat `PENDING` as not ready.

### Stage 4, piece 4.2-A

The refusals of the testing backend (C49), and the Hub's tests as an
unprivileged user (C64).

- A Hub with a backend of kind `process`, the testing backend, refuses to
  start, whatever else is set: as user id 0 (real or effective); and
  where any of `/run/openseat-helper`, the helper's socket
  `/run/openseat-helper/helper.sock`, `/run/openseat-pam`,
  `openseat-pam`'s socket `/run/openseat-pam/pam.sock`, or the `socket` of
  a configured `pam` provider is present. Present is any answer of
  `symlink_metadata` but "not found": a link to nothing and a path that
  cannot be examined count. Each message names its cause and what to
  change; nothing lifts them. The refusal of a `process` entry beside
  another backend stays where it was, in the reading of `[[backends]]`.
- `startup::refuse_testing_backend(config, uid, present)` and
  `startup::present(path)`, called first by every `startup::build*`, so
  that `serve`, `init-admin` and the in-process tests pass the same
  refusal. `openseat-hub check` reports it as a problem.
- `openseat-helper` refuses to serve with a configuration that has a
  `process` backend, before it binds any socket, `--socket` included.
- `tests/testing_backend.rs`: each refusal with the user id and the paths
  given by the test; `present` on a link to nothing and below a
  directory that cannot be searched; `build` and `check` with a file at a
  configured `pam` provider's socket.
- `e2e_pam` runs on the `systemd` backend with the helper's
  configuration, since on the host the helper's socket is present;
  `common::Hub::on_systemd` makes such a Hub. `scripts/host-tests.sh`
  runs it with `OPENSEAT_TEST_BACKEND=systemd`; the count of its programs
  is unchanged (fourteen).
- `sign_in_pam` names a `systemd` backend: its stand-in for
  `openseat-pam` listens at the provider's socket, where a `process` Hub
  refuses to start. It deploys nothing.
- CI: in the `check` job the tests of every crate but `openseat-helper`
  run as the runner's own user, the Hub's in both of its steps, before
  the helper's, which alone need root (they change the owner of files).
  Run as another user, the tests of every other crate passed;
  `openseat-pam`'s need root only in the host tests. A test checks that
  the Hub's tests do not run as root where `OPENSEAT_TEST_UNPRIVILEGED=1`
  says so. One Hub test needed root only by accident and is changed:
  `config::tests::a_client_secret_is_read_only_from_a_file_of_its_owner_alone`
  wrote over a file of mode 0400; it makes the file anew.
  Playwright's Chromium is installed for the runner's user.
- Documentation: the refusals and "the testing backend" in
  `docs/configuration.md`, `docs/install.md`, `docs/security-review.md`
  and `docs/platforms.md`; no bubblewrap; setting up the helper or
  `openseat-pam` later needs root, and the Hub's next start refuses; the
  Hub's tests run as an unprivileged user.

#### Changed after the review

- Capabilities: a Hub with the testing backend also refuses to start
  while it holds any capability in its inheritable, permitted, effective
  or ambient set (ambient ones pass to content), `CAP_NET_BIND_SERVICE`
  included, and with a saved or file-system user id 0. It reads them from
  `/proc/self/status` and refuses when it cannot.
  `refuse_testing_backend(config, privileges, present)` takes
  `startup::privileges()` (a `Result<Privileges, String>`) in place of
  the user id; `hub_uid` is gone.
- `serve` makes the refusal before it sets up telemetry. A test tries
  each public `startup::build*` and fails when a new one is not tried.
- `check` says that it judges the user running it, and to run it as the
  Hub's user.
- The package's `postrm` removes `/run/openseat-helper` and
  `/run/openseat-pam` (the lock files of `openseat-pam` and the sockets
  with them; anything else is left and named), on remove and on purge.
  The `package` job checks that they are gone after each purge, and no
  longer removes them itself or hides a failed purge. When the package
  is replaced by a version without `openseat-pam` (the way back to the
  package of stage 1), its `postrm upgrade` stops `openseat-pam.socket`
  and removes `/run/openseat-pam`, which that version would never
  remove. Stage 1's own postrm leaves `/run/openseat-helper`, which a
  released package cannot change: after the way back from stage 1 the
  job removes that one directory by hand, only if empty, and lists both
  directories before and after each purge.
- Root-only checks that the unprivileged Hub tests skipped silently:
  the refusal of a client secret of another user, and of IdP metadata in
  a directory of another user, are shown unprivileged by giving the
  readers another Hub user id; a file of metadata of another user needs
  root and is `config::tests::as_root_idp_metadata_of_another_user_in_the_hubs_directory_is_refused`,
  which the `check` job runs as root (`OPENSEAT_TEST_AS_ROOT=1`) and
  which elsewhere says it is skipped. `e2e_jobs`' hostile output also
  plants a link to a file of the test's own user outside the Hub's data,
  which an unprivileged Hub could write, beside `/etc/passwd`.
- `sign_in_pam` skips, and says why, on a machine where the helper's
  socket is present, so that its `systemd` backend never asks a real
  helper to probe. Piece 4.2-C moves it to a `test` backend.
- README: the root tests run through `cargo test --config` with `sudo` as
  the runner, so that root leaves nothing in `target`.
- `operator_types`' test that a check's child inherits nothing but its
  pipes failed on its first run as the CI runner's user: the runner
  leaves pipes open without close-on-exec to the programs it starts, and
  they pass through to any child (`sudo` had closed them). The test now
  leaves out, and names, what its own program was given that way; the
  Hub cannot mark such descriptors without `unsafe`, a known gap now in
  docs/security-review.md. The `check` job's unprivileged steps run with
  `--no-fail-fast`.

#### Not in this piece

- `require = ["fs_isolation"]` on a `process` backend starts nothing,
  with `isolation.protection_missing`: there is no `require` per backend
  to apply yet. Pieces 4.1-B and 4.1-C, which apply it.
- A fixture on `process` reads another space's secret file, as a
  documented limitation: secrets on `process` need `allow_unprotected`
  after C67. Piece 4.1-D, with `common`'s `allow_unprotected`.

### Stage 4, piece 4.0-B: the store, the configuration and the shapes of backends

- Migration 0017: the tables `backends`, `protection_checks`, `rebuilds`
  and `rebuild_spaces`; the columns `spaces.backend` (with an index),
  `versions.backend`, `environments.backend` and
  `space_hub.approved_backend`. Every existing row has no backend; the
  Hub assigns them at its first start after the migration (a later
  piece). Deleting a space keeps its rows of rebuilds (see the changes
  after the review below). No row refers to the account that changed a backend's
  state or started a rebuild, so the account can be deleted.
- The store: `BackendRepo` (the recorded backends and their states,
  what each space, version, run and environment runs on, the assignment
  of an upgrade, what a backend established) and `RebuildRepo` (one
  running rebuild at a time). `update_space` never writes a space's
  backend.
- `[[backends]]` takes `publishers`, `require`, `max_instances` and
  `max_memory`; `[safeguards] allow_unprotected` is new, and accepted
  only with a loopback `server.listen` and `server.hub_host`. A second
  `systemd` entry is refused, as is a `systemd` entry with `require`
  beside a written `isolation.require`, and a default backend with
  `publishers`. These keys are read and checked; later pieces apply
  them.
- The `test` backend kind exists only in test builds (the feature
  `test-kind` of `openseat-types`); a release refuses it as an unknown
  kind, which `scripts/build-release.sh` checks.
- The project file takes `[backend]` with `name` and `image`; a file
  without it is written as before.
- The API's new shapes: a space's `backend`, `unprotected` and
  `state_detail`; a version's `backend`; a deployment's `warnings` and
  the trigger `rebuild`; `admin status`'s `backends`; an owner
  approval's `backend` and `backend_unprotected`. Each is left out when
  empty, so an answer without them is as before, except `admin
  status`'s `backends`, which is always there (`[]` for now). Five routes:
  `GET /admin/backends`, `POST /admin/backends/{name}/state`,
  `POST /admin/rebuilds`, `GET /admin/rebuilds/{id}` and
  `POST /admin/rebuilds/{id}/cancel`; they answer `501` until their
  pieces are built.
- Ten error codes: `backend.unknown`, `backend.closed`,
  `backend.not_allowed`, `backend.mismatch`, `backend.stopped`,
  `backend.missing`, `backend.weaker`, `backend.is_default`,
  `safeguards.backend_unprotected` and `rebuild.in_progress`, each with
  its entry in `docs/troubleshooting.md`.
- Tests: `crates/openseat-types/src/config.rs`,
  `crates/openseat-types/src/api/backends.rs` and `rebuilds.rs`,
  `crates/openseat-store/src/conformance/backends.rs`,
  `crates/openseat-store/tests/sqlite_conformance.rs` (the migration
  undone, and the upgrade of a stage 3d database).

### Stage 4, piece 4.3-A

Connecting to an instance without following links (C74).

- Security: on the `systemd` backend, any publisher who could deploy to
  a space could use the Hub to reach other spaces' applications. The
  instance's runtime directory has been writable by the instance since
  stage 1, and the Hub followed a symbolic link there when it connected
  to the instance. An application could replace its socket with a link to
  another space's socket, and the Hub then sent requests meant for the
  publisher's own application to the other one, with the signed-in
  visitor's identity headers, and returned the answers. So a publisher
  could read and act in any other space's application as themselves,
  without access to that space, and, by switching the link while its own
  pages run in a visitor's browser, as each user who visits their
  application. The same reached any service that speaks HTTP on a Unix
  socket the Hub's user may connect to. The helper, `openseat-pam` and
  the units' Hub sockets were not reachable this way: they refuse such
  requests. The `process` backend isolates nothing, so it is not changed
  by this. No version has been released with the hole: there is no tag
  and no release.
  What to do: upgrade. Nothing of the Hub's own (keys, database,
  passwords) could be read this way, so nothing of the Hub's needs to be
  replaced. If publishers you do not trust with every other space
  deployed on a `systemd` Hub built before this change, treat what other
  spaces' applications show or let their users do as possibly read or
  done by those publishers. Replace any secret such an application shows
  to its users, such as tokens on a settings page. If the Hub's user can
  reach a container runtime's API socket, check that host too. Until you
  upgrade, trust every publisher with every space, as the
  [README](./README.md) already asks.
  Now the Hub opens the runtime directory and the socket without
  following a link, connects only to a socket of the space's user (on
  `process`, of the Hub's user) through the descriptor it checked, and
  requires the listening process to run as that user. Anything else
  leaves the instance unreachable or not ready, with the path and what
  was found in the Hub's log. Clients see the usual "could not be
  reached" answer. No configuration changes.
- `openseat_exec::connect`: `Owner`, `open_socket` and `connect`, the one
  way every kind connects; `probe::probe_socket` takes a directory, a
  name and an owner.
- Tests: `crates/openseat-exec/src/connect.rs` (a link to a live socket,
  a linked runtime directory, a regular file, a named pipe, a directory,
  a dangling link, a socket and a hard link of another user, a listener
  of another user when run as root, the honest socket, a socket swapped
  for a link in a loop while connecting, and a guard that no other
  `UnixStream::connect` remains in the crates that reach instances),
  `probe.rs`, the `systemd` backend on a fake runtime directory, and the
  conformance case `never_connects_through_a_link`, which `process` runs
  here and `systemd` runs on a host.

### Stage 4, piece 4.0-C: rebuilding

- `POST /admin/rebuilds`, `GET /admin/rebuilds/{id}` and
  `POST /admin/rebuilds/{id}/cancel` are built (administrators, with
  the `admin` scope). A rebuild deploys the active version of each
  named space, or of every space with one, again: one space after
  another, with the space's settings kept, by the administrator, with
  the trigger `rebuild`. A space whose deployment fails keeps what it
  ran and the rebuild goes on. One runs at a time
  (`rebuild.in_progress`, whose detail names it). A cancel lets the
  deployment under way end and starts no other. The rebuild is stored:
  a Hub that stops during it goes on with the next space at its start,
  and the space that was cut off is `failed`; no space is deployed
  twice. A space deleted during it leaves it; one with a deployment in
  progress is rebuilt after it, from what that deployment made active.
  `to_backend` and `allow_weaker` are refused with `request.invalid`.
  Events `rebuild.started`, `rebuild.finished` and `rebuild.cancelled`
  carry the counts.
- A space with an integration attached as `owner` is skipped, and listed
  first with the reason, unless `include_owner_integrations` is given; a
  rebuild records no approval of the owner, as following does not, so
  the owner approves the space again. A space with no active version is
  skipped.
- A rebuild keeps following (C58): its deployment names the source of
  the version it rebuilds, does not stop following, and its failure does
  not count as a failed try of the commit. A push during a rebuild is
  deployed after it, once.
- A rebuild of a version from a foreign bundle keeps the version's
  parameters, which the converted project file does not declare.
- The store: a deployment with the trigger `rebuild` takes a space's
  lock as a person's does (the lock took every trigger but `request` for
  following's). Conformance case
  `a_rebuild_locks_a_space_as_a_request_does`.
- The CLI: `openseat admin rebuild <space>... | --all
  [--include-owner-integrations] [--no-wait]` follows the rebuild,
  printing each space as it ends, and ends with exit code 1 when a space
  failed or the rebuild was cancelled; `openseat admin rebuilds <id>
  [--cancel]`.
- At start the Hub takes up a rebuild the last Hub left running, after
  adoption.
- Documentation: rebuilding in `docs/cli.md`; after an upgrade of the
  host's system in `docs/upgrade.md`; `rebuild.in_progress` in
  `docs/troubleshooting.md`.
- Tests: `crates/openseat-deploy/tests/rebuild.rs` (order, one at a
  time, a failure, the skip rule, refusals, cancel, a restart, a
  deployment under way, a deleted space), `follow.rs` (following goes
  on), `crates/openseat-cli/tests/cli.rs`, the Hub's `in_process.rs`
  (the routes' refusals and `409`), `e2e_rebuild.rs` (two spaces rebuilt
  while a client asks each every 100 ms; in the neutral suite, so
  `scripts/host-tests.sh` builds fifteen programs) and `e2e_systemd.rs`
  (a space made `platform_changed` serves a new version after a
  rebuild).

### Stage 4, piece 4.1-G: the backend in the owner's approval

- The backend a space runs on is part of what its owner approves (C56).
  `openseat-deploy`'s `approval` has the part `backend`: `differing`
  reports it when the space's backend is not the approved one, compared
  as they are, so that a backend missing on one side never matches one
  named on the other; the owner's token is withheld while it differs.
- Only `openseat integrations approve` approves a backend, and the
  owner's first deployment of a space: one while every deployment of the
  space so far was the owner's own request, with no Git source. Any
  later deployment or rollback of the owner's approves the version and
  the settings as before, never the backend; attaching an integration as
  the owner's keeps the backend the owner approved before.
- The state's digest covers the backend, so that an approval and a run
  made on one backend never match on another. A runner's unit is given
  the digest on its version's backend. A state with no backend, or on
  the backend `default` of an installation without `[[backends]]`, has
  the digest it had before (C48): an approval given before the upgrade
  stays valid, with the same digests, once the upgrade gave the space
  and the approval that backend.
- Whether a backend is unprotected is shown and approves nothing: a
  backend found unprotected withholds tokens by the safeguards' rule,
  and the approval holds as it was once it is protected again.
- The API: `owner_approval` has `backend`, the backend the space runs
  on, which `approve` approves, and `backend_unprotected`, which stays
  `false` until the safeguards' piece says otherwise; a `changed` entry
  of the part `backend` has `approved_backend`. A move's event
  `space.moved` names who changed the part. Each new field is left out
  when empty.
- The CLI: `integrations approve` and `attach --as owner` show the
  backend, whether it is unprotected, and for a moved space the backend
  approved and the one the space is on now.
- Tests: `crates/openseat-deploy/src/approval.rs` (the rule, the
  digest of a state on the default backend against its value before
  this stage), `crates/openseat-deploy/tests/approval.rs` (deployments,
  a move, the upgrade's assignment), `crates/openseat-hub/tests/integrations.rs`
  (the owner's token and the API across a move),
  `crates/openseat-types/src/api/hub_socket.rs` and
  `crates/openseat-cli/src/cmd/integrations.rs`.

### Stage 4, piece 4.3-A: changed after its review

- On the `systemd` backend the space's user, whom an instance's socket
  must belong to, is never root and never the Hub's own user, and its
  group must be its own, as the helper makes it. Otherwise the instance
  is not reachable and not ready. The Hub's log and the instance's
  events say why, for example "the space's data directory ... belongs to
  root" after a data directory was restored as root. The same holds for
  the user a unit's Hub socket accepts.
- An instance whose socket is a link, or anything but a socket of the
  space's user, is no longer reported running. On `systemd` the status
  used to follow a link, so it showed whether a path the link named
  existed. The `process` backend looks the same way.
- Connecting without `/proc` mounted fails with a message that says so.
- The space's user is remembered for each instance until it is stopped
  or ends, instead of being read for every request.
- Tests: the listener's user is checked without root (the expected user
  given apart). The guard test now searches every crate of the workspace
  for more ways of connecting a Unix socket, with an explicit list of
  the files allowed to connect and why.

### Stage 4, piece 4.0-B: changed after its review

- `docs/upgrade.md` has the note for migration 17 and for the
  configuration that stage 4 refuses: a second `systemd` entry, a backend
  name that is not a lower-case label. It also says that an `openseat`
  client of stage 3d cannot read a deployment or a version that a
  rebuild made, so the client is upgraded with the Hub.
- Migration 0017, before its release: `rebuild_spaces` has no key to
  `spaces` or `deployments`, holds `space_name`, and has a position
  unique within a rebuild. Deleting a space keeps its rows: they keep
  the name it had, and in a running rebuild a space still waiting or
  deploying is `skipped` with the reason "the space was deleted".
- The store: of two rebuilds started at once the second gets `false`
  from its insert's own conflict, not from a check before it.
  `insert_rebuild`'s errors are pinned: other content under the same id,
  a row of another rebuild, an unknown space, a space or a position
  given twice. `update_rebuild_space` takes `now`, moves the rebuild's
  `updated_at` and revision, and refuses a rebuild that is over, with one
  exception that the rebuild of piece 4.0-C needs: a space that had not
  ended takes its end, so the deployment under way when a rebuild is
  cancelled is recorded. A rebuild's answer lists a space deleted
  meanwhile as `skipped`, under the name it had; before, the space left
  the list.
  `finish_rebuild` refuses `running`. A backend's state is a
  `BackendState`, and `missing` is never stored.
- The configuration: a backend name is a lower-case label;
  `max_instances` and `max_memory` are refused for `systemd` and
  `process`, and `max_memory = 0` is refused. `credential_files` lists
  the keys of `content.certificates`, and a test puts every path of
  the shipped example on one side. `BackendKind::is_test` names `test`
  alone, and the Hub's run directory follows
  `BackendKind::uses_helper`, so a kind added later must be classified.
  The feature `test-kind` is refused in a build without debug
  assertions.
- The API: `DeploymentTrigger`, `StateDetail`, `BackendState`,
  `RebuildState`, `RebuildSpaceState` and `ProtectionLevel` read a value
  of a newer Hub as `unknown`, and a protection of a newer Hub is left
  out of a list; the Hub never writes them.
- `docs/configuration.md` describes the new keys of `[[backends]]` and
  `[safeguards]`; `docs/troubleshooting.md` gives the second case of
  `safeguards.backend_unprotected`, and says that a `rebuild.in_progress`
  answer names the running rebuild.

### Stage 4, piece 4.1-B

- The Hub works on the set of backends. Every configured backend is
  built from its entry, with its declarations checked, recorded in the
  store (a name recorded with another kind refuses the start),
  established and kept up (the probe is tried again per backend). A
  deployment, an instance, a run, an environment and a space's data
  directory go to the backend the store records for them, also after a
  restart. Nothing falls through to another backend: a stopped backend
  refuses with `503` `backend.stopped`, one that is no longer configured
  with `503` `backend.missing`, both in the deployment's Restore phase
  before anything is built; a space's deletion on a missing backend is
  refused and the space is kept.
- A first deployment records the default backend on the space before
  its data directory is prepared, so a deployment that fails later
  leaves the space on the backend that holds its directory. Versions and
  environments record the backend they were made on. Databases upgraded
  to stage 4 keep no backend on their rows until a later piece assigns
  them; until then a version with none is refused as lost
  (`instance.lost`), never started on another backend.
- Protections are required per backend: a space's deployment and its
  runs are refused when its own backend lacks a protection that backend
  requires, never because another backend lacks one. The refusal's
  detail names the backend in a new field `backend`. A rebuild checks
  the backend of each space it names, or every backend when it rebuilds
  all spaces. A deployment that
  reaches the deployer on such a backend fails in the Restore phase,
  before an environment is built, where it failed in the Start phase.
- At start, each backend's instances are adopted on it. A backend that
  cannot list its instances yet is adopted again until it can. A run is
  stopped and removed on the backend of its version.
- Capacity is counted per budget: the host's, or a backend's own when it
  declares one. A backend with a capacity of its own needs
  `max_instances`, or the start is refused.
- Removed environments, space directories and stray runs are removed on
  their own backend. Retention leaves an environment on a missing
  backend for later and goes on with the others.
- `openseat-hub check` reports every backend. On an installation of one
  `systemd` backend its lines are as before, byte for byte; a test
  holds the text written by the Hub of piece 4.1-A.
- Nothing outside the code of a backend kind names a kind:
  `cargo xtask check-kinds` refuses `ProcessBackend`, `SystemdBackend`,
  `FakeBackend`, `BackendKind::` and `HELPER_SOCKET` elsewhere, and runs
  in CI. `check-deps` refuses the feature `test-kind` outside
  dev-dependencies.
- For tests: `startup::build_with_backends` builds a Hub with backends of
  the `test` kind that the test gives; it refuses what every start
  refuses, and any other kind.
- Unchanged: environment keys, spec hashes (the backend is not part of
  the hash), plans, digests, unit names and paths, accepted
  configuration, and the routes and error codes.

### Stage 5, piece 5.1-B1

- The first half of the Postgres store, `openseat_store::postgres`
  (feature `postgres`, on by default). The Hub does not use it yet.
  `PgStore` implements every trait of `Store`: users, groups,
  identities, tokens, sign-in attempts, sessions, device codes and
  provider records, SAML sign-ins, host accounts, leases, events and
  environments are written; every other method answers
  `storage.database_unavailable` with "not in this build".
- Connecting: TLS with `verify-full` by default, `verify-ca`, or none
  only for a Unix socket directory. `verify-ca` checks the certificate's
  names as well: with sqlx 0.8.6 and rustls 0.23 a certificate for
  another name is refused in both modes, and a test pins this. The CA
  file given is trusted in addition to the system's roots, not instead
  of them. The password is never in a log line, an error, `Debug` output
  or the process list, and no statement text is logged. Connection
  settings from `PG…` variables in the environment are refused, by
  name. Two pools, for requests and for background work.
- At start the store refuses, with `storage.database_unsupported`, a
  server older than 15, a database not in UTF8 or without the collation
  `"C"`, transactions that do not start at read committed, a role that
  is a superuser, a schema the role does not own, and a `search_path`
  that names anything but the schema. The setting is read as well as
  `current_schemas`, which leaves out a schema that does not exist yet.
  The Hub's lease of the database is taken with `hold_hub`; another
  holder gives `storage.database_in_use`.
- One baseline migration, `migrations/postgres/0017_baseline.sql`, at
  the SQLite migration of the same number; its tables, keys, references,
  indexes and checks are compared with SQLite's by a test. Migrations run
  in one transaction each under an advisory lock.
- Every write runs in one retry wrapper: up to five tries on a
  serialization failure or a deadlock, once more on a connection lost
  before the commit, and "outcome unknown" when the commit's answer is
  lost. The first statement of each write is its guard, named in one
  table (`postgres::kinds`). Server errors are mapped by their SQLSTATE;
  the server's message, which can hold a row's values, is never passed
  on.
- Tests: `tests/postgres_conformance.rs` runs the conformance cases of
  these repositories and the tests specific to Postgres when
  `OPENSEAT_TEST_POSTGRES` names a server, and skips with a reason
  otherwise; with `OPENSEAT_REQUIRE_POSTGRES=1` it fails instead. Each
  guarded write is paused after its guard by a test-only hook, and a
  second writer is shown to wait; without the guard the anomaly is shown.
  Six conformance cases of these repositories create a space, which is
  not in this build; they are listed in the test file (`LEFT_OUT`), and a
  test fails as soon as one of them no longer reaches a stub.
  `tests/sqlite_pins.rs` pins the SHA-256 of every SQLite migration and
  of the SQL texts of every file of `src/sqlite`.
- CI: a `postgres` job runs the suite on PostgreSQL 15 and 19, the
  official Alpine images pinned by digest, with a certificate and a
  password made in the job.

### Stage 4, piece 4.2-C: the `pam` refusal

- A Hub with the testing backend (`process`) refuses to start with any
  sign-in provider of type `pam` (C49), also when no socket of
  `openseat-pam` is present. The passwords of the host's accounts would
  pass through a Hub that protects nothing. The message names the
  provider, says that `safeguards.allow_unprotected` does not lift the
  refusal, and says to remove the provider or use the `systemd` backend.
  `startup::refuse_testing_backend` makes it after its other refusals,
  so a present socket is still named first. `startup::build*` and
  `openseat-hub check` refuse the same, as for the other refusals.
- `tests/testing_backend.rs`: the refusal with and without
  `allow_unprotected`, for a provider with its own socket and one at the
  default socket; `startup::build` refuses a `pam` provider whose socket
  is absent. The test that a Hub on the testing backend starts where
  nothing is present no longer has a `pam` provider, since that is now
  refused.
- `tests/sign_in_pam.rs` runs on a backend of the `test` kind, a fake
  that declares every protection, given with
  `startup::build_with_backends`, in place of a `systemd` backend. It no
  longer skips on a machine where the helper's socket is present. Its
  assertions are unchanged.
- Documentation: `docs/sign-in.md` says that `pam` is refused on the
  testing backend; the lists of refusals in `docs/configuration.md`,
  `docs/install.md` and `docs/security-review.md` name it.

### Stage 4, piece 4.1-C: choosing a backend, and its state

- A space chooses its backend at its first deployment, in the plan
  phase, before anything is built: the one its project file names in
  `[backend] name`, or the default one (C27, C28). The choice is
  recorded and does not change afterwards. A later deployment that names
  another backend fails with `backend.mismatch`; so does a rollback to a
  version built on another backend. `Deployer::choose_backend(space,
  project, user)` is the one place that decides.
- A first deployment fails, and the space stays on no backend, on a name
  that is not configured (`backend.unknown`), on a closed backend
  (`backend.closed`), on a stopped one (`backend.stopped`), and when the
  backend's `publishers` do not admit the user (`backend.not_allowed`).
  `publishers` now takes effect; it is checked for later deployments,
  rollbacks and followed deployments too, and for the owner of a space
  that a rebuild deploys. Nothing falls through to another backend
  (C53). The set of backends checks `closed` again where the space's
  backend is recorded, so that a close between the plan and the record
  cannot let a new space in.
- Changed: a deployment of a space whose backend is no longer
  configured now fails at its plan phase with `backend.unknown` (C32),
  not later with `backend.missing`. A request to such a space and its
  deletion are still `503` `backend.missing`.
- `GET /api/v1/admin/backends` and `POST
  /api/v1/admin/backends/{name}/state` replace the `501` answers.
  `openseat admin backends [open|close|stop <name>]` uses them. Closing
  the default is `409` `backend.is_default`. Stopping a backend writes
  the state first, then removes its spaces from the dispatcher, cancels
  its runs under way and stops what is left of its instances; its
  spaces answer `503` `backend.stopped` on the error page. Opening it
  starts them again. Each change is the event `backend.state_changed`,
  with its actor.
- At start, before anything reads a backend (F2 of the review of
  4.1-B): a default backend that the database records as `closed` refuses
  the start and names both ways out (C59). At the first start after
  migration 17, the spaces with a deployment, the versions, the
  environments and the owners' approvals are given to the default
  backend when it is of kind `systemd`, once, as the event
  `backend.assigned` (C60). With a default of another kind the start is
  refused and names `openseat-hub backend assign <name>`. Spaces on a
  backend that is no longer configured are logged, and a recorded name
  beside a new name of the same kind is named as a possible rename.
- `openseat-hub backend open <name>` and `openseat-hub backend assign
  <name>` change the database while the Hub is stopped.
- A space shows `backend` and, on a missing backend, `state_detail`
  `backend_missing`; a version shows `backend`. `openseat status` prints
  the backend, and `openseat versions` marks a version built on another
  backend than the space's.
- A rebuild skips a space on a stopped or missing backend with the
  reason. A rebuild of all spaces checks the protections only of
  backends that have spaces, and no longer refuses because of a backend
  that is not configured (F10 of the review of 4.1-B).
- The deployments route checks protections early only for a backend it
  knows: the space's, or the Hub's only one. A new space on a Hub with
  several backends is checked on the backend it chooses, before
  anything is built.
- Tests: `openseat-deploy` `tests/backends.rs`, `tests/rebuild.rs`,
  `tests/follow.rs`; `openseat-exec` `tests/set.rs`; `openseat-hub`
  `tests/backends.rs`, `tests/upgrade_backends.rs` (with `sqlx` as a
  dev-dependency, to make a database look as stage 3d left it);
  `openseat-cli` `tests/cli.rs`.

### Stage 4, piece 4.0-C: changed after its review

- A rebuild started right after a cancel, or at the moment another
  ended, is now always driven. Before, it could stay `running` with every
  space `waiting`, and every later rebuild got `rebuild.in_progress`. One
  task of the Hub drives the stored rebuilds. A start, a cancel, a look at
  a rebuild that is not settled, and the Hub's start wake it. A task that
  is woken while it works looks at the store again before it ends.
- When the database fails during a rebuild, the task tries again after a
  pause (1, 5, 15 and 60 seconds). After the last try it ends the
  rebuild, and the spaces not yet begun are `failed` with the reason. The
  `rebuild.finished` event then has an `error`. A space whose end could
  not be recorded takes it at the next wake of the task.
- A cancel ends the rebuild and skips its waiting spaces in one step of
  the store. A space that waited for someone else's deployment when the
  rebuild was cancelled is now `skipped`; before, it stayed `deploying`
  for ever, with no deployment. At its start, a Hub gives their end to the
  spaces of rebuilds that are over and still `waiting` or `deploying`.
- A rebuild goes on only while the administrator who started it is an
  enabled administrator. Otherwise the spaces not yet begun are skipped
  with the reason. Before, only deleting the account stopped it.
- An integration attached as `owner` while a space is rebuilt is checked
  again before the switch. If the rebuild does not include such spaces,
  the space keeps what it ran, and is `failed` with the reason.
- An environment whose record names another platform than the host's is
  no longer reused when its key is the same: it is built again in its
  place. Before, a rebuild of such a space reused it, and the space stayed
  `platform_changed` after a rebuild that reported success. A real
  upgrade changes the key, so this was seen only by the systemd host
  test, which changes the record and keeps the key.
- Store: `RebuildRepo::end_rebuild` (ends a running rebuild and gives its
  waiting spaces an end, in one step) and
  `RebuildRepo::unsettled_rebuilds` (the rebuilds that are over with a
  space still `waiting` or `deploying`), with a conformance case. The
  PostgreSQL store does not have them yet. The SQLite pins are taken
  again for `src/sqlite/rebuilds.rs`.

### Stage 4, piece 4.1-B: changed after its review

- A start that the set of backends refuses before any backend is asked
  (the backend is stopped, not configured, recorded nowhere, or lacks a
  protection it requires) leaves nothing to stop: the instance is
  forgotten, its room in the budget is given back at once, and no stop is
  tried again and again. Starts of the space wait five seconds before the
  next try. Requests get the refusal's own code, such as
  `backend.stopped`, `backend.missing` or `isolation.protection_missing`.
  Such a refusal is not a crash: it does not put the space into its
  crash-loop wait and is not reported as `instance.exited_at_start`. A
  backend stopped after a deployment began and just before its new
  instance starts fails the deployment with `backend.stopped`; what ran
  before still serves (C59).
- A start that the set refuses only after the instance exists (the
  backend was stopped meanwhile) stops it; if that stop fails, the
  instance is reported as possibly running, so that the caller stops it
  again. The same holds for runs, which are also removed. `prepare` and
  `resolve` hold the backend's start lock, so that a stop of the backend
  waits for them. The clean-up of a run recorded nowhere asks every
  backend, also after one of them fails.
- Rows of an upgraded installation that have no backend yet are waited
  for, never given up. At start the instances of a space whose spec
  cannot be read (no backend recorded for its version, or a backend that
  is not configured) are held: left running, counted in the budget, and
  not stopped as unknown. `Dispatcher::adopt_spaces` adopts them once
  their space has a spec; piece 4.1-C calls it after its assignment
  (C60). A queued run of a version with no backend stays queued. A run
  found running after a restart whose version has no backend is not given
  up after its time limit. The Hub socket directories of such runs are
  not removed by the sweep at start.
- Retention keeps the row of an unused environment that has no backend
  recorded, since it cannot remove its directory; it logs why. Deleting a
  space that has no backend recorded and has versions with none is
  refused with `instance.lost` until the backend is recorded; nothing is
  deleted. A space with no backend and no such version (its first
  deployment failed before anything was prepared) is deleted as before.
  The run lookup of the deployer no longer takes the space's backend for
  a stored version that has none (C53); only a run whose version was
  never stored, a render, goes by its space.
- The run queue counts per budget again as it did before the set: the
  oldest run that does not fit in its budget keeps its turn, and smaller
  runs on the same budget do not start before it. Runs on another budget
  are not held up (C48).
- A run on a stopped or missing backend fails with that backend's code,
  not `run.lost`, and is not tried again.
- `cargo xtask check-kinds` also refuses `BackendKind` imported under
  another name or aliased with `type`, and calls of `testing_only()`,
  `is_test()`, `uses_helper()` and `uses_host_limits()` outside the kinds'
  code. It reads to the end of a file and skips only the `#[cfg(test)]`
  module itself, ignores comments, strings and characters, and reads
  `build.rs`, `benches`, `examples` and the xtask too. Each exception
  allows an exact number of uses in its file: one more is refused, and
  one less asks for the exception to be lowered.
- Differences on a Hub of one backend, now listed in
  [Upgrading](docs/upgrade.md):
  - renaming the backend's entry leaves the spaces on a backend that is
    not configured: the instances drain, and putting the name back puts
    everything back (C53: a name recorded on a space is never served by
    another);
  - while the backend cannot list its instances at start, requests get
    `node.at_capacity` with a message that names the backend, where stage
    3d answered `space.not_deployed`;
  - a refused rebuild has the field `backend` in its detail, and is
    refused in the same cases as before;
  - the log of an instance this Hub no longer knows is read on the one
    backend, as before; with several backends it is not;
  - a deployment refused for a missing protection fails in the Restore
    phase for content with and without an environment.
- Environments: the store records one backend per environment key. This
  is right only while no two configured backends can plan the same key,
  which holds while each kind is configured once (the key names the kind,
  C63). Before two backends of one kind may share a Hub, the backend's
  name must become part of the key, or environments must be recorded and
  routed per key and backend. The deployer's tests with two `test` fakes
  plan each fake's environments for a platform of its own, so that they
  never share a key.
- For later pieces: `Dispatcher::adopt_with(wanted, held)`,
  `Dispatcher::adopt_spaces(wanted)`, `AdoptionReport::kept`,
  `SocketBackend::sweep(kept)`, `openseat_exec::error::refused_before_start`
  and, for tests, `FakeBackend::hold_prepares`.
- The test `a_typeless_space_with_an_upload_under_way_is_kept` waits for
  the upload's writer to end instead of assuming it has.

### Stage 5, piece 5.1-C1: configuration, environment and text, on both databases

- A new table `[database]` in `hub.toml` (`openseat_types::config::DatabaseConfig`).
  Without it, or with `kind = "sqlite"` alone, the Hub uses SQLite in
  `server.data_dir` exactly as before. With SQLite any other key of the
  table is refused at load, naming it. With `kind = "postgres"`, `host` is
  required; `tls = "disable"` is accepted only for a Unix socket directory;
  a client certificate needs its key; the schema is lower-case letters,
  digits and `_`. A `password` key is refused, naming the key and not the
  value. See `docs/configuration.md` and the new `docs/postgres.md`.
- This release reads and checks the table, but cannot use PostgreSQL yet:
  with `kind = "postgres"` every command that opens the database
  (`serve`, `check`, `init-admin`, `backup`, `rotate-keys`,
  `backend open`, `backend assign`) makes its checks and then refuses to
  start with `storage.database_unsupported`. It never uses SQLite in its
  place. `check` stops there and reports nothing else. A later piece (5.1-C2) lets the Hub run
  on PostgreSQL.
- Those checks: no `PG*` variable of the thirteen the PostgreSQL client
  reads is set, named and never shown with its value
  (`openseat_hub::environment`); the password file and the client key
  belong to the Hub's user or root and nobody else may read or write them
  (a symbolic link is followed and the file it names checked; a named
  pipe or anything else that is not a regular file is refused before it
  is opened, so the start never waits on it); the password loses one trailing `\n` or `\r\n` and nothing else. A Hub on
  SQLite ignores `PG*` variables. Both files are listed by
  `credential_files`, which the refusals of the testing backend count.
- Text that PostgreSQL would refuse is now refused where it comes in, on
  both databases (C39), with `request.invalid` (`400`), or with the sign-in
  refusal of the provider: U+0000 in any JSON body of the API and of the
  Connect layer, and in the project file; U+0000 in a local sign-in name,
  which then fails as a wrong name; U+0000 in the subject or the email
  address an OpenID Connect, OAuth or SAML provider sends; a SAML
  assertion id over 1024 bytes; a secret name over 1024 bytes. A
  provider's groups and user name are not refused, whatever their length:
  a group is only compared with `group_map`, so a long one matches
  nothing and the others are still mapped, and the user name becomes an
  account name of at most 64 characters, as before. The other names that land in an indexed column were already
  limited to far less. What a database already holds is read and served
  as before. A secret name with U+0000 in the address of the request is
  now `request.invalid`, no longer `settings.invalid`.
- `/.openseat-hub/live` and `/.openseat-hub/ready`, on any host, before
  the Hub routes by host: `live` answers while the process runs, `ready`
  while the database answered the background check (every 10 seconds)
  within `access.max_stale`. No sign-in, no log line, no database statement
  per request, a short fixed text. On a space's host name these two
  addresses are now the Hub's. See `docs/install.md`.

### Stage 4, piece 4.1-D: warnings and safeguards

- A backend is *unprotected* when, for instances or for builds,
  `distinct_identity` is established missing or partial, or
  `fs_isolation` missing (C50). `require` plays no part, and a protection
  still pending makes nothing unprotected (C51). The `process` backend is
  always unprotected. The answer is read from each backend's
  declarations when it is asked, so a probe that finds a protection
  missing on a running Hub counts at once.
- While a backend is unprotected and `[safeguards] allow_unprotected` is
  not set, the Hub refuses with `409` `safeguards.backend_unprotected`:
  setting a secret (one, or several in one change), creating an
  integration or replacing its client secret, each step of connecting an
  account, and every token request at a Hub socket (a viewer's, a
  service's, an owner's, a variant's run's). Nothing is stored or
  released; deleting stays allowed. The message names the backend and
  says why. The rule is the Hub's, not the space's; the message names
  the space's own backend first. A space recorded on a backend that the
  configuration does not name counts as on an unprotected backend, even
  when the Hub's own backends are protected, and its record lists all six
  protections as lacking. A space is
  made `public` only while the safeguards do not apply (a first
  deployment's `[access]` too, since the review).
- A Hub with a `process` backend does not start while its database holds
  a secret, an integration or a connection, or while its configuration
  names a credential file, unless `allow_unprotected` is set. The message
  names each cause, says the data came from a restored or copied
  database or from a time when `allow_unprotected` was on, and gives the
  two ways out. A `systemd` backend never refuses the start: until its
  probe has run, it withholds nothing.
- The testing line: every deployment's plan phase begins with the
  backend's testing line and then a line for each protection it lacks;
  the deployment's `warnings` are the same lines. The `process` backend
  no longer writes its own line when it prepares an environment. Every
  page, the sign-in and consent pages among them, adds "This is a test
  installation; do not enter real credentials." when a backend declares
  `testing_only`, and never because of a warning alone (C38).
- What is recorded: after each establishment the Hub records what each
  backend established (`protection_checks`), sets the gauge
  `openseat.backend.unprotected` (attribute `backend`: the count of
  protections lacked, 6 for `process`), and writes the event
  `backend.unprotected` at each start for each unprotected backend, and
  when a probe newly finds one (with an error in the log).
- The start log has a line for each unprotected backend; with
  `allow_unprotected` set the configuration's warnings say that every
  publisher gets every external token. `openseat-hub check` has a
  `safeguards:` section: each backend, unprotected, pending or not, when
  its protections were last established, and the start refusal as a
  problem. `GET /admin/status` fills `backends`; the space's record fills
  `unprotected`; the owner's approval fills `backend_unprotected`.
- The CLI: `openseat admin status` lists each backend; `openseat status
  <space>` shows what the space's backend lacks and the newest
  deployment's warnings; `openseat deploy` prints the deployment's
  warnings; `openseat integrations approve` says the backend is
  unprotected for a space on no backend yet too.
- Tests: `crates/openseat-hub/tests/safeguards.rs` and
  `crates/openseat-hub/tests/upgrade_safeguards.rs` (a database at
  migration 16), with helpers in `tests/common/safeguards_hub.rs`.
  `tests/common` writes `allow_unprotected = true` for a `process` Hub
  (C64); a test asks for the safeguards with `Hub::with_safeguards`. The
  test files that write their own `process` configuration and use
  secrets, integrations or credential files set it too.
- Changed tests: `openseat-exec`'s `env_build.rs` now asserts that a
  build writes no testing line; `e2e_fastapi.rs` makes the space public
  with `allow_unprotected` set (the refusal is in `safeguards.rs`).

#### Not in this piece

- A fixture on `process` that reads another space's secret file, as a
  documented limitation (left to this piece by 4.2-A): it needs content
  run end to end, which this piece did not add.
- `openseat admin backends` and the backend's line of `openseat status`:
  piece 4.1-C. `admin backends` can reuse `api::admin::backend_infos`.
- A SAML key among the credential files: the configuration has no SAML
  key to name.

### Stage 4, piece 4.3-C: the libpod client

The client of the container runtime's API and the body that makes a
container (C72, C93). No backend uses them yet; the `podman` kind is a
later piece.

- `openseat_exec::podman::api`: a client of libpod's HTTP API under
  `/v4.0.0/libpod`, over the runtime's Unix socket, with a fresh
  HTTP/1.1 connection for every call. It knows fifteen calls, listed in
  `CALLS`, and no other path. An argument that goes into a path or a
  query is percent-encoded as one segment or value, so it cannot reach
  another path. The real connector, `socket_connector`, connects through
  `connect::connect`: the socket is opened without following a link, and
  its owner and its listener are checked (C74).
- Every call has a time limit: `api_timeout`, 30 s for create, a stop's
  grace plus `api_timeout`, and the caller's limit for a wait. The limit
  covers connecting, sending and reading the whole answer.
- An answer longer than 4 MiB is refused. One that says so is refused
  before its body is read; one that does not is refused after 4 MiB.
- Each call accepts the statuses libpod 4.9 documents for it. A
  documented refusal is `ApiError::Status`; any other status, an answer
  that is not JSON, one cut short and an id that is not an id are
  `ApiError::Decode`. An argument the client cannot place, and a refused
  container plan, are `ApiError::Argument`, and nothing is sent. Every
  error names the call. An error holds at most 300 characters of
  libpod's own message, escaped, and never the rest of an answer.
- A refused create names the image.
- Values that the runtime's checks and liveness read (`rootless`,
  `selinuxEnabled`, a container's status, its process ids and exit code)
  are `None` when missing, never a default that looks safe.
- `openseat_exec::podman::spec`: `ContainerPlan`, `create_body` and
  `FIELDS`. The body sets every field of §3's table for every role, and
  `FIELDS` lists them; a body holds exactly those. `userns` and
  `idmappings` are left out, as the table says. A plan is checked first:
  the name, the image id (64 hexadecimal digits, never a name), clean
  absolute paths, labels under `openseat.`, no mount on or over the shim,
  `/tmp`, `/proc`, `/sys` or `/dev`, the user and the capabilities of the
  role, and no network for builds, maintenance and the self-test. Values
  are placed as JSON values; none is formatted into JSON or into an
  option string.
- The fixtures in `crates/openseat-exec/tests/fixtures/podman/4.9.3`
  are written from Podman's documentation, not recorded: no Podman could
  be run where the piece was built. `manifest.json` and the test's
  `RECORDED` list say which are recorded, today none.
  `tests/research/record-podman-fixtures.sh` records them on a runner,
  and `--extract` takes them from the job's log. `tests/research/run.sh`
  runs it while it is needed.
- `create-instance.json` is the reference body of
  `tests/research/fixtures/podman-create.json` as an instance has it. A
  test lists each difference with its reason: an instance's command,
  `LANG`, the Hub's `openseat.` labels, working directory and mounts; the
  fields the reference left at the default (`cap_add`, `network_options`,
  `dns_server`, `portmappings`, `expose`, `resource_limits`); and
  `annotations`, which §3's table does not list.
- For later pieces: `podman::api::{Client, Connector, socket_connector,
  Call, CALLS, ApiError, CREATE_TIMEOUT, MAX_BODY}`, the answer types, and
  `podman::spec::{ContainerPlan, Role, Mount, ImageEnv, Limits, Net,
  create_body, check, FIELDS, SHIM_PATH, SECCOMP_PATH, PASTA_OPTIONS,
  MAINT_CAPABILITIES}`.

### Stage 4, piece 4.3-C: the answers are recorded

- The sixteen answers in `crates/openseat-exec/tests/fixtures/podman/4.9.3`
  are now recorded from Podman 4.9.3 on x86_64 by
  `tests/research/record-podman-fixtures.sh`, on a hosted runner. None is
  written from the documentation any more; the manifest and the test's
  `RECORDED` list say so.
- What the recording showed: Podman accepts the whole create body, with
  every field the client sets, and answers `201`. A create that names an
  absent image answers `404` with "image not known". `kill` takes the
  signal as a number. The client reads every recorded answer as it is.
- Podman sends `info` and `inspect` in chunks. The stand-in server of the
  tests now sends an answer in chunks when its fixture says it was
  chunked; before, it sent the header of a chunked answer with a body
  that was not.

### Stage 4, piece 4.3-B: the shim

- New crate `openseat-shim`: a library and the program `shim`, installed
  as `/usr/lib/openseat/shim` (0755, root) and built static for musl with
  the profile `shim` (`panic = "abort"`, LTO, `opt-level = "s"`). It
  depends on `rustix` alone; `cargo xtask check-deps` now also requires
  that (`SOLE_DEPENDENCIES`). See [platforms.md](docs/platforms.md#the-shim).
- The library: `walk` (checks a tree through open directories, never
  following a link; refuses links leading in, mount points, devices,
  pipes, sockets, set-id files, hard links, control characters in names,
  entries that change while read, and trees beyond `Limits`, naming the
  entry; `make_read_only`, `give_to`, `is_empty`, `remove`), `archive`
  (`pack`/`unpack`/`unpack_as` of a POSIX ustar subset: directories,
  regular files, symbolic links; everything else refused, nothing written
  outside the tree), `envfile` (the variables file the shim reads and
  removes before the workload starts), `exit` (the exit record and
  `read_claims`, which refuses a link, a pipe without blocking, a file of
  another owner and one larger than 4 KiB) and `relay` (C107).
- The relay of builds moved from the helper into `openseat_shim::relay`,
  unchanged but for a seam: `trait Checks { program, before, after }`.
  The helper's `relay::run` passes `HelperChecks`, which makes the check
  of the user it made before; its protocol, messages and tests are as
  they were (`the_relay_says_what_the_helper_protocol_says` checks that
  the constants stayed the same).
- `shim exec` and `shim relay` (C80, C94, C95): variables only from the
  file, which is gone before the command starts; umask 0007; the command
  in a process group of its own, standard output and error to the log;
  `--deadline` sends `TERM` to the group and `KILL` 5 s later; the rest
  of the group is ended and reaped; the record (`status`, `signal`,
  `oom_kills`, `deadline`) is written to a fresh file and renamed into
  place; the shim ends with the command's status, or 128 + its signal.
  `shim maint` does the file work of maintenance containers, `shim probe`
  the attempts of the protection probes, `shim selftest` prints what an
  image is.
- Not done: signals sent to the shim are not passed on to the command;
  that needs `unsafe` or a dependency other than `rustix` (platforms.md
  says so). Inherited file descriptors that are not close-on-exec are not
  closed, for the same reason.
- `scripts/build-release.sh` builds the shim for
  `x86_64-unknown-linux-musl` and refuses one with a program interpreter
  or a shared library, or whose `shim selftest` does not run;
  `scripts/verify-release.sh` checks the shim in a package. CI builds it
  static for both architectures and runs its tests as root.

### Stage 4, piece 4.1-C: changed after its review

- The first start after the upgrade to stage 4 does its work in one step
  of the store: the check that the default is not `closed`, the
  assignment of the rows of before the upgrade, the event
  `backend.assigned`, and the recording of the configured backends. A
  first start that fails, or that is stopped part-way, keeps none of it,
  and the next start does it again. Before, the backends were recorded
  first: a start that failed after that never assigned the rows, and
  `openseat-hub backend assign` refused because the backends were
  recorded.
- What waits for a backend is judged on the rows themselves: spaces with a
  deployment, versions and environments that have no backend. Versions
  and environments are assigned at the first start also when no space
  waits (the shared environment of a deleted space, for example), and
  also when the default is of another kind than the earlier stages ran
  on; only spaces make such a default refuse the start.
- `openseat-hub backend assign` works until a start has recorded the
  backends, also after a first start that failed. It writes the event
  `backend.assigned` in the same step, and assigns versions and
  environments too.
- A stop and an open of the same backend no longer overlap: each change
  of a backend's state holds a lock of its own backend, from reading the
  state of before to the end of the stop or of the placing of the spaces.
  It is not the gate that starts take: starts do not wait for it. The stop lists the instances to stop only while the backend
  is still stopped, so it never stops instances of a later open.
- After the state is written, a stop or an open goes on past a space that
  fails, and reports the failures at the end, with the code of the first
  and a note to give the same command again. Before, the first failure
  ended the change.
- Deleting a space that was deployed before the upgrade and has no
  backend yet is refused with `backend.missing` (503), which names
  `openseat-hub backend assign`. Before, it was refused with
  `instance.lost`.
- The documentation says that the name of a space's backend is shown to
  everyone who may see the space.
- Store: `BackendRepo::record_backends_at_start` (the first start's step,
  answering with `AtStart`) and `BackendRepo::assign_before_first_start`
  (the step of `openseat-hub backend assign`), with the model types
  `BackendsAtStart` and `AtStart`. The PostgreSQL store does not have them
  yet. The SQLite pins are taken again for `src/sqlite/backends.rs`.
- Tests: in `crates/openseat-hub/tests/upgrade_backends.rs`, a first start
  that fails at each of its steps, a first start cut off while it writes
  the event, versions and environments assigned when no space waits, and
  a job with a schedule and a published output kept across the upgrade;
  the upgraded database keeps each service's spec hash, each version's
  plan and settings, and the owner's approval, which moves onto the
  space's backend. In `crates/openseat-deploy/tests/backends.rs`, a stop
  and an open that overlap, in both orders.
- Changed test: `crates/openseat-deploy/tests/backends.rs` now expects
  `backend.missing` and the name of `openseat-hub backend assign` for the
  deletion of a space on no backend.

#### Not in this piece

- A start that the build of a space holds up on a stopped backend
  (finding C3 of the review): another piece changes the set of backends.
- What hosted CI still has to show: a Hub start with one `systemd` entry
  named `main`, an owner integration's token released through the Hub
  socket after the upgrade, and the lines of `openseat-hub check` on a
  `systemd` host.

### Stage 4, piece 4.3-B: signals and descriptors

This replaces the "Not done" item of the section above: both are done.

- The shim passes signals on (C82). In `exec`, `relay` and `selftest` it
  blocks `TERM`, `INT`, `HUP`, `QUIT`, `USR1` and `USR2` first thing, in
  every thread; one thread waits for them and sends each to the command's
  process group. This works when the shim is the first process of a
  container, where a signal without a handler is dropped. A signal that
  comes before the command starts stays pending and is passed on once it
  has started. Each signal is passed on as it comes; a second `TERM` is a
  second `TERM`, and the shim never turns a signal into `KILL`. The
  deadline keeps its own `TERM` and, 5 s later, `KILL`. Once the
  command's first process has ended (and before it is reaped, so that its
  group id cannot be another's), nothing is passed on any more.
- The command starts with no signal blocked. The standard library does
  not empty the signal mask of a process it starts, so the shim starts the
  command through its internal mode `shim start -- <command...>`, which
  empties the mask and then becomes the command by `exec` (same process,
  same group). A command that cannot be run still ends with 127 or 126.
- Every mode first closes the descriptors above 2 it inherited, by the
  numbers in `/proc/self/fd`. The command gets only standard input,
  output and error.
- The shim now depends on `nix` 0.32 too, with the feature `signal` only
  and without default features; `cargo xtask check-deps` checks the
  features (`SOLE_DEPENDENCIES` names, per crate, the dependencies and
  their allowed features). The workspace's `nix` entry has no features
  any more: `openseat-pam` names `user` itself, so that neither crate gets
  the other's features in a build of that crate alone.
- Tests (`crates/openseat-shim/tests/exec.rs`):
  `term_reaches_the_whole_group` (no longer ignored),
  `a_term_to_the_shim_ends_the_command_and_the_record_says_so`,
  `a_command_that_ignores_term_is_ended_by_the_deadline_as_before`,
  `a_signal_that_comes_before_the_command_starts_is_not_lost`,
  `signals_after_the_command_ended_do_nothing_wrong`,
  `the_command_starts_with_no_signal_blocked` (for `exec`, `relay` and
  `selftest`), `the_command_gets_no_descriptor_the_shim_inherited` and,
  as root, `as_the_first_process_of_a_pid_namespace_term_reaches_the_command`.
  `OPENSEAT_TEST_SHIM` runs these tests against another build of the
  shim, such as the static one.
- The static shim grew by about 32 KB (4 %) on both architectures.

### Stage 4, piece 4.1-B: changed after the review of its fixes

- A change of a backend's state no longer waits for a build. `prepare`
  and `resolve` hold the backend's gate only to check its state and to
  register the build, not while they build; the earlier fix held it for
  the whole build, so `admin backends stop` waited for the longest build,
  and every start on that backend queued behind the waiting stop (C3 of
  the review). Now `change_state` writes the state and, when it is
  `stopped`, cancels the builds under way on that backend on this node
  (`Backends::cancel_builds`). A cancelled build ends as refused with
  `backend.stopped`: the deployment fails in its Restore phase and its
  environment is not recorded as ready; a resolution's files are
  discarded. A build reads the state again when it ends, for a stop
  written meanwhile by another node: what it built is removed (unless the
  environment existed before) and it answers `backend.stopped`. A build
  on a backend that is only closed goes on (C59). Starts still hold the
  gate for their short check and start.
- `Backends::hub_socket_dir` is refused on a stopped backend, as a
  start is. The Hub does not call it: a unit gets its directory inside
  its start, from the wrapper of its backend.
- A run found running at a start of the Hub on a stopped backend is
  cancelled, as the stop would have cancelled it (the Hub was down at the
  stop, or the stop's cancel failed), as instances of that backend are
  stopped at adoption. `ResumeReport::stopped` lists them.
- `cargo xtask check-kinds` reads a rename or a `type` alias of
  `BackendKind` across line breaks, refuses an `impl … for BackendKind`
  outside the kinds' code, and lists `.ran_earlier_stages(` as a method
  that tells kinds apart. Its one use, in the assignment of piece 4.1-C
  (C60), is a named exception; the lint's messages give each exception's
  reason.

### Stage 4, piece 4.3-C: the review round

Fixes of the security review of the libpod client and the create body.

- Mounts (`spec::check`) follow §3's mount table and C91. A target must
  equal its source. A source must be a place the table names, under
  `spec::DATA_ROOT` (`/var/lib/openseat-podman`) or `spec::RUN_ROOT`
  (`/run/openseat-ctr`): `data/bundles/<space>/<bundle>`,
  `data/envs/<key>`, `data/spaces/<space>`, `data/runs/<run>/work` and
  `output`, `logs/<name>.log`, `transfer/<op>`, `i/<id>`, `h/<id>`,
  `b/<build>` (`spec::place_of`). Anything else is refused: the API
  socket's directory, Podman's storage, the runtime user's home, `/`, the
  Hub's own trees. A bundle is read-only, an environment read-only but
  for its build, a transfer directory and any deeper tree under `data`
  are for maintenance only; maintenance mounts one tree or runtime
  directory, at most one transfer directory and one log, and never a
  socket's directory. No target lies on, over or under another, the
  shim, `/tmp`, `/proc`, `/sys` or `/dev`. The two roots are constants
  until piece 4.3-E's layout supplies them.
- A create answered with any warning is refused: the client deletes the
  container it just made and returns the new `ApiError::Warning`, which
  names the warning (cut, escaped) and whether the delete worked.
- Total sizes, counted as Go's JSON writes them: the command at most
  8 KiB, the labels 4 KiB, `PATH` and `LANG` 4 KiB, the mounts' paths
  8 KiB, the whole body 32 KiB. The per-argument limits are gone. One
  container is then at most 18 KiB of `list`'s answer, and `list` alone
  may read 32 MiB (`api::MAX_LIST_BODY`): 1,820 containers.
- The body pins what `containers.conf` could otherwise decide, at the
  values the recorded inspect shows: `privileged` false, `oci_runtime`
  `crun`, `userns` `host` (the rootless user's own mapping), `pidns`,
  `utsns` and `cgroupns` `private`, `ipcns` `shareable`, `cgroups_mode`
  `enabled`, `devices` empty, `shm_size` 65,536,000, `dns_search` `["."]`
  (no search domain of the host's), `hostadd` empty and `restart_policy`
  `no`. `FIELDS`, the reference fixture and its diff test list them.
  The recorded answers of `create.json` and `create-absent-image.json`
  were for the earlier body, so both are marked "documentation" until the
  recorder runs again.
- The client: a delete report whose `Err` is anything but absent or
  `null` (`{}` and `""` included), or that names another container, is a
  refusal. `list` refuses an empty value, a key outside the Hub's label
  grammar, and `=`, `*`, `?`, `[`, `]` and `\` in the value. `stop` cuts
  its grace to one day (`api::MAX_STOP_GRACE`) and cannot overflow.
  `inspect` refuses an answer about another container than the full id or
  name asked for. `wait` refuses a result outside 0 to 255. `ExitCode` is
  `None` unless the container has exited. A malformed answer is
  `Decode`; `Unavailable` is only a socket that cannot be connected to.
- The recorder also makes, starts, inspects and removes one container
  with the network allowed (`create-network.json`,
  `inspect-network.json`, "documentation" until it runs; the inspect
  keeps pasta's command line from the host's process list). It prints
  each container's `/etc/resolv.conf`, `/etc/hosts` and the resolver used
  for a name, in the log only. `--extract` takes only the fixtures' own
  names, each a plain file, and refuses the whole block otherwise.
- Tests: the stand-in server fails a test when bytes follow the one
  request it expects, or when a request is sent in chunks. The test of
  "no other path" says what it shows: the request functions are private,
  and its scan, now also of the one `Call` each public call names, is a
  second line.

### Stage 4, piece 4.1-D: changed after its review

- A first deployment whose project file says `[access] visibility =
  "public"` is refused in its plan phase with
  `isolation.protection_missing` while the safeguards apply, as `PUT
  /access` and space creation are, before anything is built. It was
  made public at activation without a check. The deployer asks the Hub
  through a check set when the Hub is built (`Deployer::set_public_check`);
  every way a first deployment comes (an upload, a followed push, a
  foreign bundle through the Connect extension) passes the plan. A
  rollback and a rebuild apply no `[access]`.
- What a probe decided stays decided until a probe decides it again. A
  probe that fails, or leaves a protection pending, changes nothing the
  safeguards, the gauge, `check` and `admin status` read, and is not
  recorded. At start each backend begins from its last recorded check,
  when its kind is the same, so a restart while the helper is down keeps
  a protection found missing; one no probe ever decided is still pending
  and refuses nothing (C51). Stage 3d recorded no check, so an upgrade
  starts with nothing decided (C48 unchanged). Deployments still read the
  backend's own declarations: a required protection left pending refuses
  them as before.
- The Hub probes again while `distinct_identity` or `fs_isolation` is
  undecided, whatever `require` says.
- When a backend is found unprotected, and at each start while it is,
  the log, the event `backend.unprotected` (`detail.held`), `openseat-hub
  check` and the warnings of `admin status` say how many spaces hold
  secrets, by name, and how many integrations and users' connections the
  Hub holds, and that they must be treated as readable by any content
  there and replaced. Counts and names only. What is started does not
  change: stored secrets are still given to instances and runs.
- The error logged when a probe finds a backend unprotected says what
  `allow_unprotected` changes.
- A backend the configuration does not name is unprotected in the
  owner's approval and in `admin backends` too, as in the space's record
  and the refusals.
- `admin status` keeps its backends when the database cannot be read:
  only what the store says (state, spaces, instances, when the
  protections were recorded, backends no longer configured) is left
  out; the state is `unknown` then.
- The gauge `openseat.backend.unprotected` keeps the last decided count
  while protections are pending; 0 means none was ever found missing or
  partial.
- `openseat-hub check` warns when a `process` Hub's configuration file
  can be changed or replaced by the Hub's user, as which content runs.
- A first deployment that ended before its backend was chosen shows no
  `warnings`, instead of the default backend's.
- The start refusal names the spaces that hold secrets and the commands
  that delete them (`openseat secrets unset NAME --space SPACE --force`,
  which opens no other secret and tries no instance, and `openseat admin
  integrations delete NAME --yes`); a test shows them work on a database
  copied without its keys.
- Tests: in `safeguards.rs`, a first deployment refused `public`, a
  protection kept while probes fail and across a restart, a backend never
  decided, a protection probed again whatever `require` says, the status
  without a database, the token refused at the second check, the way out,
  and no warnings before a backend is chosen; in `openseat-deploy`, the
  same refusal for an upload, a followed push and a foreign bundle;
  `e2e_fastapi.rs` has the public refusal through the client again, on a
  Hub with its safeguards in force. The fake backend can fail its probe
  (`set_establish_error`) and change its declarations after a number of
  reads (`flip_after_reads`).

### Stage 4, piece 4.1-E: the frame of a move, on fakes

A space can be moved to another backend with `openseat admin rebuild
<space> --to-backend <backend>` (C57, C78). No kind of this release
supports moves: the Hub refuses the request with `400` `request.invalid`
("moves need a kind that supports them") unless both backends implement
the three operations of a move. Only the `test` kind does. What is built
is the frame that a real move will use.

- A move is a rebuild with `to_backend`. Each space's turn is a deployment
  of its active version, with its settings kept, on the target. The
  administrator starts it, so it approves nothing for the owner (C56).
- The checks come before anything stops, when the move is asked for and
  again at the space's turn: the space is on a configured backend that is
  not stopped; the target is another backend, configured, open and not
  stopped, and admits the space's owner; both backends move spaces; and
  the target has every protection the source has, for instances and for
  builds, unless `allow_weaker` (`409` `backend.weaker`, with the lost
  protections in its detail). With `all`, the spaces on the target
  already are left out.
- The environment is built on the target while the space still serves.
  Then the deployment takes the space's gate and keeps it to the end of
  the move. Each phase is stored in the rebuild's row before it begins:
  `stopping` (the dispatcher holds the space, its instances drain, its
  queued and running runs are cancelled), `draining` (the old instances
  and runs end; only then is the source asked whether the data directory
  is empty), `handed_over`, `taken`, and `deploying`. An empty directory
  is not handed over: the target prepares an empty one.
- `Dispatcher::hold(space)` keeps every instance of the space from
  starting, on either backend, except those of the version the move
  allows with `Hold::allow`. Requests wait meanwhile; a page request gets
  the starting page.
- The activation and the change of `spaces.backend` are one step of the
  store (`BackendRepo::update_space_moved`). For a script or a document
  they are two steps (`activate_job_version`, then `set_space_backend`); a
  Hub stopped in between finishes the second at its next start.
- A move that fails is undone by its phase: before `handed_over` the space
  starts again on its source; from `handed_over` on, the data goes back
  first. A Hub stopped during a move does the same at its next start,
  unless the space's record names the target, which finishes the move.
  The spaces of such moves are left out of `wanted_specs`
  (`StartupSpecs::moving`). If the data cannot be given back, the space
  stays held with its phase stored; the task that drives rebuilds tries
  again, and a look at the rebuild wakes it. Such an error does not fail
  the Hub's start.
- A cancel of the rebuild lets the move under way end as it would have;
  the store lets a `deploying` row of an ended rebuild change its phase. A
  cancel of the move's deployment undoes the move.
- `space.moved` is written with `from`, `to`, `handed_over`, the
  deployment and the rebuild, by the administrator.
- Runs: no run of a moving space starts except the move's own render. A
  run starts on its version's backend. A run whose version is on another
  backend than the space's record fails with `backend.mismatch`: a run
  queued for the old version during a move waits, and then fails. A
  firing therefore waits, as during a deployment, but runs only if it
  was queued after the move.
- The CLI has `--to-backend` and `--allow-weaker`, prints a notice before
  a space stops, and prints each phase of a move.
- The `test` fake keeps a space's files, and two fakes share the neutral
  form of a handed-over space (`FakeBackend::share_moving_with`). A move
  operation can fail (`set_move_error_of`) or wait
  (`pause_move_operation`, `waits_in`).
- `Backends::moves(name)` answers false only when the kind answers
  `Unsupported`.
- Changed tests: `exec/tests/set.rs` now writes a file before the
  hand-over, because a hand-over of nothing fails. In
  `deploy/tests/rebuild.rs`, a request with `to_backend` is no longer
  refused as such: a move to the space's own backend is
  `request.invalid`, and one to a backend the Hub does not have is
  `backend.unknown`.

### Stage 4, piece 4.0-C: changed after the review of its fixes

- The driver of a rebuild counts failures of the store in a row. Any pass
  that made progress (the end of a space stored, a rebuild settled)
  starts the count again; before, only a rebuild that ran to its end did,
  so five short failures spread over a long rebuild ended it. The pauses
  of 1, 5, 15 and 60 seconds stay for failures in a row.
- The id of a deployment that a rebuild started is kept in memory until
  the end of its space is stored. When the write of the id and the write
  of the end both failed, the next pass records the deployment's outcome;
  before, the space was `failed` with "nothing was activated" though the
  deployment had succeeded. A Hub started meanwhile finds the deployment
  in the store: the newest one of the space with the trigger `rebuild`,
  made after the rebuild began.
- An environment whose record names another platform is no longer
  removed before it is built again in its place. It is moved aside, to
  `envs/.replaced-<key>` beside it, while the new one is built (an
  environment holds its own path, so it cannot be built elsewhere and
  moved). It is removed once the new one is finished, and put back when
  the build fails or is cancelled. A crash in between is healed by the
  next build of the key. While it waits beside it, its record still says
  `platform_changed`, so a Hub started meanwhile does not take a
  half-built directory for a new environment.
- Such a build in place is refused (`deploy.cancelled`) while an instance
  or a running run on this node uses the environment. On `process` they
  use its directory as it is. Under `systemd` an instance keeps the
  earlier tree bound into its unit, but the Hub cannot tell when it ends,
  and the spaces sharing the environment could not start until the new
  one is finished. Only a record changed while the Hub ran leaves them
  running, since a Hub that starts does not start such spaces. The
  message names the spaces and says what to do: restart the Hub, or
  cancel their runs, then deploy again.
- Tests: `separate_short_failures_of_the_store_do_not_end_a_long_rebuild`,
  `a_deployment_whose_writes_failed_is_recorded_with_its_outcome` and
  `an_environment_still_in_use_is_not_built_again_in_its_place`
  (`crates/openseat-deploy/tests/rebuild.rs`);
  `a_build_in_place_that_fails_or_is_cancelled_leaves_the_earlier_environment`
  (`crates/openseat-exec/tests/env_build.rs`). The real rebuild in
  `e2e_process.rs` is first refused while the space serves, then goes
  through once its instance is stopped, as a start of the Hub stops it.

### Stage 4, piece 4.3-B: changed after its review

The security review of the shim found two high, three medium and several
low findings. All are fixed; `docs/platforms.md` ("The shim") says what
holds where.

- A command that left its process group escaped the deadline (high). At
  the deadline, and when the command's first process ends, the shim now
  ends every process it can reach: as pid 1 every other process of the
  container (`kill(-1)`), reaped until none is left; anywhere else the
  group, its first process and every descendant found in `/proc`, as the
  reaper of its descendants. Signals passed on as pid 1 reach every
  process too. New module `src/sweep.rs`.
- The command could trace the shim and read its memory (high). The shim
  makes itself not dumpable in `exec`, `relay`, `selftest` and `probe`
  before any child exists.
- The command could forge the exit record (medium). The record is
  written after the sweep, to a new file with a random name from the
  kernel (`O_CREAT | O_EXCL | O_NOFOLLOW`; a taken name is replaced by
  another random one), then renamed over `exit`. Not as pid 1, a process
  that escaped can still overwrite it afterwards (documented).
- `selftest` could wait without end for a program's leftovers (medium).
  Its 10 s limit is absolute; at the limit everything the program started
  is killed and the result is `"ran":false,"error":"did not answer within
  10 s"`.
- `probe write` could be answered by the image (medium). It now makes its
  own file with a random name (`O_CREAT | O_EXCL | O_NOFOLLOW`) in the
  directory and removes it: `probe write <dir>...`. Every failure gives
  `errno` and `errno_name`; `open` gives `kind`; `ids` gives `dir_errno`.
- Low findings: links are given to their owner through a descriptor on
  the link; the environment file is removed on every path; an early
  failure writes a record with `status=126` and `failed=log|env|relay|start`;
  `check` and `remove` refuse mount points (also bind mounts on the same
  file system); `unpack` refuses a directory that is not empty; finished
  and given trees lose their ACLs, and a `user.` or `trusted.` extended
  attribute is refused; without `/proc`, descriptors are closed up to the
  hard limit; the rule for the shim's `nix` names `process`, which
  `signal` brought in anyway. An OOM kill of the shim leaves no record
  (documented: "lost" under C97).
- Changed test: the maintenance test in `tests/exec.rs` unpacked a second
  time into the same directory; that is now refused ("is not empty"), and
  the test expects the refusal. The probe test uses `write` on a
  directory.
- New tests, each the attack of the review:
  `a_command_that_leaves_its_group_is_still_ended_at_the_deadline`,
  `a_process_that_left_the_group_is_ended_when_the_command_ends`,
  `the_command_cannot_trace_the_shim_or_read_its_memory`,
  `a_record_the_command_forged_is_replaced`,
  `selftest_does_not_wait_past_its_limit_for_what_a_program_left_behind`,
  `probe_write_says_what_the_kernel_answered` in `tests/exec.rs` (the
  first, third, fourth and fifth also as pid 1 of a new pid namespace, as
  root; with `OPENSEAT_TEST_AS_ROOT` set they fail rather than skip
  where that cannot be made);
  `a_finished_or_given_tree_loses_its_acls_and_a_user_attribute_is_refused`,
  `mount_points_are_refused_by_check_and_by_remove` and
  `an_archive_is_unpacked_only_into_an_empty_directory` in
  `tests/hostile.rs`.
- The static shim is now 867,528 bytes (x86_64) and 871,728 (aarch64),
  about 8 % more than before.

### Stage 4, piece 4.3-E: the host set-up

The scripts that prepare a host for the `podman` backend, its constants,
and its system-call filter (C70, C88, C89, C92, C98, C101, C105). No
container is started yet, and a `podman` entry is still refused.

- `openseat_types::podman`: the kind's constants (the socket, the runtime
  user and group, the two trees `/var/lib/openseat-podman` and
  `/run/openseat-ctr`, the set-up's file and version, the shim's and the
  filter's paths, the default id ranges, the subordinate range, the keep
  tag's prefix, the tested Podman version), `Trees`, and `TREE_MODES`:
  the nine directories the set-up makes, with owner, group and mode.
  `paths.rs` and `Layout` are unchanged.
- `openseat-hub containers setup --print` prints the set-up as a bash
  script for root: the user `openseat-runtime` in its own group, 65,536
  subordinate ids, the drop-ins for its manager (`Delegate=`, and the
  address rules of C92 for the host's addresses of the moment), lingering
  with a check of the controllers and of swap accounting, the kind's
  `tmpfiles.d` file, the user manager's environment cleared of another
  user's variables, the one `containers.conf` Podman reads
  (`/etc/openseat/podman-containers.conf`, root's, with
  `base_hosts_file = "none"`) and a drop-in for the runtime user's
  `podman.service` that sets `CONTAINERS_CONF` to it, with a check of
  both (C113), the socket of Podman's API, and the set-up's version. `--undo` prints the undo; `--network-rules` prints the
  address rules alone. `containers recover --print` prints C98's command
  exactly. Without `--print` each command refuses: the Hub never changes
  the host.
- Each script stops at the first step that fails and can be run again.
  Every value it takes is checked first (a user name, the socket's path,
  the helper's range, a version) and written once, in quotes, at its top.
  The subordinate range is the lowest free one at 1,000,000 plus a
  multiple of 65,536; a range of the user's of another size, or one that
  overlaps another user's, the helper's ids or an id of the user
  database, is refused (C105).
- `packaging/seccomp.json`, installed as `/usr/lib/openseat/seccomp.json`
  (root's, 0644): Podman 4.9's filter with user namespaces refused (C101).
  `scripts/seccomp.sh` makes it from the pinned Ubuntu 24.04 package
  `golang-github-containers-common` 0.57.4+ds1-2ubuntu0.2; the `lint` job
  checks the file is what it makes. `build-release.sh` installs it and
  `verify-release.sh` checks it.
- `scripts/host-tests.sh` applies the package's `tmpfiles.d` file as
  `postinst` does and fails, naming the path, when a path of the package
  or of the helper has another owner or mode than before this piece, or
  when the package's files name anything of the `podman` kind (C88).
- `tests/research/podman-step0b.sh` builds the Hub and runs its printed
  set-up (twice), undo (twice), address rules and recovery in place of
  its own lines. It also checks that the host's Podman filter is the
  pinned one.
- New: `docs/podman.md`. `install.md`, `upgrade.md`, `cli.md` and
  `packaging/README.md` say that the set-up is a separate, optional step.
- Not done here: the configuration of the kind (`[backends.podman]`,
  piece 4.3-D; until then the scripts use the defaults), the client's
  use of these constants in place of its own (4.3-F), and every check
  the Hub makes of the set-up (4.3-F).

### Stage 5, piece 5.1-B2: the second half of the Postgres store

- `PgStore` now implements every method of `Store`: spaces, addresses,
  deployments and versions, runs and outputs, schedules, mail, variants,
  foreign bundles, integrations and connections, the Hub socket's rows,
  backends and rebuilds. No method answers "not in this build" any more.
  The Hub does not use the Postgres store yet (piece 5.1-C2).
- Each write method takes the guard that `postgres::kinds` names for it,
  as the first statement of its transaction, and runs in the retry
  wrapper. The rules of the SQLite store are kept: a deployment waits
  for the space and is refused while another runs or while the space
  follows a branch; a deleted space keeps the rows of rebuilds, and a
  running rebuild skips the space with "the space was deleted"; a
  backend's state cannot be set to `missing` or `unknown`.
- Tests: `tests/postgres_conformance.rs` runs every case of the
  conformance suite on Postgres; the list `LEFT_OUT` is gone. The kinds
  test calls every write method of the store, and fails for one the
  table leaves out. Thirteen more races, for the guards of this half
  where a second writer can show the anomaly. A test asks the server to
  prepare every statement of `src/postgres`, with no type given for its
  parameters.
- `record_backends_at_start` and `assign_before_first_start` on Postgres
  take an advisory key first, so that of two Hubs that start at once, or
  a start and `openseat-hub backend assign`, exactly one gives the spaces
  of before the upgrade to the default backend; a race test shows the
  second finds the assignment made.
- `prune_runs` locks the runs it deletes after it lists them, and lists
  them again among the locked ones, so that an output made in between
  keeps its run.
- Fixed after the review of piece 5.1-B1:
  - The deletes of sessions delete only the sessions their guard locked,
    and `delete_user` locks the user's sessions right after the user. A
    content session made at the same moment no longer makes the delete
    fail with `InUse`.
  - A sign-in counter deleted between its placing and its lock runs the
    transaction again, instead of answering `storage.database_unavailable`.
  - A race test learns that a writer waits from the server
    (`pg_stat_activity`), not from a 300 ms clock.
  - The connection of the `hub` lease gets the `search_path` check that
    every pooled connection gets.
  - The start checks run under the client's time limit. A store that
    opens waits up to 10 minutes for another to finish a migration, and
    a migration may run for an hour; if the lock is not granted, the
    message names the server process that holds it.
  - `pool_size` counts the lease's connection: of 16, 12 for requests,
    3 for background work and 1 for the lease.
  - The trigger test deletes a connect token through a search path that
    names another schema first; the test of a certificate for another
    name fails, instead of passing, when `OPENSEAT_REQUIRE_POSTGRES=1`
    and the server's file has no `other_name` or no TLS.
  - The scanner for SQL made at run time reads the whole crate, except
    `ident.rs` and the SQLite code, and knows more ways to pass a text.
  - `SSL_CERT_FILE` and `SSL_CERT_DIR` are not refused: like OpenSSL,
    the system's CAs are read from them when either is set, as
    `PgSettings::ca` says.

### Stage 4, piece 4.3-J: the helper's protocol 4

- The helper speaks protocol 4 (C78, C99). It adds three operations:
  `space_data_empty` (answered with `Reply::Empty { empty }`),
  `hand_over_space` and `take_space` (each answered with a path). These
  three are sent as version 4, and a request of an older version for them
  is refused. Every older operation keeps both `version()` (2, and 3 for
  `start_resolve`) and `introduced_in()` (1, and 3 for `start_resolve`):
  a helper of an earlier release still answers them, and a Hub of
  protocol 1 is still served. `PREVIOUS_PROTOCOL_VERSION` stays 2.
- `Layout::moving(space)` is `<data_dir>/moving/<space>`, the neutral
  form of a space while it moves. `packaging/openseat.tmpfiles` makes
  `/var/lib/openseat/moving`, `openseat:openseat`, 0700;
  `scripts/host-tests.sh` lists it among the package's paths.
- The helper's `hand_over_space` renames `spaces/<space>/data` to
  `moving/<space>` and gives every entry of the space's user to the Hub's
  user, the top last. `take_space` renames the neutral form into an
  absent or empty data directory, gives the top to the space's user first
  (the empty directory's user, or a free id), then every entry. Both
  check the whole tree before they change anything, and both finish or
  confirm an earlier call that was interrupted. All three are refused
  while a unit of the space is activating or active, and are serialised
  per space; a start of a unit of the space, `prepare_space` and
  `remove_space` are refused while one of them works on it.
- The walk is the shim's: `openseat_shim::walk::{give_between, give_one,
  Ids}` are new. Links are changed as links through a descriptor; every
  changed entry is checked with `fstat` on the descriptor that is changed;
  ACLs are removed; a socket, pipe or device, a set-user-id or
  set-group-id bit (on a directory too), a hard link, a mount point, a
  name with a control character, a `user.` or `trusted.` attribute and an
  entry of another owner stop the walk. The helper's
  `files::{give_space_tree, give_top, is_empty, rename_new,
  remove_empty_dir}` wrap it.
- The `systemd` kind implements `space_data_empty`, `hand_over_space` and
  `take_space` through the helper, with a time limit of 30 minutes each
  (`helper_client::MOVE_TIMEOUT`). A helper of an earlier release makes
  the kind one that does not move spaces: its error counts as
  `Unsupported` and says to upgrade `openseat-helper`
  (`error::unsupported_here`). `kind_version()` is now "helper protocol
  4". Real moves stay refused until piece 4.3-K: no other kind moves, and
  a Hub has at most one `systemd` backend.
- The conformance suite's `run_all` runs a round trip with data on a kind
  that moves (`lifecycle::moves_data_unchanged`): modes 0600 and 0755, a
  link leading out, an empty directory and a nested file are taken and
  handed over again unchanged. On `systemd` it runs in the host job.
- `docs/security-review.md` has the root review of the three operations;
  `troubleshooting.md` and `upgrade.md` say what an older helper means.

### Stage 4, piece 4.3-C: changed after its second review

Fixes of the second review of the libpod client and the create body
(C113).

- Image labels (C113(4)): `api::check_image` refuses an image whose
  labels (`Labels` and `Config.Labels` together, a key counted once with
  its longer value) are over 16 KiB as Go writes them
  (`spec::MAX_IMAGE_LABEL_BYTES`, `spec::labels_len`), or hold a key
  under `openseat.`, with the new `ApiError::ImageUnusable`. Pieces 4.3-G
  and 4.3-H call it on the image's `image-inspect` answer. The image's
  labels now count in the sizes: one container is at most 35 KiB of
  `list`'s answer (`spec::MAX_LISTED_BYTES`), so the 32 MiB `list` may
  read holds 936 containers (`spec::MAX_LISTED_CONTAINERS`, was 1,820);
  an inspect answer is at most 256 KiB (`spec::MAX_INSPECTED_BYTES`).
- The body pins two more things `containers.conf` would decide
  (C113(2)): `oom_score_adj` 500 (`spec::OOM_SCORE_ADJ`) and `r_limits`
  for open files and processes, each at the runtime service's own hard
  limit (sent as 18446744073709551615, which Go reads as -1). The time
  zone, the AppArmor profile and SELinux options are left out on purpose:
  a time zone makes Podman rewrite `/etc/localtime` from the host's
  files, and the other two depend on the host. Sysctls, annotations,
  devices and volumes from the file cannot be removed by any value of the
  body.
- `podman::drift::differences` compares a container's inspect answer, the
  runtime's `info` answer and the plan, and lists every difference: the
  AppArmor profile, the process label, the annotations, the time zone,
  the limits, sysctls, devices, privilege, `/tmp` and the binds. Piece
  4.3-F calls it before the start. The new fields of `ContainerInspect`
  (`apparmor_profile`, `process_label`, `mounts`, `host_config`) and
  `ContainerConfig` (`annotations`, `timezone`) feed it.
- The create fixtures and the two inspect fixtures are marked
  "documentation" again: their bodies now carry the two new fields, and
  the recorded containers have OOM score 0. `RECORDED` and the manifest
  agree (13 recorded). The drift test expects exactly that one
  difference until the recorder runs again, and none after.
- Mounts: the check is lexical; the module's documentation and
  `docs/security-review.md` say what that means. A deeper tree under
  `data` is now only `data/bundles/<space>` or `data/runs/<run>`, for
  maintenance. The category directories stay refused, which breaks the
  planned maintenance operations that create a category's first entry;
  piece 4.3-M decides.
- `create`: every failure after Podman made a container deletes it. A
  201 answer without a valid id deletes by the plan's name. A failed
  delete is the new `ApiError::LeftOver`, naming the container; a delete
  that worked keeps the error `Warning` or `Decode`. The swap warning of
  a host without swap accounting carries advice for the operator
  (`api::SWAP_WARNING`, `api::warning_advice`); the plan cannot leave
  swap out, because Podman then sets it to twice the memory and still
  warns.
- `list` refuses an answer that lists a container without the label
  asked for. `delete` refuses a 200 answer with no report or with more
  than one, and a report whose id is not a container id, by name too.
- A connection closed or reset after it was made and before the answer's
  head is whole is `Unavailable` again (a socket-activated service that
  stops). What was read and is not HTTP stays `Decode`.
- The recorder sends the new body and stops if jq changed the limit's
  number. It no longer prints a container's `/etc/hosts`, resolver or
  environment values: only yes, no or a count. It keeps pasta's
  arguments without the program and the namespace's path
  (`observed.pasta_arguments`), which a test reads.
- Changed tests: an empty answer and a 1xx followed by a closed
  connection are now `Unavailable`, not `Decode`; `{space}/sub` is
  refused for every role.

### Stage 4, piece 4.3-B: changed after its second review

The second review of the shim found one medium finding (S1) and lows (S3
to S8). `docs/platforms.md` ("The shim") says what holds where.

- S1 (C115(1), no record is better than a planted one): the shim
  reserves its exit record before the command starts, as a new file of a
  random name (`O_CREAT | O_EXCL | O_NOFOLLOW`) with 256 bytes written
  and held open. After the sweep it removes whatever lies at `exit`,
  checks that its own name still leads to the file it holds (same device
  and inode, one link), writes through the descriptor, cuts the file to
  the record's length and renames it, then checks `exit` is that file.
  If any step fails, or the record could not be reserved, there is no
  record and whatever lies at `exit` is removed. New in `exit`:
  `reserve`, `Reservation::{commit, discard}`, `clear`, `RESERVED_SIZE`;
  `ExitRecord::write` is now `reserve` then `commit`.
- S3: `probe open`, `write` and `ids` follow no link in any part of a
  path: `openat2` with `RESOLVE_NO_SYMLINKS`, or one part at a time with
  `O_NOFOLLOW` on a kernel without it. A link gives `ELOOP` and
  `"refused":"link"` (`"dir_refused":"link"` for `ids`).
- S4: `selftest` reads `os-release` only as a regular file (opened with
  `O_NONBLOCK | O_NOFOLLOW`, checked with `fstat`), within 10 s.
- S5: the documentation said the relay in a `systemd` unit used the
  shim's sweep; the unit runs `openseat-helper relay`, and is guarded by
  its control group and its system call filter. Outside pid 1 (the
  tests) the sweep signals each process through a `pidfd`, and only
  while its start time is the one it listed.
- S6: `pack` refuses a tree whose sparse files hold more than 64 MiB of
  holes together (`archive::MAX_HOLES`), found with `SEEK_DATA` and
  `SEEK_HOLE`, so that a sparse file is not written out as zeros.
- S7: `unpack` refuses an archive that comes back to a directory it has
  left; a link with a second hard link is refused by the walk and by
  `chown_link_at`.
- S8: no change: `ptrace` stays allowed in the seccomp filter, so that a
  debugger inside a workload works; the shim is not dumpable
  (documented).
- Changed test statement: `probe_write_says_what_the_kernel_answered`
  expected `ENOTDIR` for `write` on a link to a directory; it is now
  `ELOOP` with `"refused":"link"`.
- New tests: `a_planted_record_does_not_stand_when_the_command_fills_the_file_system`,
  `a_planted_record_is_removed_when_no_record_can_be_reserved` and
  `selftest_does_not_wait_on_a_pipe_at_os_release` (as root, on a small
  `tmpfs` or in a mount namespace; with `OPENSEAT_TEST_AS_ROOT` set they
  fail rather than skip without root),
  `the_command_cannot_make_the_reserved_record_its_own` (also as pid 1)
  in `tests/exec.rs`; `a_sparse_file_is_not_written_out_as_zeros`,
  `an_archive_that_comes_back_to_a_directory_it_left_is_refused` and
  `a_link_with_a_second_name_is_refused` in `tests/hostile.rs`; unit
  tests `no_link_is_followed_in_any_component_either_way` (both ways of
  resolving), `only_the_process_that_was_listed_is_signalled` and
  `the_longest_record_fits_its_reservation`.

### Stage 4, piece 4.3-E: changed after its review

- The socket's directory (C115(3)): its name must start with `openseat-`
  and it must lie directly under `/run`; the set-up refuses one that
  exists unless its own `tmpfiles.d` file names it. The undo takes the
  directory from that file and removes it only when the runtime user
  owns it. `/run/dbus`, `/run/lock`, `/run/sshd` and the like are
  refused.
- Podman's configuration (C113): `containers.conf` sets `hooks_dir = []`
  and `http_proxy = false` and an annotation `io.openseat.containers-conf`
  with the set-up's version. `default_mounts_file` cannot be set in that
  file, so the service's drop-in replaces `ExecStart` and passes
  `--default-mounts-file` naming an empty file of root's,
  `/etc/openseat/podman-mounts.conf`. The check of the service reads
  `systemctl show` without splitting on spaces, checks `ExecStart`, the
  manager's `CONTAINERS_` variables and the running process's
  environment and command, and stops a service that runs otherwise or
  ran before the file changed.
- The address rules also deny `fd00:ec2::254` and `100.100.100.200`, and
  apply to the runtime user's slice `user-<uid>.slice` as well as to its
  manager; every entry is checked on both. The runtime user is added to
  `/etc/cron.deny` and `/etc/at.deny` (step 11); the undo removes exactly
  its own lines.
- `/var/lib/openseat-podman/transfer` is 3730 (sticky). The security
  review record says what piece 4.3-M must do there.
- The kind's runtime root `/run/openseat-ctr` is a tmpfs of its own
  (C115(2), step 12): a mount unit the set-up writes and enables, before
  `systemd-tmpfiles-setup.service`; 512 MiB and 1,048,576 inodes, and
  where the kernel's tmpfs has user quotas 64 MiB and 163,840 inodes per
  user. Without quotas the set-up warns. The undo stops, disables and
  removes it.
- Lows: messages and the runtime user's output reach root's terminal
  without control characters; an unreadable `if_inet6` or a `fib_trie`
  without loopback is refused; the undo stops the runtime user's manager
  and waits for its processes before it removes the trees; the runtime
  user is refused with any group besides its own, a login shell, or over
  an old home; the check that the kind's paths are apart from the Hub's
  compares canonical paths; `scripts/seccomp.sh` keeps x86_64 and
  aarch64 only, pins the packaged filter's SHA-256 in
  `verify-release.sh`, and `--check` refuses another architecture.
- `docs/podman.md`: the new steps and order, whom C113 guards against,
  that members of `openseat` can use Podman's API, the runtime root's
  limits and their arithmetic, rotating addresses as a limit, and what
  the address rules do not cover.
- New in `openseat-types` for later pieces: `MOUNTS_FILE`,
  `CONF_CANARY_KEY`, `CONF_CANARY_VALUE`, `METADATA_ADDRESSES`,
  `RUN_ROOT_UNIT` and the runtime root's limits, `check_run_root_mount`
  and `uncovered_addresses`.
- `research.yml` runs `tests/research/podman-step0b.sh` with all its
  sections, with a timeout of 120 minutes.

### Stage 4, piece 4.1-D: changed after its second review

- `public` is asked again when a deployment becomes active (N-D1). The
  plan asks the check of `public` spaces, as before. The activation asks
  again where it applies `[access]`: if a protection was found missing
  while the deployment was built, the space keeps its visibility, the
  deployment still succeeds, and its log says
  ``[access] visibility = "public"` was not applied``. A deployer with no
  check set now refuses every `public` (`isolation.protection_missing`).
  `Deployer::set_public_check` replaces an earlier check. New:
  `Deployer::has_public_check` and `openseat_deploy::allow_public()`,
  which the deployer's own tests set explicitly. The Hub sets its check
  when it is built, `startup::recover` refuses to start deployments
  without one, and the Hub's check refuses once the Hub is going away.
- A restart no longer forgets a recorded "missing" (N-D2).
  - A recorded check that exists but cannot be read (a store error, or a
    `result` that no longer parses) holds `distinct_identity` and
    `fs_isolation` missing ("the last recorded check cannot be read")
    until a probe decides them. This is logged as an error and shown by
    `check` and `admin status`.
  - What a probe decided is recorded before the safeguards act on it. A
    protection decided missing or partial stays so, even while the
    backend declares it present, until a probe that finds otherwise has
    been recorded. When the record cannot be written, the Hub logs an
    error and takes only what is stricter than before.
- Decision times (N-D4).
  - The recorded check keeps `decided_at`: for each protection, for
    instances and for builds, the time of the probe that decided it. A
    record without it counts its time of check.
  - `check` says `as decided by an earlier probe (<protection> at
    <time>)`.
  - `admin status` (`backend.protections`) is now read from what the
    backend declares, as deployments read it. A protection pending there
    is `present: false` with the new `pending: true`, never present. The
    new `decided_at` says when the protection was last decided, and the
    CLI shows `PENDING: not established yet, last decided at <time>`.
  - `GET /admin/backends` and `admin status` `backends` show a
    protection that is pending now, but was decided present before, as
    `pending`, with "last decided present (...) at <time>" in its
    reason. Each `ProtectionInfo` has the new `decided_at`.
    `established_at` stays the time of the last probe that answered.
- `docs/troubleshooting.md`, `isolation.protection_missing`, now covers
  the cases beyond `process` (N-D3):
  - a `systemd` backend found unprotected, or whose record cannot be
    read;
  - every way a space becomes public, including the project file at
    plan and at activation;
  - a backend that is only undecided.
- The warning about a configuration file the Hub's user can change (F9)
  is now also in the start log and in the warnings of `admin status`
  (`startup::note_config_file`, `App::config_file_warning`).
  - It checks every directory up to the root.
  - For a symbolic link, it checks both the directory of the link and
    that of its target.
  - It counts the Hub user's supplementary groups. These are this
    process's own groups when the Hub user runs it, and otherwise come
    from `/etc/passwd` and `/etc/group`.
  - It still applies only to backends whose content runs as the Hub's
    user.
- Changed test: `a_protection_found_missing_stays_so_while_probes_fail`
  now expects `check`'s new wording (`as decided by an earlier probe
  (distinct_identity.instances at <time>`). The time is the same as
  before.

### Stage 4, piece 4.1-E: changed after its review

These changes follow C114.

- An undo of a move stores its own progress. Two new phases are stored:
  `giving_back`, before the new backend hands the data back, and
  `given_back`, before the old backend takes it. An undo that is repeated
  starts from the phase stored last.
- An undo that cannot finish is tried again without end. The pauses are
  1, 5, 15 and 60 seconds, then one minute each time. The space stays
  stopped meanwhile. The rebuild goes on with its other spaces, and a later
  rebuild can start. A space whose earlier move has not ended is skipped
  by a later rebuild.
- Whether a space has moved is decided from its active version and its
  backend together. If either names the new backend, the move is
  finished. If the store cannot be read, nothing is undone, and the Hub
  asks again. For a script or a document, a failed write of the space's
  backend no longer undoes a move whose new version is active.
- A cancel or a time limit no longer stops an operation on the data part
  way through. They are checked only between the steps of a move. If a
  Hub stopped during an operation, the undo first repeats that operation
  to its end. An undone move of a space with an empty data directory
  leaves no directory on the new backend.
- The environment that a move builds on the new backend goes through the
  same path as every build. Stopping that backend cancels the build and
  does not wait for it. Taking a space's data holds no lock that a state
  change waits for. A backend that was stopped while it took the data
  hands the data back.
- The safeguards apply to a move. A space that holds secrets or
  integrations, or is public, does not move to an unprotected backend
  while `[safeguards] allow_unprotected` is not set. The answer is `409`
  `safeguards.backend_unprotected`, and `--allow-weaker` does not change
  it. A protection that was not checked yet on the old backend counts as
  present when the two backends are compared.
- No run fails because of a move. Runs are no longer cancelled. A run
  that is going when the space stops is waited for. Runs queued before or
  during the move start after it on the new backend, with the version
  that is active there, and their records name that version. The store
  has a new method for this, `move_queued_runs`, in SQLite and in
  Postgres. Runs are held back only from the moment the space stops, not
  while the move builds.
- The checks of a move are made again just before the space stops. A
  backend that was closed meanwhile is seen.
- After a restart, the old backend is never taken to be the new one. If
  the old backend cannot be found, nothing is removed.
- A project file that names the backend a space moved away from is no
  longer refused. The deployment's log says so in one line, and the space
  deploys where it is.
- Deleting a space that a move holds ends the hold. The data that lies
  with the Hub's user is removed too.
- The store's contract for `update_space_moved` now says that the backend
  is checked before the revision, and that the write never runs beside an
  activation or a delete of the same space. A conformance case states it.

### Stage 4, piece 4.3-J: changed after its root review

Fixes of the root review of the helper's protocol 4 (C117).

- A move is refused while systemd knows any unit whose user is the
  space's, whatever its kind and state, and while any process runs as
  that user (C117(1)). Before, only instance and build units that were
  activating or active counted, so a run, or an instance that exited and
  remained with children in its control group, could change the data
  during a move. The new `Systemd::every_unit` asks systemd for every
  unit matching `openseat-*.service` (`systemd::UNITS_PATTERN`) in any
  state, with its user; `list` still asks for instances and builds only
  (`systemd::LIST_PATTERNS`). The processes are read from
  `Policy::proc_dir` (`/proc`). The ids in use, and the refusal of
  `remove_space`, count every such unit too, so a run's id is never given
  to another space. The Hub must stop the space's units and have systemd
  forget them before a move (piece 4.3-K).
- The test stand-in for systemd lists exactly what the real one is asked
  for: its `list` no longer returns runs, and its `start` panics on a unit
  that `every_unit` would not find.
- `take_space` compares what it renamed into the space's directory with
  the tree it walked (device and inode). When they differ it puts it back
  in `moving` and refuses (C117(2)).
- `hand_over_space` removes the space's account and then gives the top,
  both under the lock: the id is free only once the account is gone.
  `remove_space` also removes a neutral form whose top is still a user's
  of the range (a hand-over that stopped part way), with its account.
  `take_space` with nothing to take makes no directory (C117(3)).
- `HelperErrorCode::Busy` (`busy`) answers a move of a space that another
  request works on; every other refusal of a move is final. It is only
  answered to requests of version 4. The `systemd` kind turns it into the
  new `openseat_exec::error::Error::Busy` (code `deploy.in_progress`,
  `retryable()`), through `HelperError::is_busy` and
  `error::busy` (C117(4)).
- The helper's server tells the walk of a move when the Hub has closed the
  connection (`server::caller_gone`, `Helper::handle_until`): the walk
  stops at the next entry, and the same request asked again finishes it.
- The shim's `give_between` takes what it allows beyond the tree rules
  (`walk::Allow`) and a `stop` question, and answers
  `walk::GiveError::{Refused, Stopped}`. With `Allow::MOVE`, which only
  the helper's move uses, a file with several hard links is given when
  every name of it lies in the tree, and a socket is given like any other
  entry (C117(5)). A pipe, a device, a set-id bit and a hard link with a
  name outside the tree still stop the walk. Archives, finished trees and
  maintenance keep `Allow::NONE`.
- `docs/security-review.md` says that removing an ACL leaves the group's
  bits as the mask had them and that `fchown` removes file capabilities
  (C117(6)), and its claims about units during a move and its test list
  are corrected.
- Changed tests: a hard link inside the tree no longer stops the walk
  (it is now moved, in a test of its own), and a failed instance unit
  still refuses a move until systemd forgets it. The hostile test of an
  entry of another user failed one run in four: it named user 61186 as
  the stranger, and the helper gives the space one of the four ids of the
  test's range, 61186 among them; the entry was then the space's own and
  rightly given. It now names an id of the range that is not the space's.

### Stage 4, piece 4.3-C: changed after its third review

Fixes of the review of 4.3-C's second fix round, and the fixtures of a
new recording.

- `podman::drift::differences` now compares every field of the create
  body that an inspect answer of Podman 4.9 shows: the name, the image,
  the entrypoint and the first process (no init), the command, the
  environment (`PATH` and `LANG` the plan's; only `HOME` and `HOSTNAME`
  added), the user, the working directory, both capability sets, the
  security options (exactly `no-new-privileges`), the OCI runtime, the
  read-only root, the umask, each namespace, the cgroups mode, the network
  mode, name servers, search domains and extra hosts, published ports, the
  health check, terminal and standard input, the log driver, the Hub's
  labels, the stop signal and timeout, the restart policy and removal, and
  the options of every bind (`nosuid`, `nodev`, `rprivate`) and of `/tmp`.
  `drift::COMPARED` and `drift::NOT_COMPARED` name each field of the body
  with what compares it, or why nothing can and what stands in. A test
  walks every body `spec` makes and fails on a field in neither list, and
  one answer per compared field that differs in just that field gives
  exactly that difference.
- `differences` takes a fourth argument, `&drift::ServiceLimits`: the
  runtime service's own hard limits. The open-file and process limits must
  equal them, soft and hard; equal soft and hard alone no longer pass. The
  module says that the answer holds what Podman stored, not what the kernel
  enforces, and what 4.3-F and the recorder read inside a running
  container instead.
- Values only `drift` reads are decoded leniently: one of another type is
  a difference, and the inspect answer stays readable for liveness.
- `create`: after an answer that is not libpod's (an undocumented status,
  a body cut short or too long, a length that is not a number), the
  container of the plan's name is deleted, as after an answer naming no
  container. After a timeout, or a connection lost after the request was
  sent, the call fails with `ApiError::LeftOver` without deleting (the
  runtime may still be making it). After any error but `LeftOver` no
  container of that name was made by the call; the module says so.
- `check_image`: where a key is in both label maps, the value that is
  longer as Go writes it counts.
- The recorder keeps only pasta's known option words (others become
  `<removed>`). It now prints, as yes or no, whether the limits, the OOM
  score, the seccomp filter and the cgroup limits are applied inside a
  running container, and whether an image's annotation is copied into a
  container. It keeps the service's hard limits in
  `observed.service_limits` of the two inspect fixtures.
- Fixtures: all 18 answers are from one recording of Podman 4.9.3 with the
  body of the second round (both creates answered 201 without warnings);
  `RECORDED` lists all 18 again. The zero-differences test of `drift` runs
  on the recorded `inspect` and `inspect-network`.
- Changed tests: `statuses_are_mapped_as_libpod_documents_them` accepts
  `LeftOver` for an undocumented status of create, where the fake server
  answers the delete that follows the same way.

### Stage 4, piece 4.3-M: the `podman` kind's trees and file work

The file work of the `podman` kind (C89, C90, C94, C104, C116), on its
own. Nothing calls it yet: piece 4.3-F starts the kind and uses it.

- `podman::maint`: maintenance containers. `Maint::run` makes a container
  that runs `shim maint` as id 0 of the runtime's mapping with exactly the
  four capabilities, no network, one tree (`maint::Tree`) and at most one
  operation directory; it starts it, waits within a time limit and
  deletes it. The exit status comes from Podman's `wait`; the shim's
  `maint` mode writes no record. A container that cannot be deleted is
  `MaintError::LeftOver`, and `Maint::remove_left_over` removes every
  maintenance container of the Hub's at the next start. `cross_in` and
  `cross_out` carry a tree into or out of the runtime's trees through an
  operation directory, which is removed after the operation whatever its
  outcome. `maint::claims` reads an exit record only through
  `openseat_shim::exit::read_claims`, anything refused being no record;
  `maint::describe_end` takes the status from Podman alone (C118(1)).
- `podman::transfer`: `Transfer` holds one descriptor of `transfer`;
  `OpDir` makes each operation's directory under a random name relative
  to it, and the archive is read and written by the shim library's
  archive rules (`to_hub`, `from_hub`). `Transfer::clean` removes what a
  stopped Hub left.
- `podman::trees`: `check` (with `check_paths` and `check_parents`)
  compares the set-up's directories with `TREE_MODES`, refuses a link, an
  ACL, and a parent that is not root's or that others may change (C106);
  `prepare_categories`, `prepare_space`, `prepare_bundles`, `prepare_run`,
  `remove_run`, `remove_space` (`Ok` only when both of the space's trees
  are gone, so the caller frees the container id only then, C104),
  `empty_run_dir`, and `start`.
- `podman::spec` grows, in new items: `Category` and `category_of` (the
  category directories, which `check` admits only for maintenance,
  C116(2)); `ROOTS`, `ROOT_MASK_BYTES`, `root_mask` and `masks_roots`
  (each root a fresh, empty, read-only memory file system before any
  bind beneath it, C116(1); maintenance only for now). `create_body`
  puts the masks right after the shim where `masks_roots` holds, and
  `check_mounts` admits a category for maintenance. The bound of
  `inspect` counts the two masks.
- The shim's `maint` mode has a new operation, `clear <tree>`: it removes
  every entry of the tree and leaves the tree, without following a link
  (C94). `empty` still only answers whether the tree is empty.
- `openseat-exec` depends on `openseat-shim` (the archive, the tree rules,
  the exit record) and on `rustix`'s `rand`; `cargo xtask check-deps`
  allows it.
- Changed test: `podman_api.rs`'s `the_mounts_are_the_plans_with_the_shim_and_tmp`
  now expects the roots' masks after the shim for maintenance.
- `tests/research/podman-step0b.sh`, section F8, does its file work with
  `shim maint` in containers made as the kind makes them, with both roots
  masked. Every earlier marker keeps its name; F8-0 (which shim), F8-15
  (the masks on a real Podman) and F8-16 (a runtime directory emptied)
  are new, and F8-9 now also requires that the fifo in the output was
  refused by name.

### Stage 4, piece 4.0-C: changed after its third review

- On `systemd`, a build in place that is cancelled (a backend stop) or
  cut off by a stop of the Hub no longer leaves the key unusable. The
  half-built tree belongs to the build's user, and the Hub cannot remove
  it. Before an earlier environment is put back, the builder now asks its
  runner to discard what is still the build's (`BuildRunner::discard`).
  Under `systemd` that stops the build's unit and sends the helper
  `remove_build` for the key. On `process` the Hub removes the tree
  itself, as before. A cancelled build does this as it is dropped, while
  it still holds the key's lock, when its runner's discard has nothing to
  wait for (`process`); otherwise from a task that takes the key's lock,
  at once. Failing that, the next build of the key does it. The Hub notes each build under way at `envs/.building-<key>`, with
  the build's id, so that the right unit is stopped after a crash (C115
  (7)).
- A record is believed only as the Hub left it. Nothing at a key's place
  counts as finished while the Hub's note of a build of the key is
  there. A record also counts only in a tree, and as a file, that the
  Hub's user owns and that others may not write. So a record that a build
  planted in its own tree, read after a cancel or a crash, no longer
  makes `recover` mark the environment ready, nor makes the next build
  remove the earlier environment.
- While an environment is built again in its place, nothing starts from
  it on this node. The deployment holds the key (`Backends::hold_environment`),
  and every start of an instance or a run from that environment waits
  until the build has ended; starts under way end before the hold is
  taken. The check that nothing uses the environment is made once the
  hold is taken, and again under the key's lock right before the
  environment is moved aside (`EnvironmentSpec::before_replacing`). An
  instance whose start waits is under way in its space, so that check
  refuses the deployment; the instance starts once the build has ended.
- The deployment of a space whose id could not be stored with its rebuild
  is now found among that rebuild's own. It is the first deployment of
  the space with the trigger `rebuild` made since the rebuild began and
  before the next rebuild was made (`RebuildRepo::next_rebuild`, on
  SQLite and PostgreSQL). Before, it was the newest one, which could be
  a later rebuild's.
- Tests: `a_build_in_place_cut_off_is_discarded_by_its_runner_before_the_earlier_one_is_back`
  and `a_record_the_hub_did_not_leave_is_not_believed` (`env/mod.rs`),
  `a_cancelled_build_is_stopped_and_discarded_through_the_helper`
  (`systemd/mod.rs`),
  `a_sharer_that_starts_during_a_build_in_place_waits_and_is_seen_under_the_lock`,
  `a_user_that_appears_before_the_build_in_place_is_seen_again_under_the_lock`
  and `a_deployment_found_by_its_time_is_the_one_of_its_own_rebuild`
  (`crates/openseat-deploy/tests/rebuild.rs`), and the store's
  conformance case `the_next_rebuild_by_creation_time_and_id`.

### Stage 4, piece 4.3-E: changed after the review of its fixes

- The address rules also deny `fd20:ce::254` (Google Compute Engine on
  IPv6-only instances), `fd00:c1::a9fe:a9fe` (Oracle Cloud on IPv6-only
  VNICs) and `168.63.129.16` (Azure's WireServer), each from its
  provider's documentation; `docs/podman.md` names the sources and the
  date, and says that the list is of known endpoints, not a guarantee.
- The set-up and the address-rules script refuse an `IPAddressAllow=`
  list of the runtime user's manager, its slice, `user.slice` or
  `-.slice` that allows a denied address or a range containing one,
  naming the unit and the entry. `uncovered_addresses` counts an address
  as covered only when no allow list holds it; new
  `allowed_against_rules`.
- The runtime user's manager has `RequiresMountsFor=/run/openseat-ctr`:
  it does not start while the runtime root is not mounted. Before it
  installs anything, the set-up refuses a runtime root that is mounted
  with other options than it would write, and one that is no mount point
  and holds anything but the empty `i`, `h` and `b`. The probe mount for
  user quotas that cannot be unmounted stops the set-up.
- `check_run_root_mount` reads `/proc/meminfo` for the sizes tmpfs leaves
  out of the mount options, refuses a bind mount, and checks the user
  quotas' limits; the per-user limits are 96 MiB and 196,608 inodes. A
  hidden `openseat-hub containers check-run-root` prints what it reads.
- Cron and at: a deny file is made only where its absence lets every
  user in (Debian's and Ubuntu's cron), and recorded in
  `/etc/openseat/podman-setup.state`; where the implementation is not
  known, nothing changes and a WARNING says what to check. Waiting
  crontabs and at jobs of the runtime user are refused. The undo removes
  only its own lines, and a deny file only when the set-up made it.
- The undo finds the set-up's drop-ins by their mark, also when the
  runtime user is gone, and refuses to remove the package's directories.
  Its Podman calls, and the printed recovery command, use the API
  service's configuration file and mounts file.
- The recovery command reads `/dev/null` and writes through a pipe, so
  that no process of the runtime user holds a descriptor of root's
  terminal.
- `scripts/seccomp.sh --check` and `scripts/verify-release.sh` check what
  the filter means (default action, architectures, `unshare`, `clone3`,
  `clone`); `verify-release.sh` runs that check on its own and says when
  it skips it.
- The research script asserts the controls of CF (new CF3u, CF4u), RQ
  (new RQ5) and N6 (new N6-session-control, N6-allow-reach,
  N6-allow-refused, N6-jobs-refused, N6-cron-planted, N6-at-planted,
  N6-jobs-after); N6-session passes only on the refusal the rules give.
- `docs/podman.md`: what the annotation proves, that loopback stays open
  to the runtime user (C92) and what that means for services on
  loopback, a failed mount at boot, cron and at per implementation, and
  what the seccomp pin proves. `docs/security-review.md`: 4.3-M must
  open the entries inside each operation directory without following
  links.

### Stage 4, piece 4.3-J: changed after its second review

- `busy` (`HelperErrorCode::Busy`) was added within protocol 4, without a
  new version number: neither end of protocol 4 is released yet. A Hub
  built before it cannot read the answer.
- The helper does not choose an id of `isolation.uid_range` that systemd
  gave to a dynamic user (a name in `/run/systemd/dynamic-uid/`, read
  without opening or following anything), that the name service resolves
  to a user or a group the helper did not make (`getent`,
  `Policy::getent`), or that a live process holds as its real,
  effective, saved or file-system user or group. The default range is
  also systemd's range for `DynamicUser=` services. The helper writes the
  account of an id when it chooses it, then looks at systemd's directory
  again and takes another id when systemd took that one meanwhile. At its
  start it writes the account of every id its data holds again, since the
  accounts live in `/run`, and logs an id that systemd gave out meanwhile
  (`Helper::restore_accounts`). New module `openseat_helper::ids`; new
  fields `Policy::dynamic_uid_dir` and `Policy::getent`.
- The scan of `/proc` fails closed. When pid 1 or the helper's parent is
  not shown with its `Uid:` line (`hidepid=`, `subset=pid`, a `/proc` that
  is not the host's), a move, a choice of an id (new spaces, builds,
  probes, takes) and `remove_space` are refused, with what to change.
  `prepare_space` chooses the id before it makes `spaces/<space>`, so a
  refusal leaves nothing behind.
- Every unit that runs content (instances, builds, runs, probes) is
  denied the kernel's keyrings: a second `SystemCallFilter` assignment,
  `~@keyring`, with `EPERM` as for the other denied calls. Content of the
  `systemd` kind cannot use kernel keyrings ([platforms.md](docs/platforms.md)).
  The systemd host job's sandbox line tries `keyctl` and expects
  `EPERM`.
- The shim's walk refuses a link or a socket with more than one name for
  every caller, also under `Allow::MOVE`, both when it sees it and on the
  descriptor it changes (C118(3)). The counting pass of hard links keeps
  no paths: for each file, its device and inode, link count and the names
  seen, at most `walk::MAX_LINKED_FILES` (1,000,000) files, set in
  `Allow::max_linked_files`. A tree with more is refused before anything
  changes, and the refusal says to replace the hard links with copies.
- After a take's rename, what is now the space's data directory is
  compared with the walked tree by `lstat`, so a link or a file put in
  place of the neutral form is put back too.
- A hand-over looks for a unit or a process of the space's user once more,
  under the lock, right before it frees the id.
- While a move of a space is not finished (a neutral form in
  `moving/<space>`, or a take whose walk has not ended, marked by a
  root-owned `spaces/<space>/taking`), `space_data_empty` does not answer
  "empty", `prepare_space` makes no data directory, and no instance or run
  of the space starts: each refuses with "a move of this space is not
  finished". A hand-over of a half-taken space is allowed and removes the
  mark.
- Transient states are answered `busy`: `prepare_space` and
  `remove_space` while an operation of a move works on the space, also to
  requests of version 1 and 2 (only a Hub of protocol 4 starts moves), and
  a unit of the space's user that was stopped a moment ago and that
  systemd still lists (`UnitRecord::settling`). A failed unit and a live
  process stay final refusals. The `systemd` kind turns `busy` into
  `Error::Busy` for every operation, not only the three of a move.
- `docs/security-review.md` says plainly what is accepted within K-2: the
  count of a file's names can be raced by the Hub's user during a take
  (J5), and the order of the Hub's own calls is checked only by the last
  look before an id is freed (J8).
- Changed tests: after a hand-over, `space_data_empty` of the space is now
  refused ("not finished") instead of answering empty, and a start of the
  space is refused for the same reason instead of "no data directory".
  Tests that prepare a space on the same helper after a hand-over now
  prepare it before the neutral form arrives, as a target kind does. The
  test of the real `/proc` moved to `ids::tests`.

### Stage 4, piece 4.3-M: changed after its review

After the review of piece 4.3-M (C120).

- `Maint::run` inspects each maintenance container between create and
  start and compares it with `drift` (C120(1)); a difference deletes it
  and is `MaintError::Differs`. `drift` now knows the roots' masks: it
  compares `HostConfig.Tmpfs` (exactly `/tmp` and, for maintenance, the
  two roots, with their options), each bind's options and the rlimits by
  type. `drift::MASK_OPTIONS` is how Podman 4.9.3 is assumed to report a
  mask until `inspect-maint.json` is recorded. An absent time zone,
  sysctl list or first process counts as empty only for a version that
  omits them (`drift::OMITS_EMPTY`, Podman 4.9); a restart policy other
  than `no`, absent included, is a difference.
- `Maint::new` takes a `maint::Runtime` (the `info` answer and the
  service's limits). What is left is bounded (C120(2)): a container that
  could not be removed is counted; with `MAX_LEFT_OVER` (8) counted, or
  when one that may still run mounted the tree or a tree around it, a new
  operation is `MaintError::Busy` (`is_busy`) and nothing is made.
  `trees::housekeeping` removes them by label and cleans what `transfer`
  kept; `Maint::left_over` counts them.
- The Hub's removal of an operation directory always ends (C120(3)): it
  closes the directory (mode 0700) through its descriptor first, then
  removes within bounded passes and time (`walk::Bound`,
  `walk::remove_within`, `walk::empty_dir_within`); a directory it gave
  up on is kept, counted (`Transfer::kept`) and reported
  (`MaintError::OpDirKept`, also after a failed operation).
  `Transfer::clean` reads in batches within a time limit, counts foreign
  names without keeping them (`Cleaned`), and `Drop` does constant work
  only. The blocking file work of `cross_in`, `cross_out` and `start`
  runs in `spawn_blocking`.
- `remove_space` takes the space's runs and runtime directories and is
  `Ok` only when every one is gone (C120(4)).
- `to_hub` refuses a directory that is not empty and, after a refusal,
  opens what it unpacked to the Hub's user before emptying it.
- `make_unless_there` first asks `shim maint check-dir` (read-only)
  whether the directory is there with the owner, group and mode asked
  for; otherwise `mkdir`, which fails on one that differs. `mkdir` removes
  a directory it made whose owner or mode it could not set.
- `read_claims` (the shim's) refuses a record with more than one name.
  `maint::describe_end` returns `Ended`: Podman's status and kill for
  memory, the deadline where the Hub's clock agrees, the record kept as
  claims.
- `tests/research/record-podman-fixtures.sh` also records a maintenance
  container's create and inspect (`create-maint.json`,
  `inspect-maint.json`) from the new reference `maint-body.json`, and
  prints how Podman reports the masks and what a container of that body
  sees. Section F8 of `podman-step0b.sh` runs maintenance with
  `--read-only-tmpfs=false` and the body's `/tmp`, as the kind does.
- Changed tests: the maintenance tests expect the inspect between create
  and start and the `check-dir` before each `mkdir`; the walk over the
  create body in `podman_api.rs` now descends into `mounts`, `r_limits`
  and their options; the categories test covers every role but
  maintenance and names the refusal of nested mounts.

### Stage 4, piece 4.1-E: changed after its second review

These changes follow C119.

- An operation on the data of a move (hand-over, take, the check that a
  directory is empty) is stored as done only when it succeeded. On an
  error the phase stays, and the Hub asks for the same operation again,
  with the same pauses and without end: the helper finishes on a repeat
  what it left part way. The undo goes on past a failed operation only
  when the error says that nothing was changed: a refusal made before
  anything changed, "not found", or a backend that stopped before the
  operation began. Every other error, a busy space included, means "it
  may have changed something", and the operation is asked again. A
  repeat after a restart follows the same rule. The rule is one function,
  `openseat_deploy::moving::changed_nothing`. When the old backend
  refuses to take the data back, its hand-over is asked first and the
  take again: a hand-over refused at its last check leaves the data with
  the Hub's user, not yet the Hub's, and a second hand-over finishes it.
- `openseat_exec::error::Error` has two new marks, `Refused` and
  `NotFound`, for the helper's answers `refused`, `invalid` and
  `not_found` to a move. Their code stays `instance.lost`. A backend
  stopped while it took the data, whose data could not be handed back,
  answers without a mark. The fake backend can cut a hand-over off part
  way (`cut_hand_over`), and a second hand-over finishes it; it can
  refuse such a hand-over after its walk (`refuse_hand_over_at_the_end`);
  and, as the helper, it does not read a space whose move is not finished
  as empty.
- A deletion changes nothing of a move until it holds the space. It waits
  up to a minute for a step of the move that is under way. If the step
  takes longer, the deletion answers `409` `deploy.in_progress`, and the
  move, its hold and its tries go on as before. Once the space is
  deleted, its tries end without touching data, and its data is removed
  on both backends and from the neutral place. A second deletion after a
  failed one still finds the data of the move.
- At a start, a space whose move has not ended is held at once, before
  the Hub listens, and its undo or finish runs in the background. The
  other spaces start without waiting for it. A store error while reading
  the move leaves the space held and tried again.
- A run queued with a version of the backend a space left is pointed at
  the version active on the new backend when it is picked to start, and
  does not fail with `backend.mismatch`. The end of a move no longer
  moves queued runs itself.
- A deployer that has no check of unprotected backends refuses every
  move with `safeguards.backend_unprotected`. Tests that need moves set
  `openseat_deploy::allow_unprotected_moves()`.
- The rebuild's row of a space whose move is tried again names the
  number of tries, the time of the last and its error. The warnings of
  `openseat admin status` name each such space. `docs/troubleshooting.md`
  explains each phase and what the Hub tries again.
- A move whose activation was stored finishes, and its deployment is
  recorded as succeeded even when the steps after the activation failed.
- The drain before the data is handed over asks only for the space's own
  unfinished runs, with growing pauses. The store has a new method for
  this, `list_unfinished_runs_of`, in SQLite and in Postgres.

### Stage 4, piece 4.1-D: changed after its third review

- B1: a probe that decides a protection less short of it than what was
  recorded lifts nothing until it is recorded. Missing counts as
  shorter than Partial, and Partial as shorter than present, for each
  protection and for instances and builds alike. `fs_isolation` going
  from `Missing` to `Partial`, which is what lifts the safeguards there,
  is now held, both while it is not recorded yet and when the write
  fails (`safeguards::shortfall`, `weaker`).
- B2: `admin status` `backend.protections` has the new `held_missing`,
  the reason when the safeguards hold a protection missing or partial.
  It is read from what the safeguards read, so it shows a probe that was
  not recorded and a record that cannot be read. `present` is then
  false. `ready` still reads the declarations, as deployments do.
  `decided_at` is the later of the instances and builds times. The CLI
  shows `held <reason>`.
- B3: the warning about a writable configuration file:
  - It walks each link of a chain, and the directories that hold each
    link.
  - When a file or directory cannot be read, it names it and says that
    whether the file can be changed is not known.
  - When the Hub's user is not in `/etc/passwd`, it says that its
    groups from NSS or its unit are not seen.
  - It is also given when a backend is found missing
    `distinct_identity`: `check` uses what its own probe found, and the
    start uses what the safeguards read.
  - `writable_config_warning` takes the names of those backends.
  - The docs say that POSIX ACLs are not read.
- B4: `check` adds a line when its own probe finds present what the Hub
  recorded missing: the running Hub keeps it missing until it is
  restarted.

### Stage 4, piece 4.3-E: changed after the review of its second fixes

- The address rules also deny `fd00:ec2::23` (the AWS EKS Pod Identity
  Agent, which hands out credentials) and `fd00:a9fe:a9fe::1` (the
  Akamai/Linode Metadata service), each from its provider's own
  documentation. Scaleway's `fd00:42::42` is left out: only a third
  party's documentation names it; `docs/podman.md` says so.
- The allow-list check fails closed: awk's own status is checked, and
  its last line must say that it read the whole list.
- `SECCOMP_MEANING` refuses a filter with any rule written with the
  singular `name`; `scripts/seccomp.sh --check` also shows that it
  refuses seven filters it must refuse.
- `check_run_root_mount` takes the bytes of mountinfo (a mount point
  elsewhere whose name is not UTF-8 no longer stops it) and refuses a
  file system that is also mounted at another point, such as a bind of
  the host's `/run`. Its first argument is now `&[u8]`.
- Every transient unit the scripts start as the runtime user, and the
  recovery command, carries `IPAddressDeny=any` and
  `RuntimeMaxSec=600`; the recovery also `--collect`.
- The undo stops the manager of every user id whose set-up drop-ins it
  removes, also when the user is gone.
- The runtime root's preflight compares the live mount's options with
  what the set-up wants and refuses a drop-in of the mount unit; step 12
  prints the options as mounted.
- `job_package` reads one plain owner from `dpkg-query` or `rpm`, and
  takes anything else as no package.
- `check_apart` is public, for the kind's check at start.
- The research script: RQ5 must agree with the mount about user quotas;
  N6-session takes "no route" to the metadata address as its own result
  (new N6-session-noroute); N6-allow-reach and N6-jobs-after are
  PASS/FAIL.
- `docs/podman.md`: what a terminal descriptor would give the runtime
  user (not `TIOCSTI`); on Azure without a local resolver Podman's pulls
  fail too; an allow list on the manager's own unit opens nothing.

### Stage 4: after the third research run on a real Podman

- The libpod fixtures are recorded again from Podman 4.9.3, now with a
  maintenance container: its create (accepted, no warning) and its
  `inspect`. The masks are reported as `ro,nosuid,nodev,noexec,mode=0755,
  size=65536,rprivate`, as the comparison assumed.
- `drift`: a container that was only created has no annotations; Podman
  adds its own two at the first start. The comparison, which the kind
  makes between create and start, expects none there and exactly the two
  once the container was started. The set-up's own annotation is not in
  the comparison yet.
- The research script: a session's connection to a denied address that
  times out counts as denied (the kernel drops the packets), with the
  control before it; the set-up's state file is one of the set-up's own
  files in the comparison of the package's paths.

### A run's time limit across a stop of the Hub: the flaky end-to-end test

The test `a_run_longer_than_its_time_limit_is_ended_also_when_the_hub_is_stopped_during_it`
failed now and then on hosted CI, on the `process` and the `systemd`
backends: the run was never recorded `timed_out`.

- Cause: the scheduler records a run as `running` before the backend is
  asked to start it. The test stopped the Hub as soon as the API said
  `running`. When the Hub stopped in that moment, no process or unit was
  ever started, and the next Hub, finding neither a unit nor a result,
  recorded the run `lost`, not `timed_out`. The run's time limit played no
  part.
- The test now waits until the run's log has the script's own line before
  it stops the Hub. Its waits for a run's state fail at once, with the run,
  when the run ends in another state.
- A run that a Hub took up at its start and found gone has a message that
  names both causes: the Hub stopped before the run's unit was started, or
  the host restarted. `docs/jobs.md` and `run.lost` in
  `docs/troubleshooting.md` say so.
- New test of the deployer: `a_run_whose_start_a_stopped_hub_cut_off_is_recorded_as_lost`.
- After this change, the test still failed once in 110 runs on the
  `process` backend: the run had written its line, and the next Hub still
  recorded it `lost`. That cause is not decided. For the next failure the
  test prints what the run left before the Hub starts again (the
  backend's record of the process, any result, and whether the process
  is still there), and the Hub logs a warning when a run it took up at
  its start is gone and left no result.
- The `process` backend: when the next Hub ends a run at its time limit,
  that end is the answer even if the record of it cannot be written, and
  the record is written even when the killed process is slow to go.
  Before, a later look found the process gone and no result, and the run
  was recorded `lost`. New test:
  `a_run_ended_at_its_time_limit_is_timed_out_also_when_its_result_cannot_be_written`.
- On the `systemd` backend, a run that exited 1 was once recorded `lost`
  on hosted CI (`a_failed_run_is_tried_once_more_and_a_timed_out_run_is_not`).
  The cause is not decided; the run's message, which names the path that
  ended it, was not printed. Now: that test and the others that wait for
  a run's end print the run and the Hub's log when the end differs; the
  Hub logs a warning with the message whenever it records a run `lost`;
  the helper logs what systemd said of a run's unit (state, exit status,
  signal, memory kill) whenever it answers that the run is lost or was
  not set up; and the host jobs print every helper record that has a
  message, not only the last 200 lines of the log.

### Stage 4, piece 4.3-M: the recorder for C123(1) and C122(9)

- `tests/research/record-podman-fixtures.sh` records the `inspect` of an
  instance and of a maintenance container at `created`, after
  `POST /containers/{id}/init` (`initialized`) and once started; the same
  three for a maintenance container under the set-up's configuration
  file (the text step 9 of the printed set-up writes, taken from the
  Hub's source, with the service started as the set-up's drop-in starts
  `podman.service`); and the same three for a container with a default
  mount of the runtime user's `mounts.conf`, with a control from inside.
  New files: `inspect-created.json`, `init.json`,
  `inspect-initialized.json`, `inspect-maint-initialized.json`,
  `inspect-maint-started.json`, `inspect-maint-conf-created.json`,
  `inspect-maint-conf-initialized.json`, `inspect-maint-conf-started.json`,
  `inspect-default-mount-created.json`,
  `inspect-default-mount-initialized.json` and
  `inspect-default-mount-started.json`.
- The recorder checks what C122(8) records (each mask as reported, the
  category beneath the mask, no warning, the image's content kept out)
  and fails with exit 1, naming the step and the line, and prints no
  block of fixtures when a check fails.
- The kernel's release, its build string and the host's names are
  replaced by placeholders in every answer, and the answers are searched
  for the runner's addresses, interface names, host names and user
  names; a find fails the recorder (C123(9)).
- `tests/research/podman-step0b.sh`: N6-session counts a time-out of the
  metadata address as denied only when the session's control reached that
  address without the rules and the denied `sec4` timed out in the same
  session; otherwise it says so (`N6-session-imds INFO`) and does not
  count it.

### Stage 4, piece 4.0-C: changed after its fourth review

Builds in place, as decision C121(7) says.

- The clean-up of a cut-off build acts only for its own build. It does
  nothing once the key's note names another build, which can be a newer
  one that was cut off in turn. That build's own clean-up, or the next
  build of the key, discards it by the note's id. Before, an older
  build's late clean-up discarded the newer build's tree with its own id,
  and the newer build's leftovers on the helper stayed (R2).
- The hold that keeps starts from an environment waiting is now carried
  by the check of a build in place (`ReplaceCheck::holding`,
  `EnvironmentHold`). The builder takes it over when it moves the
  environment aside, and lets it go only once the new environment is
  finished or the earlier one is back. This is also the case when a task
  does that after a cancel, as under `systemd`. Before, the hold went with
  the deployment, while the earlier environment was still being put back
  (R1). `Backends::hold_environment` now returns an `EnvironmentHold`.
- A build in place without a check of what uses the environment is
  refused, and nothing is moved. Only the deployment's restore asks for
  a build, and it gives a check whenever the environment was built for
  another platform. A spec from `plan` has none, so a call that found no
  such environment before the key's lock, for example one whose key has
  no recorded backend, is refused instead of building unchecked (R3).
- A deployment that waited for the hold asks again whether the
  environment still needs a build. When the build it waited for made the
  environment this platform's, it reuses it, instead of being refused
  because of a start that waited behind it (R4).
- What a cut-off build left under a key is put right before the key is
  removed by the retention (`Environments::heal`), and at the Hub's start
  for every key with a note of a build or an earlier environment set
  aside (`Environments::heal_all`, `Backends::heal_environments`, called
  by `recover`). Under `systemd` the helper discards what is still the
  build's. A key that is never deployed again no longer keeps the
  build's tree, its note or its id. The removal now takes the environment
  at the key's place first and the one set aside after it, so that a
  removal that stops half-way never brings an earlier environment back
  (R6).
- The deployment of a rebuild whose space could not be stored with it is
  found by the order of the ids, not of the times: after the rebuild and
  before the next one. Ids are made in order by one process, also in the
  same millisecond and when the wall clock steps back. Before, a
  deployment made in the same millisecond as the next rebuild was missed
  (R5).
- Tests (R7 and the above):
  - `a_build_in_place_moves_nothing_without_a_check_that_passes`,
    `the_hold_of_a_cancelled_build_in_place_lasts_until_the_earlier_one_is_back`,
    `a_late_clean_up_of_an_older_build_leaves_a_newer_one_alone` and
    `what_a_stop_left_under_a_key_not_built_again_is_put_right_at_start`
    (`env/mod.rs`, on the real builder, with a runner whose discard waits
    as the helper's does);
  - `cut_off_builds_are_put_right_before_a_removal_and_at_start`
    (`tests/set.rs`);
  - `a_deployment_that_waited_for_a_build_in_place_reuses_what_it_built`,
    `a_build_in_place_cut_off_by_a_stop_is_put_right_at_the_next_start`
    and `rebuilds_in_one_millisecond_are_each_given_their_own_deployment`
    (`crates/openseat-deploy/tests/rebuild.rs`).

### Stage 4, piece 4.3-J: changed after its third review

- New packaged unit `openseat-helper-accounts.service` (C121(1)): a
  oneshot without default dependencies, after the local file systems and
  `systemd-tmpfiles-setup.service`, before and wanted by
  `sysinit.target`. It runs the new mode `openseat-helper
  restore-accounts`, which writes the account of every id the helper's
  data holds into `/run/userdb` and exits, with the same checks as the
  helper's own start. The package installs and enables it, and disables
  it on removal.
- An id that systemd gave to a dynamic user before the accounts were
  written again is no longer only logged: every space whose data holds it
  is marked with a root-owned `spaces/<space>/held`, and nothing of the
  space starts until the operator has removed it
  ([troubleshooting.md](docs/troubleshooting.md), "A space's id is a
  dynamic user's").
- Before it starts an instance, a run or a build of a space, the helper
  checks the space's id (C121(2)): a start is refused while the id is in
  systemd's directory of dynamic users, or while a process whose control
  group is not one of the space's own units runs as it. The refusal names
  the id and what holds it.
- `getent` runs in a process group of its own; at the time limit the
  group is killed and its pipe closed. At most 1 MiB of its answer is
  read, and an exit status other than 0 or 2 refuses the choice of an id
  (C121(4)). The `systemd` kind's note, which `openseat-hub check`, the
  start and the backends' status show, warns when `/etc/nsswitch.conf`
  names a `passwd` or `group` source the helper's unit, which has no
  network, may not reach (`name_service_warning`).
- The records of the accounts in `/run/userdb` are 0644 and the directory,
  when the helper makes it, 0755, whatever the umask: under the units'
  `UMask=0077` they were 0600, and a process of a unit could not look up
  its own account where `systemd-userdbd` is not running. A record of the
  right content and another mode is written again.
- The `systemd` kind sends `prepare_space` and `remove_space` in protocol
  version 4, where the helper can answer `busy`, and asks a helper of an
  earlier release again in the oldest version that has them. The helper
  answers `busy` only in version 4: a request of an earlier version gets
  a refusal (C121(5)). A unit that is stopping (`deactivating`, which
  systemd shows with its stop job) with processes of the space's user
  left in its control group is `busy`; a process in no unit or in
  another unit is a refusal. Once a space has been busy for five minutes,
  the answer says since when (UTC) and for how many seconds, after what
  holds it.
- Once a hand-over or a take has renamed the data, it never answers
  `refused`: what stops it is `failed`, with the reason, and the same
  request asked again finishes it (C121(6)). `busy` stays `busy`.
- Documentation: a range outside systemd's is recommended for a new
  installation ([configuration.md](docs/configuration.md),
  [platforms.md](docs/platforms.md)); what the helper does not see (a
  name service that asks a server itself) is said there too.
- New host tests: systemd asked for dynamic users many times after the
  helper chose an id never gives it, and `getent passwd` answers the
  helper's account from another process; the packaged early unit loads,
  is ordered before `sysinit.target` and writes the accounts; a run
  cannot reach the kernel's keyrings.
- Changed tests: a unit that appears during a hand-over's walk now makes
  the hand-over answer `failed`, not `refused`; a removal or preparation
  during a move is `busy` in version 4 and refused in version 1, where
  it was `busy` in both; the test of the helper's own accounts now also
  shows that a foreign account holds its id.

### Stage 4, piece 4.3-D: configuration, store and shapes of the `podman` kind

- The configuration knows the kind `podman` and its table
  `[backends.podman]`: `socket`, `runtime_user`, `space_uids`,
  `build_uids`, `api_timeout` and `accept_version`, with the defaults of
  the set-up (`openseat_types::podman`). At start the Hub refuses a second
  `podman` entry, the table on an entry of another kind, ranges outside 1
  to 65,535, ranges that overlap, a space range of more than 50,001 ids or
  a build range of more than 1,000 (the set-up's runtime directories are
  sized for that many), a build range smaller than `builds.concurrent`,
  a `podman` entry without an `[[images]]` entry, and an entry whose
  containers can exceed 936, the most the Hub lists from Podman at once:
  2 × (`limits.host_instances` + `limits.concurrent_runs` +
  `builds.concurrent`) + 32 (C116(3)). The message names each term.
- `[[images]]`: `name`, `reference`, `python`, `r`, `tools` and
  `r_platform`, checked at start. A Hub whose only real backend is
  `podman` needs no interpreters of its own host. `hub.example.toml` has a
  commented `podman` entry and one image.
- A Hub with a `podman` entry does not start yet: the kinds' factory
  refuses it ("built in 4.3-F"). `kinds::make` takes the records of
  backends after `slots`.
- `openseat-hub containers setup --print` and `containers recover
  --print` take the socket, the runtime user and `accept_version` from the
  configuration's `podman` entry, and the defaults without one
  (`containers::Settings::from_config(&PodmanConfig)`, `Settings::of_hub`).
- Migration 18 (SQLite and PostgreSQL): `spaces.container_uid` with a
  unique index, `versions.image_id`, and the table `images`. A space's
  container-side id is the lowest free one of a range, kept for the space,
  and free again when the space is deleted; on PostgreSQL two allocations
  at once are kept apart by an advisory key. The store has
  `SpaceRepo::container_uid`, `SpaceRepo::allocate_container_uid` and the
  new `ImageRepo` (`record_image`, `images`, `image`, `image_use`).
- `InstanceSpec`, `RunSpec` and `EnvironmentSpec` have `image`. A spec
  without one serialises as before, so spec hashes are unchanged, and an
  environment key has the part `platform.image` only when there is an
  image: the keys of `systemd` and `process` are unchanged. Tests pin the
  keys and the specs of stage 3d byte for byte.
- The interface gains `DynBackend::images()` (empty by default),
  `Environments::plan_on_image` (unsupported by default),
  `Backends::images` and `Backends::plan_on_image`, and
  `Records::container_uid` and `Records::allocate_container_uid`
  (unsupported by default; kept by the store and in memory).
- Six error codes: `backend.image_unknown`, `backend.image_unusable`,
  `backend.image_missing`, `backend.runtime_unavailable`,
  `backend.runtime_refused` and `backend.uids_exhausted`. One route,
  `GET /api/v1/admin/images`, which answers `501` until piece 4.3-I.
  A space shows `container_uid`, a version and a deployment `image`, and a
  space's detail may be `image_missing`. `RebuildRequest.image` is refused
  with `400` until piece 4.3-I.
- Changed tests: `podman` is no longer a kind of a later stage, and
  `image_missing` no longer a detail of a newer Hub; the tests that read
  them as unknown now use a name no stage has. The counts of error codes
  (136), routes (91), tables (49) and migrations (18) follow the piece.

### Stage 4, piece 4.3-D: changed after its review

- A container-side id outlives its space's row (C125(1)). Ids have a
  table of their own, `container_uids` (id, space, state); migration 18 is
  changed in place on both databases and `spaces.container_uid` is gone.
  Deleting a space moves its id to "being released" in the same
  transaction; such an id is given to nobody, and `container_uid` still
  answers it, until `SpaceRepo::release_container_uid`. It is released
  where a row of remains for the deleted space's data ends because the
  data is gone, once no such row of the space is left on any backend
  (C126(7)); a release that fails keeps the row, and the housekeeping
  tries both again. A space that lives keeps its id when the data a move
  left is removed. The housekeeping also releases the id of a deleted
  space with no row of remains for its data left, such as one whose last
  row ended because its backend is no longer configured.
  `SpaceRepo::container_uids` lists every id held. `Records` carries both
  (`release_container_uid`, `container_uids`), over the store and in
  memory.
- An id is returned only inside the range asked for; a space's own id
  outside it is refused naming the space (`backend.runtime_refused`).
  `openseat_types::podman::check_stored_uids` is the check the kind makes
  at start. The ranges may not hold 0 to 999 or 65,534 (C125(2)).
- One set of rules for a `podman` entry (C125(3)): the configuration and
  the printed set-up call the same functions of `openseat_types::podman`
  (`check_settings`, `check_apart_as_written`). A runtime user that is
  root, `openseat` or `nobody`, a rootful socket, a path with `..` and a
  Hub directory inside the kind's are refused when the file is read. An
  image reference must have one of the documented forms and carries no
  credentials. `containers setup --print` and `containers recover
  --print` take `--backend <name>`, and ask for it with two `podman`
  entries.
- The image is part of the spec hash when a spec has one; a spec without
  one hashes as before, pinned by a test (C125(4)). An environment built
  in an image is planned with `EnvBuilder::plan_in_image`, which writes
  the one id into the key and the spec, and its row records `image_id`.
  `ImageUse` names its backend, and `Backends::plan_on_image` refuses an
  image of another backend (`backend.mismatch`).
- `openseat-hub check` reads the backends' records from the data
  directory's SQLite database, read-only, and holds the stored ids against
  the ranges; without a database it says they were not checked.
  `MemoryRecords` answers as the store does (C125(5)).
- Image rows are keyed by backend and image id, their state is
  `StoredImageState` (usable or unusable: an unknown state cannot be
  stored), they go with their backend's entry, and
  `ImageRepo::forget_images` removes those nothing refers to once the
  image is gone from the host. `versions.image_id` and
  `environments.image_id` are indexed (C125(6)).
- At most 16 `[[images]]`; every container the kind makes counts in the
  cap, and the checks of images at start run one at a time (C125(7)).
- `GET /api/v1/admin/images` answers `501` with the new code
  `request.not_built`, after the authorisation check; a space's
  `container_uid` is shown to administrators only; the text of
  `backend.uids_exhausted` says what to change; the CLI's client has the
  route's call (C125(8)).
- Counts: routes 91, tables 51, migrations 19. The error codes are
  counted once, after the joins, in the section of 4.1-E's fifth review.

### After the review of the run-state fixes

- The `systemd` backend: a run whose unit failed before it wrote its
  result is answered from systemd's own record of the run's program
  (C123(2)). An exit status is `failed` with that status, a signal is
  `failed` without one; only a status systemd gives for one of its own
  set-up steps (200 to 243), or no status at all, is a run that was not
  set up, and its message names the step. Before, every such run was
  "not set up" and recorded `lost`, also one whose program had exited 1.
  The status is the main program's (`ExecMainStatus`), never that of the
  step that writes the result. New test:
  `a_run_that_left_no_result_is_answered_from_systemds_record_of_its_program`.
- A run's unit has ten seconds to stop (`TimeoutStopUSec`), not the two
  of an instance (C123(3)). systemd uses that time for the wait from
  SIGTERM to SIGKILL when a run is stopped or reaches its time limit, and
  for the step that writes the run's result, which two seconds could cut
  off on a busy host. Instances and other units keep theirs. The helper
  waits up to 25 seconds, not 15, for a unit it told systemd to stop.
  The helper's log line for a run that left no result now has systemd's
  own `Result` word and how the stop-post step ended. New tests:
  `a_run_has_ten_seconds_to_stop_and_an_instance_keeps_two`,
  `the_stop_post_steps_end_is_read_from_its_last_command`.
- A run that a Hub took up at its start and found gone says what is known
  (C123(4)): "the Hub stopped before the run was started" only when its
  backend has no record of being asked to start it (the helper's record
  of the start; the `process` backend's record of the process), and
  otherwise that the run was started and is gone. Backends answer this
  with the new `run_was_started`. Tests: the deployer's
  `a_run_whose_start_a_stopped_hub_cut_off_is_recorded_as_lost` and
  `a_run_that_was_lost_with_its_host_is_recorded_as_lost`, and
  `whether_the_helper_was_asked_to_start_a_run_is_read_from_its_record`.
- The `process` backend's answer for a run past its time limit is the
  same at every later look of the backend object that ended it, also when
  the record of the end could not be written (C123(5)). No record of an
  end is written while the process it could not kill still lives: that
  look is an error, and the first look that finds the process gone
  records the end at the time limit. Tests:
  `a_run_ended_at_its_time_limit_is_timed_out_also_when_its_result_cannot_be_written`
  (now also the later looks) and
  `no_end_is_recorded_for_a_run_whose_process_outlived_its_kill`.

### Stage 4, piece 4.3-M: changed after its second review

- Maintenance containers left over are counted also when the Hub did not
  leave them in this process: at the start and in housekeeping, a
  container that cannot be deleted is counted, and while its state says it
  may run, the trees it mounts are busy (every tree of the kind when the
  list names none). `list` now reads each container's mounts.
- An operation whose future is dropped after its create counts its
  container: as one that may run, its tree busy, once it is made; as one
  that never ran while its create is under way. An operation directory a
  dropped crossing keeps is named in the housekeeping's answer
  (`Started.dropped`).
- The bound of eight counts the containers left and the operations under
  way together, so it holds for operations admitted at the same time, and
  at most eight maintenance containers run. The eight come out of the
  entry's reserve of 32 containers (`maint::CONTAINER_RESERVE`); the other
  24 (`maint::OTHER_RESERVE`) are for probes and self-tests, which 4.3-F
  keeps within that number.
- The Hub's bounded removal counts passes over each directory, a number
  of directories and a time, per removal (`walk::Bound::within`). After a
  refused archive, what was unpacked into the Hub's own directory is
  emptied within the archive's own count of entries.
- An operation directory the Hub cannot empty (a subdirectory the runtime
  user made and closed) is handed to a maintenance container at the start
  and in housekeeping: the Hub opens it to the runtime's group again, a
  `shim maint clear` with only that directory mounted empties it, and the
  Hub removes it (`Started.by_maintenance`).
- `remove_space` takes the space's container-side id. It checks the form
  of every name first, removes a run, the space's data directory and its
  bundles only when `check-dir` finds them the space's (or the runtime
  user's), refuses one of another id (`MaintError::NotOwned`) without
  removing it, and its `Ok` says what it covered (`SpaceRemoved`).
- `shim maint check-dir` exits 3 when nothing is there, 1 when something
  else is there, and 0 when it is there as asked.
- The client has a sixteenth call, `POST /containers/{id}/init`, with the
  answers and errors of `start`.
- The comparison happens after `init` (C123(1)). The fourth research run
  recorded Podman 4.9.3: `init` adds Podman's two annotations and the
  variables `HOME` and `HOSTNAME`, and only the state changes after it. A
  maintenance container is now created, initialised, inspected, compared
  and then started. `drift::differences` takes whether the host has the
  set-up: then the set-up's annotation is required beside Podman's two. It
  requires `HOME` and `HOSTNAME` as recorded, and reports a container in
  any state but `initialized`, `running` or `exited` by its state alone.
  A mount that `mounts.conf` or a hook adds shows in no inspect answer, in
  any state; `drift::UNSEEN` says what covers it.
- The fixtures of Podman 4.9.3 are those of the fourth research run, with
  eleven new files.
- New tests: `a_left_over_that_cannot_be_deleted_is_counted_across_a_restart`,
  `an_operation_dropped_after_its_create_counts_its_container`,
  `operations_under_way_count_against_the_bound`,
  `an_operation_directory_the_hub_cannot_empty_is_handed_to_maintenance`,
  `remove_space_removes_only_what_is_the_spaces`,
  `a_refused_init_is_deleted_and_never_started`,
  `a_container_is_compared_once_initialised_never_only_created`,
  `the_set_ups_canary_is_required_exactly_where_the_host_has_the_set_up`,
  `a_default_mount_is_in_no_answer_which_is_why_the_start_check_exists`
  and, in the shim, `a_removal_bound_counts_passes_per_directory_and_directories`.
  The test of a filling operation directory checks that its bound ended
  the removal, stops its writers at once, and no longer depends on the
  housekeeping's removal finishing within the same time.

### Stage 4, piece 4.1-E: changed after its third review

These changes follow C122 and C124(8).

- On the way forward, a `busy` answer to the check that the target is
  empty, to its preparation, to the hand-over or to the take is asked
  again with the pauses of a move (1, 5, 15, 60 seconds, then every
  minute). A move is undone only for a final answer.
- A deletion that gives up while a move's deployment runs changes
  nothing: it cancels that deployment only once it holds the move's
  gate. `openseat_deploy::Running` has a new field, `moving`.
- `openseat admin status` names a held move from the moment it is held,
  with the time since which the space is stopped, also before a step
  failed.
- Deleting a space asks again, for up to a minute, while a backend
  answers `busy`. The data of a space without a move is removed before
  its records; when that fails, the space stays, stopped, and the
  deletion says why. When the data of a moved space cannot be removed on
  a backend or with the Hub's user, the deletion says what is left and
  where, and the move's row keeps it: state `deploying`, phase `left:`
  and the backends (`openseat_deploy::moving::LEFT`). The housekeeping
  tries again until it is gone (`RetentionReport::deleted_data` counts
  those removed), `openseat admin status` names it, and a second deletion
  reports what is still left. No store change and no migration.
- The fake backend answers `busy` a given number of times
  (`busy_times`), cuts a take after its rename (`cut_take`), refuses a
  hand-over after its walk also on its first try, and can fail
  `remove_space` (`set_remove_space_error`). Its check that a directory
  is empty and its preparation refuse while a space is half taken, as
  the helper does.

### Stage 4, piece 4.1-E: changed after its fourth review

These changes follow C126.

- A new table, `remains` (migration `0019_remains.sql`, SQLite and
  Postgres), holds one row for each thing a deletion or a move still has
  to remove: a space's data on a backend, a private environment, or the
  Hub's own files of a deleted space (held archives, outputs, bundles).
  The store has a new trait, `RemainsRepo`: `delete_space_leaving`,
  `insert_remain`, `list_remains`, `remains_of`, `note_remain_try`,
  `delete_remain` and `update_rebuild_space_towards`. The column
  `rebuild_spaces.held_since` keeps since when a move holds its space;
  `openseat admin status` says that time, not the time of the last start.
- A deletion makes all its refusals first: it reads the space, its move,
  its environments, its logs and its earlier rows, and only then cancels
  its deployments. Then one step of the store deletes the space's
  records, writes the event `space.deleted` and writes the rows. Only
  after that is each thing removed, each on its own, and its row deleted
  once it is gone; one failure keeps none of the others. A refused or
  cut-off deletion changes nothing on the backends. The deletion answers
  that the space was deleted also when things wait, with how many and what
  (`openseat_deploy::Deleted`); the API answers `200` with `SpaceDeleted`
  (`remains`, `message`) then, `204` otherwise, and `openseat delete`
  prints it. A second deletion answers `404`. The phase `left:` of a
  move's row, `openseat_deploy::moving::LEFT` and
  `RetentionReport::deleted_data` are gone; the report counts `remains`.
- A move that cannot remove the space's data on the backend it leaves
  writes a row: on its old backend when it ends, on its new backend when
  it is undone. That data is removed only while nothing names the backend
  for the space; a move towards the backend ends the row in the write of
  its phase.
- The housekeeping and the start work on the rows: at most 20 a pass, the
  one tried longest ago first, the failures in the report. A row whose
  backend is no longer configured is dropped, with the event
  `space.remains_dropped`. `openseat admin status` names each row with
  its time, tries and error.
- On the way forward of a move, `busy` is asked again for five minutes,
  each answer noted in the rebuild's row of the space; then the move is
  undone. In the earlier round it was asked again without end.
- Ending a deleted space's runs waits for each run's end, without a time
  limit, as the cancel of its deployments does.
- `Deployer::release_space_id` is where the id a space's data had on a
  backend is let go once the data is removed there (C126(7)); it does
  nothing yet.
- The fake backend answers `failed` for a first hand-over refused after
  its walk, as the helper does, and answers `busy` for the preparation of
  the destination (`busy_times("prepare_space")`).
- Tests: the conformance tests `a_deletion_leaves_its_rows_in_one_step`
  and `a_move_towards_a_backend_ends_its_remains_there`; in
  `tests/moving.rs`, a deletion while a move builds (gate taken, source
  silent), a deletion cut off after its store step, a store error at each
  read before it, busy asked again and staying busy, the move's remains
  on both sides, and busy for five minutes; in `tests/retention.rs`, one
  environment that cannot be removed; `delete_says_what_could_not_be_removed_yet`
  for the command line.

### Stage 4, piece 4.1-E: changed after its fifth review

These changes follow C131.

- The store makes the rows of a deletion's private environments and of
  its files from the rows the deletion's own transaction deletes (both
  stores, `remains_of_cascade`): an environment stored while the
  deletion waited for a run has its row. The caller passes only the rows
  of the space's data. The row of the files names the ids of the space's
  deployments and runs (`remains.logs`, `RemainLogs`), and their logs are
  removed with the files; an error removing one is noted on that row.
- A deployment that builds a private environment and finds its space
  deleted removes what it built, or leaves a row for it.
- A move writes, in the store write of its first phase, a row for its
  target and a row for its source, and names its source in its own row
  (`rebuild_spaces.from_backend`, used after a restart). A finished move
  deletes the target's row and keeps the source's before it lets the
  space go, and removes what it left on the source under the gate. An
  undone move removes what it put on the target (only an empty directory
  before the hand-over; one with something in it keeps its row, with
  why) and ends the source's row in the write that ends its phase. A move
  whose rows cannot be written stays held, and is tried again.
  `update_rebuild_space_towards` is replaced by
  `update_rebuild_space_remains`, which writes and deletes rows with the
  phase in one transaction.
- A move towards a backend that has a row of the space removes what is
  there first and ends the row; while that fails, the move does not go
  on, and the try is noted on the row.
- Every look at a row is noted as a try, also when the row only waits
  (gate taken, the space's data still named, a backend not configured),
  and a pass takes the rows looked at longest ago first.
- A row whose backend is not configured is kept and named in
  `openseat admin status`; it is no longer dropped. The event
  `space.remains_dropped` is not written any more: no code removes a
  backend's own record yet.
- `admin status` says "more than 200" only when there are more rows than
  it names.
- A deletion's store step whose answer is lost is followed by a read of
  the space: when it is gone, the deletion goes on as for a step that
  went through (`Deployer::lose_the_next_deletion_answer` is the test
  seam).
- A deletion whose store step fails says how many runs it had ended and
  deployments it had cancelled before; those stay ended. The other reads
  before that step no longer read the logs; the step's transaction makes
  the rows.
- After its store step, a deletion tries its removals for ten seconds in
  all; what is not gone by then waits for the housekeeping.
  `openseat delete` waits up to ten minutes for the answer. An owner who
  is not an administrator is told what kind of thing is still being
  removed, without the Hub's paths and without `openseat admin status`;
  an administrator gets the full message (`Deleted::owner_message`).
- The store releases a deleted space's container-side id, and nothing
  else does (C132(1)): `RemainsRepo::delete_remain` of a `data` row
  deletes, in the same transaction, the space's row of `container_uids`
  when the space is gone, the id is being released and no `data` row of
  the space is left. A deletion of a row that fails, or finds none,
  releases nothing. On PostgreSQL the transaction locks the space's
  `container_uids` row first (`Kind::O`), so that two deletions of the
  last rows are one after the other. `SpaceRepo::release_container_uid`,
  `Records::release_container_uid`, `Deployer::release_space_id` and the
  housekeeping's release of ids without rows are gone; the in-memory
  records of `openseat-exec` have `end_last_data_row` for tests.
- `delete_space_leaving` writes a `data` row when the space holds an id
  and neither the caller nor an earlier row names its data: on the
  backend recorded for the space, or on no backend when none is recorded
  (a pass ends that row at once, and its end releases the id when it is
  the last). So an id being released always has a row of data.
- `SpaceRepo::delete_space` and `delete_space_cascade` refuse a space
  that holds a container-side id (`Invalid`); only `delete_space_leaving`
  deletes it.
- A row of a deleted space's data on a backend that is not configured is
  kept, and so is the space's id, over restarts and passes (C132(2)).
- Counts after the joins: error codes 139, routes 91, tables 51,
  migrations 19.
- Two removals of one row at a time are kept apart by the row, not by
  the space.
- Tests: the conformance tests `a_deletion_leaves_its_rows_in_one_step`
  (now with a run, a deployment and environments) and
  `a_move_writes_and_ends_its_rows_with_its_phase`; a new file
  `tests/remains.rs` (an environment stored while a deletion waits, a
  store error at each read with a run and a deployment under way, the
  store step failing after runs and deployments ended, a lost answer,
  the order of looks with more waiting rows than a pass takes, the ten
  seconds and the owner's message, a data row whose deletion releases
  the id and one whose failed deletion releases nothing, a deleted space
  without data, and a row on a backend that is not configured keeping
  the id over restarts and passes); the store's conformance test
  `a_deleted_space_s_id_is_held_until_it_is_released` on the store's
  release; in `tests/moving.rs`, a leftover
  on the target removed first, one that cannot be removed stopping the
  move, an undo before the hand-over that finds a directory that is not
  empty, and a move whose rows cannot be stored staying held.

### Stage 4, piece 4.3-J: changed after its fourth review

- A process the helper listed and that ended before it read its control
  group no longer refuses as "in no unit" (C124(7)). The helper keeps the
  start time of each listed process (field 22 of `/proc/<pid>/stat`) and
  reads it again before and after the control group: a process that is
  gone, whose pid now belongs to another process, or that is a zombie
  counts for nothing (`ids::Place::Gone`). What is left decides: the
  user's own settling units answer `busy`, a foreign process refuses. A
  zombie is skipped because it runs nothing and the kernel keeps showing
  the control group it ended in until it is reaped. A process whose
  control group cannot be read is still "in no unit".
- The early unit `openseat-helper-accounts.service` has
  `RemainAfterExit=yes`, so a later transaction that pulls
  `sysinit.target` does not run it again, and
  `RequiresMountsFor=/var/lib/openseat`, the packaged data directory; an
  installation with another `server.data_dir` adds a drop-in. It and the
  serving helper hold one lock file, `/run/userdb/.openseat-helper.lock`,
  while they write accounts (`users::lock_accounts`, taken by
  `Helper::lock` and by `restore-accounts`), and the temporary names of
  the records carry the process id and a counter. The documentation says
  what the unit does not cover (a data directory not mounted by
  `local-fs.target`, services without default dependencies that use
  dynamic users), that every start checks again, and to start the unit
  only while the helper is stopped.
- `getent`'s process group is ended while its leader is still a zombie:
  the helper sees the leader's end with `waitid(…, WNOWAIT)` and reaps it
  only after the group was killed (C124(10)). What the group left
  running when it answered is ended too.
- The host tests remove what they made also when they fail half way: a
  guard dropped at the end of each test stops the units it started,
  removes the unit file, the spaces and the accounts (C124(11)). The
  early unit's test removes its space and the account it restored also
  when it passes.
- `hidepid` (C124(12)): on a host whose `/proc` is mounted with
  `hidepid=` and `gid=<group>`, the helper (root, without
  `CAP_SYS_PTRACE`) cannot see other users' processes, and from this stage
  every start of a space is refused, as moves, new ids and removals were
  already. Before the upgrade add `SupplementaryGroups=<group>` in a
  drop-in for `openseat-helper.service` ([upgrade.md](docs/upgrade.md)).
  With `hidepid=` and no `gid=` nothing changes: the group that sees
  every process is then 0, the helper's. The refusal says so.
- Tests:
  - `a_process_that_ends_after_the_list_is_gone_not_in_no_unit`,
    `a_process_that_ends_while_its_control_group_is_read_is_gone`,
    `the_end_of_the_leader_is_seen_without_reaping_it` and
    `what_getent_leaves_running_is_ended_with_its_answer` (`ids.rs`, on a
    stand-in `/proc`);
  - `the_temporary_names_are_this_call_s_own` and
    `the_lock_on_the_accounts_waits_for_its_holder` (`users.rs`);
  - `a_zombie_of_the_space_s_id_holds_nothing` and
    `restoring_the_accounts_waits_for_the_helper_and_the_helper_for_it`
    (`tests/hostile.rs`);
  - the early unit's lines in `tests/packaging.rs`.

- A `systemd` run that left no result and whose program exited 0 or was
  ended by a signal at or after its time limit is `timed_out`: a program
  may catch the limit's signal and exit 0. The helper decides it from
  systemd's own times of the unit (`ActiveEnterTimestampMonotonic`,
  `ExecMainExitTimestampMonotonic`) against its `RuntimeMaxUSec`, never
  from the `Result` word, which says `timeout` also when the stop-post
  step ran out of time. A signal before the limit stays `failed`, a
  non-zero status stays `failed` with it. An exit 0 whose times systemd
  did not give is `failed` with no status, and the log line says which
  time was missing; the log line has the three times. In the earlier
  round both an exit 0 and a signal at the limit were `failed`. An exit 0
  before the limit is `succeeded` with status 0. New test:
  `the_time_limit_of_a_run_that_left_no_result_is_read_from_systemds_times`.
- Every end the helper answers from systemd's record (`succeeded`,
  `failed` with or without a status, `timed_out`, killed for memory) is
  first written as the run's result, with the function `run-ended` uses
  (a new temporary file in the result directory, no link followed, root's
  and mode 0600, renamed into place), but never over a result that is
  there: a result that is there is the answer. Before, the answer lasted
  only as long as systemd kept the failed unit, and `finish_run` resets
  it: a Hub that stopped between `finish_run` and recording the end, or a
  `finish_run` asked again, found the run `lost`, and a succeeded run's
  output, already handed over, was removed. The helper writes only into a
  result directory that is root's, closed to everyone else and holds the
  run's id; a result that cannot be written leaves the answer as it is,
  and the log says it will not survive a reset of the unit. "Not set up"
  and `lost` write nothing. New tests:
  `an_end_answered_without_a_result_is_the_same_after_the_unit_is_reset`,
  `an_end_whose_result_cannot_be_written_is_answered_all_the_same`,
  `each_end_answered_without_a_result_is_written_as_itself`, and
  `the_result_appears_whole` now also for a result that is there.

### Stage 4, piece 4.0-C: changed after its fifth review

Builds in place, as decision C124 (1) to (6) says.

- The wrapper the Hub puts around every backend now forwards the putting
  right of cut-off builds (`heal`, `heal_all`), the removal of an
  environment, `images` and `plan_on_image`. Before, it forwarded none of
  these, so in the real Hub nothing was put right at start, and the
  retention's removal of a key a build was cut off under failed every
  hour (C124(1)). The interfaces `Backend`, `DynBackend` and
  `Environments` no longer have default bodies: a wrapper or a kind that
  leaves out a method does not compile. Each kind, the fake and the test
  kinds now state their own answer (`plan_then_steps`, `no_images` and
  `cannot_resolve` give the common ones).
- `Environments::remove` is now asynchronous, and the environment builder
  does all of it under the key's lock, which a build of the key holds. It
  puts right first what a cut-off build left, with the kind's runner,
  then renames the environment to `envs/.removing-<key>` before it
  removes it. An earlier environment set aside is removed the same way
  once the new one is finished. So a removal that stops half-way never
  leaves part of a tree at the key's place to be believed finished, and
  never has a partly removed copy put back. What such a removal left goes
  with the next removal or heal of the key, and at start (C124(2)).
- When what a failed or cancelled build in place left cannot be put
  right, the hold that keeps starts waiting is kept. The clean-up tries
  again from a task, five times in all, with waits that double from one
  second. After the last try it writes the failure to the build's log
  for the operator and lets the hold go; the next deployment of the key,
  its removal or the Hub's next start tries again (C124(3)).
- A build in place without a check is refused with the new code
  `deploy.unchecked_replace` (the Hub's fault), not `deploy.interrupted`.
  There are now 137 error codes. The deployment now asks the backend that
  builds whether the environment was built for another platform, not the
  backend recorded for the key. At every start, an environment that still
  has no backend is given the default backend, in the same transaction as
  the rest of what a start records of the backends, in both stores; the
  pin of SQLite's SQL follows (C124(4)).
- The note of a build under way is written under a temporary name,
  synced, and renamed into place. A note that is empty or not understood
  is no longer taken for a build's own: the tree at the key's place is
  left as it is, and the heal fails with an error that says so, instead
  of discarding the tree under a new id (C124(5)).
- [upgrade.md](docs/upgrade.md) says what the deployment a rebuild names
  for a space can get wrong after a restart with the clock set back
  (C124(6)).
- Tests:
  - `the_wrapper_forwards_what_puts_cut_off_builds_right_and_the_images`
    (`crates/openseat-hub/src/hub_socket/backend.rs`);
  - `a_removal_waits_for_the_lock_of_a_build_of_its_key`,
    `a_removal_cut_off_half_way_is_never_believed_or_put_back`,
    `a_failed_heal_keeps_the_hold_until_the_earlier_one_is_back` and
    `a_note_that_is_not_understood_leaves_the_tree_and_is_reported`
    (`env/mod.rs`); `a_build_in_place_moves_nothing_without_a_check_that_passes`
    now checks the code;
  - `a_build_in_place_of_an_environment_recorded_nowhere_is_checked`
    (`crates/openseat-deploy/tests/rebuild.rs`);
  - `an_environment_with_no_backend_is_given_the_default_at_start`
    (`crates/openseat-hub/tests/backends.rs`).

### Stage 4, piece 4.3-M: changed after its third review

- A housekeeping that runs beside maintenance operations no longer
  forgets what they leave (C127(1)). A pass stops counting only the
  maintenance containers that were counted when it listed and that it
  then found gone. A container counted while the pass ran, or one the
  list showed but the pass skipped as under way, stays counted with its
  busy trees. A create that had no answer stays counted until a list made
  once the create's time limit (30 s) has passed still does not show it.
- `trees::remove_space` checks the space's data directory first
  (C127(2)). If something else is there, the call ends with
  `MaintError::NotOwned` before anything is removed; if the check fails,
  with that failure. A data directory that is not there lets the call go
  on. A runtime directory is emptied only when every entry in it is the
  space's id, with the new `shim maint clear <tree> <uid>`. The data
  directory is removed last. The test that expected the bundles to be
  removed after a `NotOwned` now expects nothing removed.
- `remove_space`'s `limit` is now the whole call's (C127(7)): each
  container waits at most what is left of it, and once nothing is left the
  call ends with the new `MaintError::OutOfTime`. All of a run's trees are
  checked by one container (the new `shim maint owns`).
- The checks of a space's trees look at the owner, the group and the
  type, never the mode (C127(3)): a space may `chmod` its own directories.
  `shim maint check-dir` now exits 0 as asked, 3 nothing there, 4
  something else there (not a directory, a link, another owner or
  group), 5 the right owner and group with another mode; 1 is only a
  failure of the check. Preparing a tree with another mode (5) sets the
  mode back with `mkdir`, which now takes a directory of the right owner
  and group and gives it the mode again. Something else there is
  `MaintError::NotOwned`; a failed check is `MaintError::Failed`.
- The clean of `transfer` skips the operation directories of crossings
  under way in this process, and changes the count of kept directories by
  what it found instead of overwriting it (C127(4)). `Cleaned.live` counts
  what it skipped.
- Only an operation that walks a tree (remove, clear, pack, unpack,
  finish a build) waits for a busy tree above, at or beneath what it acts
  on; one that only looks at or makes one name waits only for a busy tree
  at or above that name (C127(5)). What is busy is what the left container
  acts on, with its operation directory; after a restart it is read from
  the listed container's command (`ContainerSummary.command`), else its
  mounts. So one leftover no longer stops the categories at the start,
  nor other spaces' preparation and removal. `MaintError::Busy` is now
  `{ why, detail }`: `why`, which is shown, names only what the operation
  acts on; `detail` names the other container and its tree for the log.
- `trees::start` no longer fails when the categories are busy: it says
  why in the new `Started.categories`, and `trees::housekeeping` makes
  them later, once.
- Every create body names `HOME` (C127(6)): the working directory, and
  `/root` for maintenance (`spec::home_of`). `drift` expects the body's
  value; `drift::home_of` is gone, and `drift::ADDED_ENV` is only
  `HOSTNAME`. The two reference bodies (`create-instance.json`,
  `maint-body.json`) name it. The recorder checks, with an image whose
  user database gives the instance's id and root other homes, that
  Podman keeps the body's `HOME` for an instance and a maintenance
  container.
- Texts: `drift::NOT_COMPARED` says that nothing stands in on the
  operator's host until 4.3-F's establishment, and that its user-namespace
  attempt cannot tell the two filters apart where the host forbids user
  namespaces to everyone. `docs/platforms.md` says exactly which trees are
  checked against the space's id. `cross_in` and `cross_out` say that a
  half-unpacked tree, or a half-written `into`, is the caller's to remove.
- New tests: `a_housekeeping_overlapping_an_operation_keeps_its_leftover`,
  `a_housekeeping_during_a_crossing_leaves_its_directory`,
  `a_clean_keeps_what_was_counted_while_it_ran`,
  `a_lost_create_stays_counted_until_its_time_limit_has_passed`,
  `a_refused_archive_with_many_directories_leaves_its_directory_empty`,
  `a_leftover_beneath_one_name_stops_no_other`,
  `remove_space_ends_within_its_limit`, and in the shim
  `maint_owns_checks_owner_and_group_not_mode` and
  `maint_clear_of_an_owner_removes_only_that_owners`. The test of a
  dropped create now checks that it keeps nothing busy.

### Stage 4, piece 4.3-J: changed after its fifth review

Decision C128, points (8) to (12).

- A process is live while any of its threads is (C128(8)). The state in
  `/proc/<pid>/stat` is that of the first thread. When that thread has
  ended (`Z`) while others run, the helper reads the threads of
  `/proc/<pid>/task/` and takes the control group from a live one. Only
  a process with no live thread counts for nothing. When the thread it
  read ends meanwhile, it reads again, at most 8 times, and then
  refuses. Before, such a process was taken for gone, and a start of the
  space whose id it held went ahead.
- The files of `/proc` are read as bytes, and `stat` is parsed after its
  last `)` (C128(9)). A process whose name is not text is now listed;
  before, it was left out, and its id could be chosen for a new space.
  A listed process whose `status` or `stat` cannot be read for a reason
  other than that it is gone (`ENOENT`, `ESRCH`), or does not read as
  one, makes the list fail, and with it `free_ids`, the start check and
  `in_use`. One whose place cannot be read after the list is
  `ids::Place::Unknown`, which refuses and names it. With `hidepid=`,
  pid 1 is hidden too, so the earlier refusal, with what to change,
  comes first.
- `openseat-helper-accounts.service` is ordered after the local file
  systems only and requires no mount (C128(10)). `RequiresMountsFor=`
  is gone: with a data directory on a network mount it made an ordering
  cycle at boot, since such a mount comes after the network and so
  after `sysinit.target`. While `/var/lib/openseat` is empty (not
  mounted yet) the unit is skipped by `ConditionDirectoryNotEmpty=`,
  which is not a failure; the helper's own start writes the accounts.
  It has `TimeoutStartSec=90`. Another data directory needs a drop-in
  with the condition and `ReadWritePaths=` (`docs/platforms.md`).
- Every writer of the accounts takes the lock on them, the start paths
  too (`Helper::account`, which takes only the lock file;
  `account_held` with the helper's lock held), and waits for it at most
  10 seconds (`users::ACCOUNTS_LOCK_WAIT`, `Policy::accounts_lock_wait`),
  after which the request answers `busy` (C128(11)). `Helper::lock` now
  returns `Done<Locked>`; a probe's clean-up, which has no answer to
  give, uses `lock_even_if_busy`. `restore-accounts` waits as long and
  then reports that the lock was held. No dead-lock: the helper takes
  its mutex and then the file, `account()` and the early unit take the
  file alone, and nothing that holds the helper's lock takes the file
  again (`flock` belongs to the open file, so a second open in the same
  process would wait for the first).
- `getent`'s group is ended and its leader reaped also when the wait
  for the leader fails (C128(12)).
- Every host test of the helper cleans up through its `World`: when it
  is dropped, also after a failure, it stops the units the test asked
  the helper for, stops the units the test started itself and removes
  their unit files, then removes the spaces the test prepared and the
  accounts of its range (C128(12)). The separate guard of three tests
  is gone. The early unit's test also checks that the unit is skipped
  while the data directory is empty, and that it requires no mount.
- Tests:
  - `a_process_whose_first_thread_ended_is_live_while_another_runs`,
    `a_first_thread_that_ends_while_it_is_read_leaves_its_process_live`,
    `a_process_with_a_name_that_is_not_text_is_listed`,
    `a_process_that_cannot_be_read_is_not_skipped` and
    `a_failed_wait_for_getent_ends_its_group_and_reaps_it` (`ids.rs`);
  - `the_wait_for_the_lock_on_the_accounts_ends` (`users.rs`);
  - `a_process_whose_first_thread_ended_and_another_runs_holds_the_id`,
    `a_process_whose_name_is_not_text_holds_the_id`,
    `a_process_whose_state_cannot_be_read_refuses` and
    `a_start_waits_for_the_lock_on_the_accounts_and_then_answers_busy`
    (`tests/hostile.rs`). `a_zombie_of_the_space_s_id_holds_nothing`
    stays, for a real zombie;
  - the early unit's lines in `tests/packaging.rs`.

### Two tests about a stopped backend

- A Hub that takes up runs at its start and cannot read whether a run's
  backend is stopped now fails its start with the store's error. Before,
  the error read as "not stopped", and a run found going on a stopped
  backend went on with nothing to say so. New test:
  `a_start_that_cannot_read_whether_a_runs_backend_is_stopped_fails`.
- `a_run_found_going_on_a_stopped_backend_at_a_start_is_stopped` failed
  about once in a hundred runs on a loaded machine: the first Hub of the
  test, whose task goes on after it is dropped, was still in the run's
  start when the test stopped the backend, read the state once more after
  the start as the set does, and ended the run `failed` with
  `backend.stopped`; the next Hub found nothing to take up. The test now
  waits until the first Hub has looked at the run, which it does only once
  its start is over.
- `a_stopped_backend_runs_nothing_until_it_is_opened` looked for the
  `run.cancelled` event as soon as the run's state was `cancelled`. Events
  are queued after the state is stored and are never written with it, so
  the test now waits for the event.

### Stage 4, piece 4.3-J: changed after its sixth review

Decision C130, points (3) to (6).

- Every thread's ids count (C130(3)). `/proc/<pid>/status` shows the ids
  of the first thread only, and a thread can change its own ids with the
  raw system call. When a process has more than one thread (`Threads:`),
  or its first thread has ended, the helper also reads
  `/proc/<pid>/task/<tid>/status` of every other thread, and the process
  holds every id found there: for the choice of a free id, the start
  check and `in_use`. A thread that is gone holds nothing; one that
  cannot be read fails the list, as a process does. A process reaped
  while its threads are listed is gone, not unreadable (C130(6)).
- The lock file on the accounts is held only while accounts are read or
  written (C130(4)). `Helper::lock` is now the helper's mutex alone; the
  file is taken by `account()`, by `remove_account()`, for each id that
  `free_ids` writes (not while it asks the name service), and for the
  helper's own restore of the accounts at its start. A removal of a
  large space or the end of a build no longer makes the starts of other
  spaces answer "busy". The order is always the mutex first, then the
  file, and nothing that holds the file takes it again or waits for the
  mutex, so no thread waits on itself. Each holder notes in the lock
  file who it is and what it does; a writer that waits in vain says
  that the accounts are locked and what the holder noted, and names no
  unit. `finish_build` and a probe's clean-up, which have no "busy" to
  give, remove the account all the same when the file stays held, and
  log that. `lock_even_if_busy` is gone (`mutex()` is its plain form).
- The early unit runs when one of the directories that hold the stored
  ids (`spaces`, `builds`, `envs`, `moving` of the data directory) is
  not empty, and is skipped when all are (C130(5)). The condition on the
  data directory itself was never false on a packaged host, since the
  package's `tmpfiles.d` makes those directories. The unit's comments,
  `platforms.md` and `packaging/README.md` no longer say that the helper
  writes the accounts after the data directory's mount: nothing orders
  it so. The drop-in for another data directory names the four
  directories.
- `getent`'s first process is given 5 seconds to end after its group was
  killed; a process that does not end (an uninterruptible wait) is left
  unreaped and the failure says so, instead of holding the helper's lock
  for ever (C130(6)).
- The host tests use ids from 59000 to 60999, below the helper's default
  range, except the one test that needs an id systemd gives to dynamic
  users, and remove only the accounts written for them: those of the
  spaces and builds they prepared, and those they wrote themselves
  (C130(6)). The early unit's test models the mount point as tmpfiles.d
  leaves it: its directories made, and empty.
- Tests:
  - `a_thread_that_runs_as_another_id_holds_that_id` and
    `a_getent_that_does_not_end_when_killed_is_not_waited_for_without_end`
    (`ids.rs`); `the_wait_for_the_lock_on_the_accounts_ends` now also
    checks the holder's note (`users.rs`);
  - `a_thread_that_runs_as_the_space_s_id_holds_it` and
    `a_start_during_a_long_removal_of_another_space_is_not_busy`
    (`tests/hostile.rs`); `a_start_waits_for_the_lock_on_the_accounts_and_then_answers_busy`
    now checks the new message;
  - the early unit's conditions in `tests/packaging.rs`.

### Run states: changed after their second review (C128(1) to (7), (13))

- **The limit first (C128(1)).** Where the helper answers a run from
  systemd's record of its unit, an exit at or after the unit's time limit,
  by systemd's own times, is `timed_out` whatever its status or signal, a
  status from 200 to 243 included. Only then are the other answers
  decided. Before, a non-zero status at the limit stayed `failed`, and a
  `failed` run is tried again where a `timed_out` one is not: the same run
  had two ends, depending on whether the step that writes its result was
  cut off. Killed for memory, and no status at all, are as before. The
  line of `the_time_limit_of_a_run_that_left_no_result_is_read_from_systemds_times`
  that stated the opposite now states this, and the earlier entry's "a
  non-zero status stays `failed` with it" holds only before the limit.
- **"Not set up" is written too (C128(2)).** It is written as the run's
  result under the word `setup-failed`, which systemd never uses, with the
  exit status that names the step. It reads back as the same answer, with
  the same message. The earlier entry's "'Not set up' ... write nothing"
  no longer holds; `lost` still writes nothing.
- **An answer that could not be written keeps its record (C128(3)).** The
  helper still gives the answer, and `finish_run` then leaves the unit as
  it is: the next look reads systemd's record again and gives the same
  answer. The unit is reset once the result is written, or when the run is
  removed. A stop no longer resets a run's unit at all, so a unit that
  failed before its end was read keeps that end (before, a stop for a log
  over its limit erased the exit status). The unit of an instance or a
  build is reset by a stop as before.
- **One writer at a time (C128(4)).** Each result the helper writes has a
  temporary name of its own (`result.helper.<process>.<number>.tmp`).
  Before, two looks at one run at the same moment shared one name, and one
  could put the other's empty file in place. `run-ended` keeps its one
  name.
- **The end first, then the removal (C128(5)).** The runner stores a run's
  end before it asks the backend to remove the run, on every path: an end
  read from the backend, a start that failed, a run cancelled before its
  start, a run given up, a run without its context, and the render of an
  interrupted deployment. A Hub that stops between the two leaves a run
  that is over, and the existing sweep of `runs/` (`sweep_runs`, at every
  start and once an hour) removes what is left through the backend. When
  the end cannot be stored, the traces are kept for the next look. Before,
  the removal came first and deleted the helper's record of the start, so
  the next Hub called a run that had run "stopped before the run was
  started".
- **What the lost message says (C128(6)).** With a record of the start:
  "the backend was asked to start the run" (not "the run was started").
  Without one: "no record of its start was found" (not "the Hub stopped
  before the run was started"). The `process` kind writes its record (an
  empty file `asked` in the run's runtime directory) before it starts the
  program, and says that the record does not outlive a restart of the
  host.
- **The helper's wait for a stop (C128(7)).** The comment and
  `docs/jobs.md` now say what systemd does with a unit's stop time: one
  wait for each stage (SIGTERM, SIGKILL, the step after the stop, then
  SIGTERM and SIGKILL again), at most five stop times for a run (50
  seconds) and four for an instance or a build (8 seconds). The helper's
  wait is that and 5 seconds (`stop_wait` in the protocol types), no longer
  25 seconds for every unit. The Hub's client allows a stop its grace,
  that wait and its usual 30 seconds, so the helper's wait always runs out
  first. The instance path, where the helper cleans the runtime directory
  and takes the network down after the wait, now has 30 seconds for that
  instead of 5. The stop times themselves are unchanged.
- **A run of a stopped backend whose cancel failed at a start.** The start
  goes on, as before. The run is now cancelled again at each pass of the
  scheduler, about once a second, until the store records it, and
  `openseat admin status` lists it under `warnings` meanwhile (how often it
  was tried, and why the last try failed). Before, a failed cancel was one
  line in the log and the run went on on the stopped backend. The strays
  do not do this: they record a unit that may still run after the Hub
  stopped looking after it, not a run whose cancel is to be recorded.
  `ResumeReport` has a new list `uncancelled`.
- **A test that dropped a Hub too early.** `until_running` in
  `tests/jobs.rs` now also waits until the Hub has asked how the run is
  doing, which it does only once its start is over. Without that,
  `a_run_that_was_lost_with_its_host_is_recorded_as_lost` failed about one
  run in four here: the first Hub, still in the run's start when it was
  dropped, found the run gone and recorded the end itself, as a fresh run.
  `a_script_is_deployed_without_a_run_and_runs_when_asked` now waits for the
  removal, which comes after the end.
- New tests: in the helper,
  `each_answer_from_systemds_record_is_written_as_itself`,
  `two_writers_at_once_leave_one_whole_result` (`run.rs`),
  `a_stop_does_not_reset_a_run_unit_that_failed`,
  `the_wait_for_a_stop_covers_every_stage_of_it` (`systemd.rs`),
  `a_not_set_up_answer_is_the_same_after_the_unit_is_reset`,
  `nothing_is_written_into_a_result_directory_that_is_not_roots`,
  `a_result_is_never_written_into_another_runs_directory`,
  `a_stop_keeps_the_end_of_a_run_unit_that_failed` (`tests/hostile.rs`),
  and `an_end_whose_result_cannot_be_written_is_answered_all_the_same`
  extended to the unit that stays and the second look. In `openseat-exec`,
  `a_stop_is_given_more_than_the_helpers_wait` and
  `the_record_of_a_runs_start_comes_before_its_program`. In
  `openseat-deploy`,
  `a_hub_stopped_between_a_runs_end_and_its_removal_leaves_an_ended_run`
  and `a_run_of_a_stopped_backend_whose_cancel_failed_is_cancelled_again`.
  The owner check that `record_result` repeated on the descriptor
  `result_dir` had checked already is gone; the one in `result_dir` has
  its test.

### Stage 4, piece 4.3-M: changed after its fourth review

- `trees::remove_space` removes the space's data directory only when
  every earlier step of the same call succeeded (C130(1)). The data
  directory is what ties the space to its id; after a failure it stays,
  `SpaceRemoved::data` is `false`, and a repeat of the call finishes.
- A runtime directory that is already gone is covered, and no container
  is made for it: the Hub looks first, without following a link.
  `Maint::new` takes the host's path of `<RUN_ROOT>/i` (`Trees::run_i`)
  for that.
- `remove_space` accepts any duration as its limit; one too long for the
  clock (`Duration::MAX`) means no limit instead of a panic.
- The recorder's guard against facts of the runner no longer searches a
  user's name as a word, which also matched ordinary values (`ubuntu` as
  the distribution, `docker` in `docker.io`). It finds a user's name
  where one leaks: as a whole path component, before `@`, as a whole
  variable's value, or as the whole value of a key that names a user or
  an owner.
- New tests: `remove_space_keeps_its_data_directory_after_a_failure`,
  `remove_space_skips_a_runtime_directory_that_is_gone`. The test of the
  whole-call limit now reaches a second container, and passes
  `Duration::MAX`.

### Stage 4, piece 4.3-M: tests of the `podman` kind's file work that cannot hang

- `podman_maint.rs`: the fake runtime's writers, which keep adding files
  to an operation directory, waited for a head start of 20,000 files with
  no limit, on the test's only runtime thread. When the writers could not
  make that many files (a file system without room for them), the test
  never ended, and four writer threads kept running at full speed. The
  head start now has a limit (60 s) and does not block the runtime; a
  writer whose create fails stops and says why; writers stop after
  120 s whatever happens, and also when a test fails.
- The fake's work on an operation directory runs on a thread for
  blocking work, and its `maint clear` moves directories away instead of
  removing them one by one. On a slow file system the clear took longer
  than the create's time limit, and
  `an_operation_directory_the_hub_cannot_empty_is_handed_to_maintenance`
  failed under load. The code under test was right: it gave up at its
  limit and said so.
- Every test of the program has a hard limit (300 s). A test that does
  not end within it stops the test program with a message that names the
  test, so a fault fails the job instead of hanging it. The crossing of
  `a_crossing_whose_operation_directory_keeps_filling_ends_and_says_so`
  also has a limit of its own.

### Stage 4, piece 4.0-C: changed after its sixth review

Builds in place, as decision C129 (1) to (5) says.

- An environment whose earlier copy could not be put back after a build
  in its place failed or was cancelled is now held with no time limit
  (C129(1)). Before, the clean-up let the hold go after five tries, a
  few seconds in all (not the minutes the section above suggests), and
  wrote the failure to a deployment log that was already closed, so
  nobody saw it, and starts then ran from a half-removed tree. Now:
  - no start of an instance or a run, and no deployment, uses the key;
    each is refused with the code of the error the Hub met and a message
    that says the environment "is being put right", and why;
  - the Hub tries again at each start or deployment of the key, and in
    its housekeeping, which looks at held keys every 15 seconds; the
    pause before each try doubles from one second up to five minutes,
    and the tries never end;
  - the hold goes only when the earlier environment is back or the key
    was removed;
  - every failure, the first one too, is written to the Hub's log;
  - `openseat admin status` names each held key, its backend, its error,
    since when and how many tries failed (a `held:` line; the new field
    `environments_held` of the status);
  - a restart leads to the same state: what the heal at start could not
    put right is held in the same way, not believed.
  The clean-up after a failed or cancelled build no longer retries by
  itself; it tries once and hands the hold over.
- A removal of an environment by the clean-up and a deployment that takes
  the same key up no longer both go ahead (C129(2)). The removal reads,
  under the key's lock, whether the row is still the one it marked for
  removal. A deployment reads, under the same lock and before the builder
  looks at the files, whether the row is being removed or was removed: a
  row marked for removal is `building` again, a row removed is stored
  again, and the builder builds the key anew when its files are gone.
  `Environments::remove` takes the clean-up's check
  (`still_unused`), and `EnvironmentSpec` has the deployment's
  (`taking_up`). The builder no longer looks at the files before it
  takes the lock.
- A note of a build that is not understood has its own code,
  `restore.build_note_unknown` (the operator's fault), not
  `instance.lost` (C129(3)). There are now 139 error codes. The key is
  held and named in `admin status` until an operator clears it;
  [troubleshooting.md](docs/troubleshooting.md#restorebuild_note_unknown)
  says what to remove on each kind. The clean-up goes on with the other
  keys when one cannot be removed; that key stays marked, is written to
  the log, and is tried again at the next clean-up.
- Smaller points (C129(4)):
  - large trees (the unfinished tree, what an earlier removal left, the
    earlier environment once the new one is finished) are removed off
    the runtime's threads;
  - a removal whose caller goes away keeps the key's lock until the
    files are gone, and a removal finds a file already gone without
    failing;
  - the environments given the default backend at a start, because they
    had none, are written to the log and stored as an event
    `backend.assigned` with `environments`, in both stores; the pin of
    SQLite's SQL follows;
  - a run whose backend's state is not known is treated as stopped when
    runs are taken up at start, as elsewhere.
- Tests:
  - `a_heal_that_keeps_failing_holds_the_key_until_a_pass_puts_it_right`,
    `a_key_that_could_not_be_put_right_at_start_is_held_and_healed_at_use`
    and `a_note_that_is_not_understood_holds_the_key_with_its_own_code`
    (`crates/openseat-exec/tests/set.rs`);
  - `a_key_is_taken_up_or_removed_and_never_both` (`env/mod.rs`), both
    orders and both at once; `a_failed_heal_keeps_the_hold_until_the_earlier_one_is_back`
    now holds longer than any earlier bound;
    `a_note_that_is_not_understood_leaves_the_tree_and_is_reported` checks
    the code;
  - `a_key_that_cannot_be_removed_does_not_stop_the_pruning_of_the_others`
    and `a_deployment_that_finds_its_key_removed_stores_it_again`
    (`crates/openseat-deploy/tests/retention.rs`);
  - `an_environment_with_no_backend_is_given_the_default_at_start` checks
    the event; the status round trip has a held environment.
- `a_removal_cut_off_half_way_is_never_believed_or_put_back` failed for a
  user who is not root: it wrote its marker into a finished environment,
  which is read-only. It now opens the directory's mode first and gives
  it back after (`in_sealed`), also where it removes the marker and where
  it marks an earlier environment set aside. The tests of `env` pass as
  an unprivileged user.

### Stage 4, piece 4.0-C: changed after its seventh review

Builds in place, as decision C133 (1) and (2) says.

- When a build in place fails or is cancelled, the hold that keeps starts
  away is now stored for the key before the Hub starts putting the earlier
  environment back, and only a successful heal lets it go (C133(1)).
  Before, a cancel, a time limit, a deletion or a stop of the backend
  during that heal let the hold go with the earlier environment not back,
  and nothing was logged. Now the key stays held, is logged ("putting back
  the earlier environment ... was cut off") and is named in
  `openseat admin status`; the Hub tries again as for any held key. The
  same holds when the heal after a cancel runs from a task: the key is
  held before the task waits for the key's lock. A note of another build
  at the key's place, and a Hub that stops before the task runs, also
  keep the key held instead of letting it go.
- Every blocking removal of a key's tree keeps the key's lock until it
  has ended, also when its caller is dropped (C133(2)): the removal of the
  key, the removals inside a heal (the unfinished tree, what an earlier
  removal left, the earlier environment once the new one is finished),
  and the removal of the earlier environment after a build. A build of
  the same key waits for them. The lock is shared by the call and each
  removal it starts (`Lease`), and goes when the last of them ends.
- Tests (`crates/openseat-exec/src/env/mod.rs`):
  `a_first_heal_cut_off_after_a_failed_build_in_place_leaves_the_key_held`,
  `a_cancelled_build_in_place_is_held_before_its_heal_runs` and
  `a_removal_whose_caller_is_dropped_keeps_the_lock_to_its_end`.

### Stage 4, piece 4.0-C: changed after its eighth review

Builds in place, as decision C137 (10) says, and three races of tests.

- A key whose first heal is under way now says so: a start of it is
  refused at once with "the environment ... is being put back after a
  build in its place ended", and does not wait for the heal's lock. The
  Hub's pass over held keys passes it by until the heal ends. The heal's
  beginning is not counted as a try; its end is, whether it fails or is
  cut off, and only a heal that is cut off is called cut off. A heal
  whose task is dropped before it runs counts as cut off.
- The removals in a build of a key (the unfinished environment, the build
  directory, a scratch tree of the build) run on the blocking pool like
  the others and keep the key's lock to their end (review note D10).
- A deployment read as failed the moment its state is stored, before its
  log has the result, now gives its error: the error is kept with the
  running deployment from before the state is stored until the log has
  it. Before, such a read answered "the deployment failed; its log is no
  longer kept".
- Tests: in `crates/openseat-exec/tests/set.rs`, a key whose heal is
  under way, a stop of the backend and an ended deployment during the
  first heal (each names the key in `held_environments`); in `env`, a build
  in place dropped without a runtime; in
  `crates/openseat-deploy/tests/deployments.rs`,
  `a_deployment_read_as_failed_says_why_before_its_log_has_the_result`.
  `a_rejected_or_abandoned_upload_leaves_nothing_behind` waits for the
  threads of the uploads it stopped or dropped before it looks at the
  directory: such a thread may make its temporary directory after the
  upload is gone. The scheduler's end-to-end test closes its Hub's
  database before it returns, so that the pool of one test no longer
  closes after the next test has emptied the shared data directory.

### Stage 4, piece 4.3-F: the `podman` backend

The kind `podman` now exists (`crates/openseat-exec/src/podman/kind.rs`).
A `[[backends]]` entry of kind `podman` no longer stops the Hub. None of
it has run against a real Podman yet: the tests use a fake one, and the
checks that need a real one are in `scripts/podman-tests.sh`.

- **Checks at the start** (`podman/check.rs`, C71, C100, C106, C115),
  run at every establishment and by `openseat-hub check`, in order: the
  socket's directory, the socket and its peer (the runtime user, never
  root or the Hub's user), the runtime root, the kind's trees, the
  set-up's files and version, the runtime user's groups, Podman's
  answers (rootless, cgroup v2 with systemd, the three controllers, the id
  mapping, no enforcing SELinux, 4.9.x or exactly `accept_version` with a
  warning), `/proc`'s `hidepid` (a warning), the seccomp filter, and the
  stored container-side ids against the ranges (C125(2)). A refusal is
  `backend.runtime_refused`, a socket that does not answer
  `backend.runtime_unavailable`; either leaves every protection `Pending`.
- **Establishment** (`podman/establish.rs`): the service's limits, then
  one probe container per attempt: no user namespace, the Hub's paths
  hidden, the image read-only, the probe's own id, another space's
  runtime directory, the CPU quota, memory beyond the limit, processes
  beyond the limit, only `lo` without a network, and, with an allowed
  network, a listener the Hub opens on the host's addresses and loopback,
  tried through the container's loopback and each gateway (C120(5)), and
  the metadata addresses. Anything reached makes `network_policy`
  `Missing` and refuses `allow` on the backend until the next
  establishment, and the backend's note says so.
- **The record** (C83): a new `Backend::establish_needed`, called at the
  Hub's start with the last record (`Safeguards::last_established`):
  the same Hub version and `kind_version` (`podman <version>; setup
  <version>`) take the record's protections, and no probe container is
  started (one is made, inspected and deleted for the service's limits).
  `openseat-hub check` takes the record too; `check --again` probes.
- **Instances**: one container each, `openseat-<instance id>`, with the
  Hub's label and the instance's metadata as labels (read back by
  `list`), the space's own container-side id, its own read-only copy of
  the bundle (removed at the stop), the runtime directory, environment
  file and Hub socket with C91's entries, a log in the kind's `logs` with
  a link from the Hub's own place. The Hub's paths in the command, the
  environment and the working directory are put in the container's. The
  container is compared with its plan before it starts (C118(2)).
- **Status by C97** (`podman/lifetime.rs`): gone only on evidence. A
  container whose conmon is gone is deleted with force and lost only once
  its scope is empty or gone; an API that does not answer loses nothing; a
  changed peer of the socket (the user manager restarted) marks every
  instance for replacement, with a warning that names
  `containers recover --print`. An exit record is a claim only.
- **The address rules before an allowed start** (`podman/netrules.rs`,
  C92): an address of the host or a metadata address the rules do not
  deny, or an allow list on the way that opens what they deny, refuses
  the start with `backend.runtime_refused`, naming it.
- **A space's removal by ownership** (C132(3), B2 of the review of 4.3-M
  and 4.3-D): `remove_space` is called with no list; it removes the
  space's containers by its label (this Hub's only), then the runtime and
  socket directories that give the space's host id an entry, then the run
  trees owned by its id (`shim maint remove-owned`, one maintenance
  container on the `runs` category), then the bundles and the data
  directory. It answers `Ok` only when nothing is left.
- **`check` and the stored ids** (C132(4), B3, B4): `check` opens the
  SQLite database read-only and immutable when it has no side files, so it
  makes no file in the data directory; with one side file alone it does
  not read and says the ids were not checked. With PostgreSQL it reads
  nothing and says so, naming the database.
- **Logs** (C96): every two seconds a log over 16 MiB keeps its last
  16 MiB of data in a first generation, three at most; a hole is never
  copied (`logs::rotate_tail`).
- **Masks for every role** (C116(1)): an instance's and a probe's
  container now have the two roots masked, as maintenance had.
- **A1 to A3 of the review of 4.3-M**: each Podman call inside a
  maintenance operation gets no more than what is left of its limit, and
  the documentation of `remove_space` says what the limit bounds: the
  whole call but the delete of the container under way when time runs
  out. The fake's head start stays below the client's create limit. The
  doc of `remove_space` no longer tells the caller to free the id.
- Builds, runs and moves on the kind answer "not supported" until 4.3-G
  and 4.3-H; an instance spec without an image is refused the same way.
- Tests:
  - `crates/openseat-exec/tests/podman_fake.rs` (new): the kind on a fake
    Podman, one test per line of the plan's list for 4.3-F, and the
    record, the create body, housekeeping, `uids_exhausted`,
    `image_missing`, C125(2) and the removal by ownership. The socket's
    peer is the test process, so it runs as a user other than root; as
    root each test says so and stops.
  - `crates/openseat-exec/tests/podman_conformance.rs` (new): the
    conformance suite with a real Podman; skipped, saying so, unless
    `OPENSEAT_PODMAN_CONFIG` names a configuration.
  - `reading_the_stored_ids_leaves_no_file_in_the_data_directory`
    (`crates/openseat-hub/src/check.rs`).
  - Changed: `podman_maint.rs` expected only maintenance to mask the
    roots; it now expects every role. `podman_api.rs` takes the recorded
    instance creates and inspects, made before the masks, with the masks
    added as the maintenance container's were recorded (C122(8)); they are
    to be recorded again. `create-instance.json` holds the masks.
    `set.rs` drives `establish_needed` as an operation of every backend.
    The kinds test expects a `podman` backend, not a refusal.
- `scripts/podman-tests.sh` and `tests/research/podman-43f.sh` (new):
  the set-up, a test image (`tests/images/podman-test.Containerfile`),
  the conformance suite as the Hub's user, a start with nothing changed,
  the user manager restarted, the address rules removed and the
  `Delegate=` drop-in removed. Not run yet.

### Stage 4, piece 4.3-F fixes

The `podman` kind after its first review (C134).

- Liveness (C134(1), F1, F6): an instance's processes are judged gone only
  from sources the kind has tried against a live probe or a running
  instance: conmon's entry under `/proc`, a signal 0 to conmon, and the
  cgroup Podman reports, below the runtime user's manager. A source that
  answers "not found" or "not permitted" is unknown; a scope is empty
  when it says so, or when it was seen before and is now removed. With
  no source the kind refuses and names `ProtectProc=`, `PrivatePIDs=` and
  `ProtectControlGroups=`. A container is deleted by force only with the
  cgroup source. The packaged unit gives the Hub `ReadWritePaths=` for
  the kind's two roots, and keeps `ProtectProc=invisible`.
- Installation id (C134(2), F2, deviation 6): a random id in
  `podman-installation-id` in the data directory, not a hash of its
  spelling. Containers with another id are foreign: named in the note,
  they block their space's start and removal.
- Removal (C134(3), F3, F15): starts of the space are refused from the
  removal's first step to its end; it answers `Ok` only after a second
  list finds nothing that names the space or runs as its id; the data
  directory's proof comes before `remove-owned` on `runs`.
- Maintenance and probe containers carry their maker (process id, start
  time, a random part); another object removes only those of a maker
  that is gone (C134(4), F4).
- The record (C134(5), F5): keyed by Podman's and the set-up's versions
  and a digest of the set-up's files, the entry, the host's addresses,
  the manager's start and the boot. `check --again` stores nothing.
- Probes (C134(6), F7, F8, F9, F10): counted within the reserve,
  labelled, removed on every path and by the housekeeping. A silent
  probe leaves its protection pending; memory needs exit 137 and a rise
  of `oom_kill`; the network probe needs one result per target with
  EPERM. New probes: labels not readable, writes to the bundle and the
  environment, a sleeping probe for the sources. `drift`'s texts no
  longer claim what nothing covers.
- Smaller points (C134(7), F11-F14, F16, F18, F20, deviations 1, 2, 4, 7,
  11): missing swap accounting refuses; a kill for memory is reported;
  housekeeping never touches a starting instance's files, and removes
  orphan bundle copies and old probe directories and logs; `systemctl`
  has a time limit; a container in a passing state does not fail the
  list; an adopted Hub socket gets 0600 and the space's entry; the data
  and keys directories are checked apart from the kind's trees again at
  start; owners' texts hold no Hub paths; `podman_settings()` errors are
  errors; the peer probe's id is kept free; the tail rotation copies data
  runs only. `establish_needed` has no default body: every implementor
  states it.
- Conformance (F19): no new privileges, CPU and process limits, no Hub
  labels in the container, the whole log after an exit. The CPU quota is
  measured (four spinning processes may get at most 0.8 of a CPU under a
  quota of half of one); `cpu.max` is compared only where the instance
  can read it, since content of the systemd kind cannot; on `podman`, the
  environment file gone, the workload's mask 0007 and a set-user-id
  program that gains nothing.
- Scripts (C134(8), F17): `tests/research/podman-43f.sh` builds the Hub,
  the test and the static shim as the invoking user, installs them,
  keeps the set-up in place (`OS_S0B_KEEP=1`), waits for the runtime
  user's manager and socket, writes a configuration the parser takes,
  and fails each check whose command failed. The test image builds its
  set-user-id program from C (`tests/images/setuid-id.c`). After its
  first run on the CI job: it installs the system-call filter beside the
  shim (`/usr/lib/openseat/seccomp.json`, checked against its pin); it
  judges the shim static as `build-release.sh` does (`readelf`, and
  `selftest`), since `ldd` answers 0 for a static-pie program; every check
  that runs `check` first requires that the backend was established
  (DELEGATE also passes on a refusal that names the controller not
  delegated); and a failed check prints its log.
- Tests:
  - New in `crates/openseat-exec/tests/podman_fake.rs`:
    `the_packaged_unit_with_a_live_instance_deletes_nothing`,
    `a_hub_that_sees_no_source_of_liveness_is_refused`,
    `a_changed_spelling_of_the_data_directory_keeps_every_container`,
    `a_foreign_container_blocks_the_start_of_its_space`,
    `a_start_during_a_removal_is_refused`,
    `each_key_of_the_record_changed_alone_probes_again`,
    `a_silent_probe_leaves_its_protection_pending`,
    `housekeeping_removes_the_probes_of_a_maker_that_is_gone`.
  - New in `podman_maint.rs`:
    `two_maintenance_objects_remove_only_their_own_left_containers`,
    `remove_space_owned_proves_the_data_directory_first`.
  - New unit tests: the installation id, the maker, the network answer
    per target, the sources and scopes, probe leftovers, the peer
    probe's id, the adopted Hub socket's mode, the unit's paths
    (`openseat-helper/tests/packaging.rs`), and
    `keeps_the_whole_log_after_an_exit`.
  - Changed: the kind's version string has the inputs digest; the probe
    list adds `labels` and `sleep` and three `write` probes, every named
    attempt refused; the conmon-gone test keeps its scope; a foreign
    container now blocks a space's removal, which succeeds once it is
    gone; the housekeeping note names foreign containers; the tail
    rotation test has a hole between two runs of data; `check`'s
    read-only test makes the data directory unwritable and compares the
    database's inode and times.
- After the second run on a real Podman 4.9.3 (both architectures): the
  allowed network's probe counts a host or metadata target as not reached
  when it is refused (`EPERM`, `EACCES`), gets no answer (`ETIMEDOUT`;
  through pasta the filter refuses pasta's own connection and the
  container sees nothing) or has no route; a reset or a failure without an
  error number stays unjudged. The shim names a connection's time-out
  `ETIMEDOUT`. Before, every real establishment left `network_policy`
  pending, so every start probed again and `allow` was refused. New test
  `an_allowed_network_that_gets_no_answer_through_pasta_is_not_reached`
  (`podman_fake.rs`). `PodmanBackend::record_inputs` lists the inputs of
  the record's key; the real-Podman record test prints them, and the
  unsettled answers, when a second start would probe. The script counts
  probe containers from the system journal, checks `network_policy`
  Tested with the rules before NET, names what NET reached, and narrows
  the delegation to `pids` for DELEGATE (systemd 252 and later delegate
  the three controllers by default).
- After the third run on a real Podman (C135): NET removed only the
  manager's drop-in of the address rules; the set-up puts them on the
  runtime user's slice too, which still filtered, so the probe could not
  reach anything. The script now removes both drop-ins, stops and starts
  the manager and the slice, prints the rules in force on each unit above
  the containers for both halves, and runs the suite's new test
  `the_allowed_network_is_judged_as_the_rules_say` with
  `OPENSEAT_PODMAN_EXPECT_REACH=none` (rules in force) and `=reach` (rules
  removed: a listener of the Hub reached, `allow` refused). The allowed
  network's verdict names each target and what it got. The real-Podman
  test's backend tells its records of each space before a start, as the
  Hub's store holds a space before anything of it starts.
- After the fourth run on a real Podman: the conformance suite asserted that
  an instance's working directory is the Hub's bundle path, which only a
  kind running instances on the host can promise. A podman instance has its
  bundle copy at the kind's own place. The harness now takes an optional rule
  for where an instance has a Hub path (`Harness::with_instance_paths`,
  default: the same path), and the podman kind exposes its rule as
  `PodmanBackend::path_in_instance`. The suite checks the working directory
  by that rule and, for every kind, reads a file of the bundle by its
  relative path at that directory. Leftovers in the run directory are looked
  for where the instance has it, peer isolation tries the victim's socket at
  the Hub's path and at the instance's, and the environment check lets the
  runtime set `PATH`, `HOME` and `HOSTNAME` when their values differ from the
  Hub's. The real-Podman suite now also checks adoption by a second backend
  object built from the first one's record. The research script prints a
  failed suite's whole panic message, `left` and `right` included.
- After the fifth run on a real Podman and the third review (C137): a stop
  now sends TERM, waits for the rest of the grace period counted from the
  request and only then sends KILL, so an instance is never killed before
  its grace has passed. A start refused because its id is in use (by a
  running instance, a container of this Hub or a runtime directory) is
  refused before anything is made and touches nothing of the first
  instance. The allowed-network probe needs a listener of the Hub on an
  address of the host before it calls the network closed (C137(1)). Not
  seen is not gone (C137(2)): an access list that cannot be read fails the
  second look and the Hub socket's bind, a container deleted with force
  leaves a note of its scope that a later Hub still decides by, and a
  restart of the user manager only makes the kind look again. A removal
  refuses a space's data directory made meanwhile and finds the directory
  left (C137(3)). The installation id is written whole and linked into
  place (C137(4)). The probes of `check` before the first start carry the
  fixed label `hub-check` and are cleaned by the Hub (C137(5)). The memory
  probe counts a kill only when Podman reports its own container killed
  for memory (C137(6)). The conformance suite lets the runtime set
  environment variables only by the kind's own rule, which only the podman
  test sets, and fake tests skipped as root say so (C137(7)). Signal 0 is
  not a source of liveness when another process has conmon's pid, the CPU
  quota is also found on a group above the instance's, and `check` refuses
  any tree the Hub cannot write.
- After the sixth run on a real Podman: Podman 4.9.3 did not set
  `OOMKilled` for the memory probe killed at its limit, so the protection
  stayed pending. The probe (`shim probe memory`) now allocates nothing
  itself: a child takes the memory and reports each MiB it holds, and the
  probe reports how the child ended and the `oom_kill` count of its own
  cgroup before and after. The kind counts the limit as tested when the
  child was killed after holding at least half the limit and that count
  rose; `OOMKilled` is taken only when the whole probe was killed. A
  pending memory verdict carries the probe's answer and Podman's state of
  the probe, and the research script prints the probe containers' ends
  from Podman's events when the suite fails. The allowed-network check
  reads the kind of each reached target by the kind's own constants
  (`Target::reached_in`), not by its prose. The note of a container
  deleted with force now lives in the Hub's data directory
  (`podman-deleted/<instance id>`), where the workload cannot remove it.
  A maintenance test whose writers outgrew the Hub's time bound on a slow
  runner is now decided by the Hub's count of directories, with writers
  bounded by count and a fake whose `clear` answers success.

### Run states: changed after their third review and a hosted CI failure (C136)

- **The CI failure.** On a Debian 13 runner, `a_run_longer_than_its_time_limit_is_ended_also_when_the_hub_is_stopped_during_it`
  recorded a run `failed`, "the run was ended by a signal", where its time
  limit should have ended it. A stop request, not the limit, ended its unit:
  systemd counts the stop's SIGTERM as a clean end of a unit of
  `Type=exec`, and the result step wrote `success` with a killed process,
  which the helper read as a failure by a signal. The Hub that was asked to
  stop issued that stop itself. It never let go of its runs at shutdown, and
  its store closed while the answer to the run's start was on its way; the
  set of backends then failed to read the backend's state after the start
  and stopped the run it had just started (`start_run_with`). The process
  exited before anything was recorded or removed, so the next Hub read the
  stop's result.
- **A started run is never stopped for a read error (C136(1)).** Once the
  backend has answered that a run started, an error of the store when the
  backend's state is read again does not stop or remove the run: the start
  answers that it started, and the Hub looks again. A backend the store
  says was stopped meanwhile still has the run stopped (C59), but no longer
  removed: the answer is marked as a run that started
  (`openseat_exec::error::started_and_stopped`), and the runner stores the
  end before it removes the run. The test
  `a_run_found_stopped_after_its_start_is_removed_or_left_to_the_caller`
  stated the removal; it is now
  `a_run_found_stopped_after_its_start_is_stopped_and_left_to_the_caller`
  and states this. The second look at the state of an instance's start,
  and of a build, is as before.
- **Shutdown lets go of the runs first (C136(2)).** The Hub calls
  `release_runs` as soon as it gets SIGINT or SIGTERM, before it finishes
  open requests and long before its store closes. From then on the runner
  stops, records and removes no run: not after a start that answers
  meanwhile, whatever it answers; not in the looks at a run; not for a run
  given up, without its context, or cancelled by a request still being
  answered (the row says cancelled, and the next Hub stops the unit); and
  the first removal is not tried either.
- **A stop is a stop (C136(3)).** New end `RunEnd::Stopped`: a unit ended
  by a stop request (systemd's `success` with a killed process). The Hub
  records it by who asked: a cancel is `cancelled`, a log over its limit
  keeps its message, and when no one in the Hub asked, the run is `lost`,
  "the run was stopped from outside the Hub". A failure "ended by a signal"
  is now only a signal no stop explains. The `fake` backend's stop gives
  `Stopped` too. The host test of a stopped run now expects `Stopped`.
- **The result file and the limit give one answer (C136(4)).** Where the
  helper answers from systemd's record, the time limit ended the run only
  when systemd's word is `timeout` and its times show an exit at or after
  the limit: that is the end systemd makes for the limit, and the word the
  result step writes for it. A program that ends by itself just after the
  limit, before systemd's timer fires, keeps its own exit in both. Before,
  the record said `timed_out` from the times alone, and the result file said
  the program's exit. The lines of
  `the_time_limit_of_a_run_that_left_no_result_is_read_from_systemds_times`
  and of the table test that set another word at the limit now set
  `timeout`, and new lines state the other case.
- **An unknown state decides nothing (C136(4)).** A Hub that starts and
  finds a run going on a backend whose state the set of backends gives as
  not known watches the run and does not cancel it. `ResumeReport.unknown`
  lists it, `admin status` names it, and each pass of the scheduler reads
  the state again: the run is cancelled only once the backend is found
  stopped. A state the store cannot read still fails the start, as before.
- **The stops at a start are asked together (C136(5)).** The units of
  interrupted deployments are stopped all at once, and the start waits for
  them 20 seconds at most in all; a unit not stopped by then counts for its
  space as one whose stop failed. The removals go on after the start.
- **Smaller points (C136(6)).**
  - An exit status from 200 to 243 in the result file is "not set up", as
    the record answers it.
  - A start the helper answers busy made nothing: the runner asks again,
    after twice the wait each time, up to 30 seconds between tries and 10
    minutes in all, and it is no longer recorded as lost at once.
  - The holder's note in the accounts' lock file is cleared before the
    lock is let go (J2).
  - The host test of dynamic users takes only an id that has no account
    (J1), so it never removes an account it did not write.
- Tests:
  - New in `crates/openseat-deploy/tests/jobs.rs`:
    `a_store_error_right_after_a_start_neither_stops_nor_removes_the_run`,
    `a_hub_stopped_right_after_a_start_leaves_the_run_to_its_time_limit`,
    `a_hub_that_let_go_of_its_runs_stops_nothing_for_a_start_that_failed`,
    `a_cancel_after_the_hub_let_go_of_its_runs_is_carried_out_by_the_next_hub`,
    `a_run_stopped_from_outside_is_lost_and_not_failed_by_a_signal`,
    `a_run_of_a_backend_whose_state_is_not_known_is_not_cancelled_at_a_start`,
    `a_start_answered_busy_is_asked_again_and_the_run_is_not_lost`,
    `the_stops_of_interrupted_deployments_are_asked_together_and_bounded`.
  - New in `crates/openseat-exec/tests/set.rs`:
    `a_run_that_started_goes_on_when_the_state_cannot_be_read_after_its_start`.
  - New in the helper: `the_result_file_and_systemds_record_give_one_answer`
    and `the_note_of_a_holder_that_let_go_names_no_one`; the result file's
    test has the stop and the set-up range.
  - The end-to-end test of a Hub stopped during a run asserts the message
    of `timed_out` too.

### Run states: changed after their fourth review (C137(8), (9))

- **Nothing started ends for a read that failed (C137(8)).**
  - A run taken up at the Hub's start whose space or version cannot be
    read is kept and watched; it is read again at each poll. Only a
    definite answer (the space is gone, the version is no longer kept)
    ends it.
  - A waiting run whose space or version cannot be read waits for a
    later pass, and is no longer failed.
  - An instance the backend reported started is not stopped or forgotten,
    and a build that ended is not treated as stopped after it, when the
    backend's state cannot be read; only a stopped or missing backend
    does that.
- **A stop gives one answer (C137(9)).**
  - systemd's record with the word `success` and a signal is read as a
    stop, as the result file is.
  - The message of such a run says "stopped by a signal, and the Hub did
    not stop it" and no longer says who sent the signal: a signal from
    inside the unit looks the same.
  - An end word this release does not know is read, not refused: the run
    is recorded `lost` and its message names the word.
- Tests:
  - New in `crates/openseat-deploy/tests/jobs.rs`:
    `a_run_taken_up_whose_space_or_version_cannot_be_read_is_kept_and_read_again`,
    `a_waiting_run_whose_version_cannot_be_read_waits_and_is_not_failed`,
    `an_end_this_hub_does_not_know_is_recorded_lost_with_its_word`.
  - New in `crates/openseat-exec/tests/set.rs`:
    `an_instance_that_started_goes_on_when_the_state_cannot_be_read_after_its_start`,
    `a_build_that_ended_stands_when_the_state_cannot_be_read_after_it`.
  - New in `crates/openseat-types`: `an_end_of_a_later_release_is_read_with_its_word`.
  - `the_result_file_and_systemds_record_give_one_answer` has three stops.
  - `a_run_stopped_from_outside_is_lost_and_not_failed_by_a_signal` now
    expects "stopped by a signal".

### Stage 4, piece 4.3-G: images and environments on `podman`

- **Images.**
  - The `podman` kind reports its `[[images]]` entries in the order of
    the configuration. An image the runtime user's storage does not hold
    has no id and is unusable; nothing is ever pulled.
  - Each image id is self-tested once per Hub process: a container named
    `openseat-probe-selftest-<hex>` runs `shim selftest` as the probe id,
    with no network and small limits. The image passes when its system
    has the host's architecture, each configured interpreter reports the
    configured version and each tool runs.
  - `shim selftest` takes an optional `--out <file>`, which must come
    first: with it, the answer is appended there as one line and nothing
    is printed; without it, the answer is printed on standard output.
  - The Hub records each image it is told of, at its start and at each
    deployment to a backend with images.
- **The choice of an image (§4).**
  - `[backend] image` names the image; a name no entry has is
    `backend.image_unknown`.
  - Otherwise the first usable image, in the order of the configuration,
    with an interpreter for the bundle's lockfile or `[runtime]`. None:
    `restore.interpreter_unavailable`.
  - An unusable image is `backend.image_unusable`; one not in the
    runtime's storage is `backend.image_missing`.
  - The version records the image's id. Its instances' specs carry it,
    and the API's versions and deployments show it.
  - A backend without images chooses none, and `[backend] image` has no
    effect there.
- **Environments on `podman`.**
  - A Python environment is planned on the image's interpreters and its
    `uv` tool, and built in place in the image: one build container per
    step, as a build id, with no network but a relay to the Hub's build
    proxy through a socket.
  - Maintenance finishes the tree read-only and gives it to the runtime
    id. The record is kept in `podman-envs/<key>.json`. A build that
    fails leaves nothing.
  - R is refused with `backend.image_unusable`. Content types' build
    steps are refused on this kind.
  - The protections of builds are now derived from those of instances,
    and no longer reported as pending.
- Tests:
  - New in `crates/openseat-deploy/tests/images.rs`: six tests of the
    choice.
  - New in `crates/openseat-exec/tests/podman_fake.rs`:
    `an_image_is_resolved_and_self_tested_once`,
    `an_image_that_fails_its_self_test_is_unusable`,
    `a_python_environment_is_built_in_its_image`,
    `a_failed_build_leaves_nothing`,
    `plans_without_an_image_and_r_are_refused`.
  - New in `crates/openseat-exec/tests/podman_conformance.rs`, for a real
    Podman: `images_and_a_python_build_on_the_real_podman`. The research
    script `tests/research/podman-43f.sh` has a new section `ENV` for it.
  - New in `crates/openseat-shim/tests/exec.rs`:
    `selftest_writes_its_answer_to_its_out_file`.
  - `the_attempts_make_the_declarations` now expects the builds'
    protections derived from the instances', not pending.
  - The test image installs `uv` at `/opt/uv/uv`.

### Stage 4, piece 4.3-G: changed after its review (C138)

- **A build's output is bounded (C138(1)).** `shim relay --log` may name
  a Unix socket: the build writes its output there, and the Hub, which
  listens on it in `<runtime root>/b/<build>/l`, writes it into the
  build's log and passes it on line by line, cut at 16 MiB with a line
  saying so. The build's log and its run directory are no longer mounted
  into a build; each step's variables come in a file of the scratch tree
  (`env-<n>`), which the shim reads and removes. The only writable mounts
  of a build are the environment being made and its scratch tree. The
  build proxy adds no line to a log past 17 MiB.
- **An unsure read removes nothing finished (C138(2), (9)).** A record of
  an environment that cannot be read, or an answer of `check-dir` other
  than "there" or "not there", is an error that removes nothing. A
  removal of an environment on a backend that is not established is an
  error.
- **The image's architecture is the runtime's word (C138(3)).** The
  self-test compares the `Architecture` and `Os` of the runtime's inspect
  of the id with the host's (`amd64` is `x86_64`, `arm64` is `aarch64`);
  what the shim reports of itself is not used.
- **The record of an image id wins (C138(4)).** The verdict is stored in
  `<data dir>/podman-images/<id>.json` with the entry as first seen and
  the inputs of the judgement; an id is examined again only when those
  changed, at `check --again`, or when the file cannot be read. Builds
  take the tools from the record. An entry that now says otherwise is
  said at the start and in `check`. Two entries of one id are refused,
  naming both. A self-test that could not run decides nothing and is not
  stored (`FoundImage::undecided`), and the deployer does not record it.
- **A gone image is said (C138(5)).** A reuse of an environment whose
  image is gone is `backend.image_missing`; `platform_changed` is never
  true on this kind; a hold for replacing is refused.
- **`check` looks at images (C138(6)).** It lists each image with its
  verdict and notes; one a deployment cannot use is a problem.
- **Builds have their own probes (C138(7)).** Establishment runs the
  probes again shaped as a build (an id of `build_uids` no build holds,
  no network, a directory of sockets mounted read-only), and adds
  `build-outside` (a direct connection to the host's listeners and the
  metadata addresses, which must fail) and `build-relay` (the build's
  socket, which must be reached). The builds' protections come from
  these attempts; a record that derived them from the instances' is not
  taken at a start.
- **A build's id and slot are let go last (C138(8)).** Only once its
  containers are confirmed gone and what it made is removed, also for a
  build that was cut off. After a restart the ids that notes and build
  containers name are reserved until the housekeeping removed them. The
  housekeeping deletes again a build container whose delete failed, heals
  notes no build holds, and sweeps the projects, socket directories and
  logs that no note names; an unreadable note or listing is its error.
  The blocking part of a removal or a build keeps the key's lock to its
  end, also when its caller goes away.
- **A build belongs to its space (C138(9)).** Build containers carry the
  space's label; a build of a space under removal is refused; a removal
  fails while a build's note names the space.
- **Refused early (C138(10)).** R and content types' build steps are
  refused when the deployment is planned: R with `backend.image_unusable`,
  build steps with `plan.tool_unavailable`. New:
  `Environments::refused_on_image`, asked in the plan phase. A lockfile
  that names its language without a version needs an image with that
  language.
- **Smaller points (C138(11)).** The system's name and version an image
  gives are cut to 64 printable characters; an error text from an image
  is cut too; the self-test's answer is read up to 256 KiB. The test
  image and the documented example pin what they copy by digest.
- The research script's `ENV` section: the checks' lines are found
  anywhere on a line (the harness's `test … ` stood before the first);
  a check that fails prints what it found (`F43-FAILED`); `IMG-MISSING`
  uses a second entry (the first is also the maintenance image) and
  checks that a build naming it fails with `backend.image_missing`;
  `IMG-NOPULL` compares the image store (its ids and references) before
  and after the test and checks that the absent reference still resolves
  to nothing; its control is that loading an archive of a second tag
  changes that listing. Podman's events are only an `INFO` line
  (`IMG-NOPULL-EVENTS`): on Podman 4.9 a pull of an archive was not seen
  there. New `BUILD-PROBES`.
- Tests:
  - New in `crates/openseat-exec/tests/podman_fake.rs`:
    `the_builds_have_probes_of_their_own`,
    `a_builds_output_is_bounded_and_nothing_of_the_hubs_is_writable`,
    `an_unsure_read_removes_nothing_finished`,
    `a_removal_on_a_backend_not_established_is_an_error`,
    `the_verdict_on_an_image_is_stored`,
    `two_entries_of_one_id_are_refused`,
    `the_record_of_an_image_id_wins`,
    `a_gone_image_is_said_and_a_hold_for_replacing_is_refused`,
    `a_build_container_whose_delete_failed_is_deleted_by_the_housekeeping`,
    `the_ids_of_builds_before_a_restart_are_reserved`,
    `a_build_belongs_to_its_space`, `build_steps_are_refused_at_plan`.
  - New in `crates/openseat-deploy/tests/images.rs`:
    `an_r_bundle_on_a_backend_with_images_is_refused_at_plan`,
    `a_language_without_a_version_needs_an_image_with_it`; in
    `crates/openseat-deploy/src/images.rs`:
    `a_language_without_a_version_needs_an_image_with_it`.
  - New in `crates/openseat-hub/src/check.rs`: `check_looks_at_the_images`.
  - New in `crates/openseat-shim/tests/exec.rs`:
    `relay_writes_its_log_to_a_socket_the_hub_listens_on`.
  - New unit tests in `crates/openseat-exec`: the runtime's words for an
    architecture, the bounds of an image's text, a record read back, the
    ids of builds before a restart reserved, the log cut at its cap.
  - Changed: `establishment_probes_each_protection` counts five `write`
    probes (three of instances, two shaped as a build) and the `connect`
    probe; `an_image_that_fails_its_self_test_is_unusable` takes the
    architecture from the runtime's inspect;
    `the_attempts_make_the_declarations` expects the builds' protections
    from their own attempts.
  - `a_build_in_place_that_fails_or_is_cancelled_leaves_the_earlier_environment`
    (`crates/openseat-exec/tests/env_build.rs`) no longer races a 300 ms
    clock: the cancelled build's `uv` waits at a gate the test holds, and
    the build is dropped once the test sees it inside. A hosted run had
    finished the build within the 300 ms.
  - `no_operation_of_the_interface_falls_through_to_another_backend`
    drives the new `Backends::refused_on_image`, by the backend's name.
- Second round (C138(7), (8)): on a start the ids of build containers
  left from before are read and reserved before any id is lent, also to
  the probes shaped as a build; a listing of them that fails leaves the
  establishment undecided (`backend.runtime_unavailable`). A scratch tree
  is made only after its note is written and the note is removed only
  after the scratch tree's removal answered, so no scratch tree without a
  note is left; the housekeeping removes the scratch tree by its note.
  New tests in `crates/openseat-exec/tests/podman_fake.rs`:
  `the_probes_never_take_the_id_of_a_build_left_from_before`,
  `a_scratch_tree_never_outlives_its_note` (the Hub killed inside the
  scratch tree's making and inside its removal). The tests of the bounded
  log, the unsure read and the architecture from the inspect fail when
  their fix is undone (checked by hand).

### Stage 4, piece 4.3-H: runs on `podman` (C90, C136)

- **Runs on the `podman` kind.** A run is one container,
  `openseat-<instance id>`, with the instance's shape and the space's id,
  in the image its version records. Its labels add the run id
  (`openseat.run`). The instances' probes cover it; no protection of its
  own is declared.
  - The Hub writes a note of the run (`<data dir>/podman-runs/<run>/`)
    before anything is made. It is the record of the start, names the
    run for its space's removal, and holds the end once it is decided.
  - The working copy is made in the Hub's scratch and crossed into the
    kind's tree, owned by the space's id. A run without a copy gets a
    read-only copy of the bundle.
  - The log goes through a socket the Hub listens on, cut at 65 MiB with
    a line saying so. No file of the Hub's is writable in the container.
  - The end is decided from Podman's state of the container (exit
    status, its word on a kill for memory, its times), the kills for
    memory in the scope, and the Hub's notes of a stop or of its own kill
    at the limit. The shim's exit record is only a claim that Podman's
    status must agree with. A run going 30 seconds past its limit and
    the shim's grace is killed by the Hub.
  - A kept output is packed by maintenance, unpacked by the Hub as its
    own and checked again by the Hub's rules. What an output may not
    hold is refused, naming the entry; an output over its limits is
    refused as too large.
  - A space's removal takes its runs; its second look refuses while a
    note still names the space.
- **A run outlives the Hub (C136(2)).** With a socket as its log, `shim
  exec` copies the workload's output to the socket from a thread. When
  the socket goes away it counts the bytes lost, tries again at most
  once a second, and on a new connection first writes
  `openseat-shim: N bytes of the log were lost while nothing listened`.
  The workload never stops because of the log. A new Hub listens again at
  its first look at the run.
- **A refusal of `shim maint pack` names its entry.** Maintenance has no
  log, so `pack` writes its refusal into the file `refusal` of the
  operation directory (at most 1,024 characters). The Hub reads it
  (`OpDir::read_refusal`) and answers `TransferError::Refused`.
- **A run on an image uses the image's tools.** `RunInputs` gains `image`
  and `image_tools`; the runner fills them from the version's image and
  its record, and `run_spec` plans the run's tools from them.
- `docs/podman.md` has a new section "Runs": the steps, the log's loss
  window across a Hub restart, and the cost of the copies (K-15).
- Tests:
  - New in `crates/openseat-exec/tests/podman_fake.rs`:
    `a_run_is_made_as_planned_succeeds_and_hands_over_its_output`,
    `a_failed_run_hands_over_nothing_and_an_unknown_one_is_lost`,
    `a_stopped_run_reads_as_stopped`,
    `a_run_long_past_its_limit_is_ended_by_the_hub`,
    `a_run_outlives_the_hub_and_its_log_is_taken_up_again`,
    `a_runs_log_is_cut_at_its_cap`,
    `a_hostile_output_is_refused_and_names_its_entry`,
    `a_spaces_removal_takes_its_runs`. The fake Podman runs a run's
    container: it writes to the log socket, exits as told and packs the
    output with the real archive code.
  - New run case of the conformance suite, for every kind:
    `refuses_a_hostile_output` (a pipe, a set-user-id file, a hard link,
    a link to a file outside; each refused by name, the file outside
    untouched).
  - New in `crates/openseat-exec/tests/podman_conformance.rs`, for a real
    Podman: `runs_on_the_real_podman`. The research script
    `tests/research/podman-43f.sh` has a new section `RUNS` for it
    (`RUN-*` lines).
  - New in `crates/openseat-shim/tests/exec.rs`:
    `a_log_socket_that_goes_away_does_not_end_the_workload`.
  - New in `crates/openseat-deploy/tests/images.rs`:
    `a_run_on_an_image_runs_in_it_with_the_images_tools`.
  - New unit tests in `crates/openseat-exec`: Podman's times read, a
    run's end decided, a refusal over a limit told apart, a note written
    whole.
  - Each of these fails when its code is undone (checked by hand).
  - The fake Podman writes a build step's output and a run's log after
    the start answered, as a real container does, and ends the container
    after that; its `wait` covers build containers. A hosted run of
    `a_builds_output_is_bounded_and_nothing_of_the_hubs_is_writable` had
    failed because writing 17 MiB inside the start took longer than the
    test's call limit of 2 seconds. No call of the fake now waits for
    that output; the suite passes with a 3-second pause put before it
    (checked by hand). `a_run_outlives_the_hub_and_its_log_is_taken_up_again`
    waits for the run's first words before it drops the first Hub, and
    the tests' wait for a run's end allows 60 seconds.

### Stage 5, piece 5.1-C2: the Hub on either database

- The Hub runs on PostgreSQL. With `database.kind = "postgres"` every
  record is kept there, through `HubStore`, which is the SQLite store or
  the Postgres store and implements every repository of `Store`. A
  method missing from either store is a compile error. Every part of the
  Hub that named the SQLite store now takes `HubStore`; what still reads
  the SQLite file itself is SQLite-only on purpose: `backup`, and
  `check`'s reads of a SQLite file.
- A Hub on PostgreSQL opens in the order of C44: it connects and checks
  the server, migrates a schema only while it has no table, takes the
  `hub` lease (waiting up to 35 seconds for another Hub's to run out),
  and only then migrates a schema that has tables. The lease is timed by
  the database's clock and renewed every 10 seconds for 30. A Hub that
  could not renew it for 20 seconds starts no new work and answers 503
  on `/.openseat-hub/ready`; a Hub that serves exits before its lease
  runs out. A clean stop gives the lease up.
- `init-admin`, `rotate-keys`, `backend open` and `backend assign` take
  the lease as well, and refuse with `storage.database_in_use` while a
  Hub runs.
- `/ready` pings the database through the background pool. A write
  whose answer is lost (`storage.database_unavailable` after the server
  may have committed) is read again where the Hub must know (C41): a
  run's end every 5 seconds while the process runs; a run's output, a
  deployment's lock and its activation up to 12 times, 5 seconds apart.
- Migration 20, on both databases: the table `installation`, which holds
  the installation's id. The data directory keeps a copy in
  `installation_id`, written at the first start that finds none. A data
  directory and a database of two installations refuse the start with
  the new code `storage.installation_mismatch`. While `database_moved`
  is in the data directory, a Hub configured for SQLite refuses to start.
- `openseat-hub check` on PostgreSQL writes its `database:` lines: the
  server and its version, TLS, the role and its rights, the schema and
  its version, the timeouts, the `hub` lease and who holds it. It never
  writes the password. It warns when the schema grants rights to other
  roles, and when `session_replication_role` is not `origin` for the
  role. It reads through a store that neither migrates nor takes the
  lease, so it can run beside a Hub. The facts of the safeguards are
  read through `HubStore` on either database.
- `database.pool_size` is at least 3: one connection for requests, one
  for background work, and one for the lease.
- `SSL_CERT_FILE` and `SSL_CERT_DIR` are the one part of the environment
  that reaches the database connection: the documentation says so, and
  they are not refused.
- Documentation: `postgres.md` describes the pool, what an unknown
  outcome means, and two Hubs on one database. `install.md` has a
  section on keeping the records in PostgreSQL. `troubleshooting.md` has
  `storage.installation_mismatch`, and `storage.database_unavailable`,
  `storage.database_in_use`, `storage.database_moved` and
  `storage.database_unsupported` say what they mean on PostgreSQL.
- Tests: with `OPENSEAT_TEST_POSTGRES` set, the Hub, deploy and auth
  tests run on PostgreSQL, each Hub with a role and a schema of its own
  in the database `openseat_test_hub`. Without it they run on SQLite and
  say so. `e2e_postgres` starts real Hubs for the lease, a second Hub, a
  killed Hub, a database stopped for a while, a black-holed connection,
  `PG*` variables and `check`'s lines. `unknown_outcome` makes the store
  commit a write and then answer `Unavailable`. CI runs the Postgres
  part of the Hub's tests on PostgreSQL 19 for every pull request, and
  on 15 as well on pushes to `main`.
- Fixed after the review of piece 5.1-B2:
  - `purge_gone_variants` on Postgres returns the variants it purged even
    when a later space fails, so their files are still removed. It fails
    only when it purged nothing.
  - A run's end on Postgres keeps the end and its mail when its retry
    cannot be stored, whatever the error, as on SQLite. Before, an error
    other than a refused key failed the end, and C41 would have retried
    it for ever.
  - `lock_space` on Postgres inserts with `ON CONFLICT (id) DO NOTHING`
    and reads the row back, as on SQLite.
  - `put_connection` racing the deletion of its integration answers
    `InUse`, as on SQLite, not `NotFound`.
  - The race tests count only a wait on a lock that the held first
    transaction owns, of the kind its guard takes. Another wait lets the
    first go on, but does not count as the guard's.
  - A test on PostgreSQL that finds no server says so, and fails when
    `OPENSEAT_REQUIRE_POSTGRES=1`.

### Stage 5, piece 5.1-C2: changed after its review

The `hub` lease follows C56, which amends C41 and C44.

- Each process makes a random identity at its start. The lease's holder
  and the `application_name` of every connection carry it, so two Hubs
  with the same pid and host name never renew each other's lease.
- The store fences itself. It counts 20 s from the moment a renewal was
  sent, on a clock that does not step and goes on while the host
  sleeps. After that it begins no transaction and sends no `COMMIT`; it
  answers `storage.database_unavailable` instead. Migrations are fenced
  as well. A renewal that gets no answer within 5 s drops its
  connection. The lease is renewed from the moment it is taken,
  including during migrations and the installation check. Commands that
  write (`init-admin`, `rotate-keys`, `backend ...`) renew it too.
- A Hub that cannot renew keeps its apps and jobs running. It starts no
  work and answers writes with `503`. `/live` and `/ready` stay `200`
  until `access.max_stale`. The Hub keeps trying, and renews even after
  the lease ran out, as long as its fencing number is still the one
  stored. When it finds another holder, it stops at once with
  `storage.database_in_use` and changes neither runs nor instances. A
  lease lost while the Hub is starting stops the start.
- A Hub that takes the lease ends the old holder's sessions. That needs
  the role to be a member of the old holder's role (the same role is
  enough) or to hold `pg_signal_backend`. A session it may not end is
  left alone and logged as a warning. This is help, not a guarantee
  (see the next section). `postgres.md` describes this.
- The installation's id:
  - An upgrade, or a database restored from a backup of the previous
    release, takes the data directory's id in migration 20's
    transaction.
  - A new, empty database beside a data directory that holds an id is
    refused before anything is migrated.
  - `installation_id` is written to a new file readable only by its
    owner, synced, and then renamed into place. An empty file is
    refused.
  - The check runs before any migration.
  - A data directory with `hub.db` and no id is refused for PostgreSQL.
- Deployments:
  - A deployment lock whose answer was lost is read again. Ones left
    unfinished by this node, that no task drives, are ended by
    housekeeping.
  - An activation whose answer was lost is recognised by the space's
    active version alone. What it did (refresh runs, cancelled runs,
    purged outputs) is rebuilt from what is stored.
  - Reading a publication again is bounded; a run's end is read again
    for as long as the database is away. A superseded output counts as
    published.
  - A row that cannot be read ends the loop with an error rather than
    being taken for a database that is away. Mail that may have been
    written before a lost answer is logged as a warning, not sent
    again.
- The SQLite process lock is released at `close`, not when the last
  clone of the store is dropped, so a Hub stopped in the same process
  can be opened again at once.
- The store's own texts for `storage.database_unsupported` and
  `storage.database_in_use` go to the log. The answer carries a fixed
  message.
- Tests:
  - `e2e_postgres` has a Hub cut off with a job running that writes
    nothing after 20 s, keeps its job, and leaves once another Hub took
    the lease.
  - It also has 60-second losses of the server under load (stopped, and
    black-holed): a run ends `succeeded` once the server is back, and no
    row is written twice.
  - The race tests name the lock's type and query, and fail on a guard
    they do not know.
  - `OPENSEAT_SKIP_POSTGRES=1` lets a job without a server pass the
    sentinel test. CI's `check` job sets it.

### Stage 5, piece 5.1-C2: changed after the review of its fixes

The `hub` lease follows C57, which amends C56(3) and (4).

- Every writing transaction on PostgreSQL, the migrations' included,
  ends with a read of the lease row. The row is locked for sharing, and
  the read checks the holder, the fencing number, and an expiry later
  than the server's clock plus a margin. The margin is the lease's time
  to live less the 20 s the Hub writes for. The commit follows with
  nothing in between. When the row does not come back, the transaction
  is rolled back and answers `storage.database_unavailable`.
- A take or a renewal waits for the transactions that hold the row,
  each in its last step. Before that read, a transaction takes the
  lease's advisory lock, shared; a take, a renewal and a release take it
  alone. The lock's queue is fair, so a write that comes after a waiting
  renewal waits behind it, and a stream of writes cannot hold a renewal
  off. A row lock alone lets new readers past a waiting update. A take
  that has the row stops every later
  commit of the holder before. So a lost fail-over, a stepped clock on
  the server or a paused machine cost refused writes, never two Hubs
  that both commit. The local deadline stays as the first check.
  Ending the old holder's sessions stays as help. SQLite needs none of
  this: its file lock keeps a second process out.
- A take sent again after its answer was lost finds its own valid
  lease. It keeps that lease with its fencing number, and neither waits
  for itself nor names itself as another holder.
- From 20 s without a renewal, no waiting run starts, no schedule fires
  and the dispatcher starts no instance, a deployment's candidate
  included. What runs keeps running and is served. A request that needs
  an instance waits, or answers `storage.database_unavailable`.
- A deployment that nothing drives is ended by what is active, at the
  start and by the housekeeping. One whose version is active is
  recorded as succeeded, with a note in its log that its end was
  written late. Only one that activated nothing is failed as
  interrupted.
- A deployment's last write is tried again while the database is away,
  as long as the other readers of C41 wait.
- Before each new attempt at an activation, the space is read. An
  earlier attempt that landed is found there and not sent again, so no
  job's refresh runs are made twice.
- `database.host`, `name` and `user` are refused when they hold a
  scheme (`://`), an `@`, an `=` or white space.
- A session of the holder before that was not ended is logged with its
  process id, state and role. The log says whether the role may not end
  it or it did not end within 5 s.
- `postgres.md` and `troubleshooting.md` say what the server-side check
  guarantees. They also say that a run's end is read again for as long
  as the database is away.
- Tests:
  - A holder whose local deadline is far away commits nothing once
    another took the lease. The test moves the server's expiry, and the
    ending of sessions is switched off.
  - A take waits for a transaction that has read the lease row.
  - A write that comes after a waiting renewal waits behind it.
  - A take sent again keeps the process's own lease.
  - A renewal during a migration lets the migration commit.
  - A writing command that works longer than 20 s keeps writing.
  - The housekeeping ends undriven deployments, with both outcomes.
  - An activation that landed is found before another is tried.
  - A moving script's activation is recognised without its backend.
  - No run and no instance starts while the Hub may not work.
  - The end-to-end time bounds leave room for a two-core runner.

### Stage 5, piece 5.1-C2: joined with the main line of stage 4

- The installation's migration is now the twentieth,
  `0020_installation.sql`, on both databases, after `0018_podman.sql`
  and `0019_remains.sql`. `upgrade.md` describes it.
- Every write method the main line added runs in a transaction of the
  Postgres store, which the `hub` lease fences: `allocate_container_uid`,
  `move_queued_runs`, `record_image`, `forget_images`,
  `delete_space_leaving`, `insert_remain`, `note_remain_try`,
  `delete_remain` and `update_rebuild_space_remains`. A new test reads
  the store's source. It fails when a repository method runs a
  transaction and is missing from `kinds.rs`, or sends a write outside a
  transaction.
- A Hub that finds another holding its database lets go of its runs
  before it leaves, as at a stop (C136(2)). It stops and removes none.
- A Hub that may not work builds no held environment again.
- `check` takes the protections a running Hub recorded only from a
  SQLite database the configuration names. On PostgreSQL every kind
  probes again.
- A run of a stopped backend whose cancel the store refused is named in
  `admin status` with the store's cause again: an error keeps the cause
  its message leaves out (P5) for the operator's own surfaces, and never
  sends it to a caller.
- Deploy's tests that make the database refuse a write do so on
  PostgreSQL too, through a trigger in its own syntax.

### Stage 5, piece 5.1-C2: changed after the review of the join

The lease follows C58 (1) to (6).

- A writer that stalls after it read the lease row holds it for at most
  2 s: the read sets `idle_in_transaction_session_timeout` for its
  transaction. A take or a renewal that the server cut off waiting is
  tried again within its own wait.
- Before each step that changes something on a backend, the set of
  backends asks whether the Hub may work. While it may not, no step
  begins: a start, a build, a resolution, the preparation of a space's
  data, each step of a move, a removal, a heal or a backend's
  housekeeping. The caller stops where it is, and the next holder of
  the lease recovers. A step already handed over ends; its result is
  refused by the store's fence. No mail is sent while writes are
  refused, and the housekeeping does not run.
- A database's own words stay out of what a caller and the operator
  read: an error carries the store's own sentence and the database's
  code (`SQLSTATE …` or `SQLite code …`). A value SQLite cannot read is
  named by its column, without the value.
- Every session of the PostgreSQL pool is read-only. The store's
  writing transactions, the migrations, the lease and the import of a
  copy begin with `BEGIN READ WRITE`. A write outside them is refused by
  the server. An empty schema is looked at again under the migration
  lock before it is migrated.
- The lease's tests wait 30 s for locks, and their leases run out no
  sooner than the margin plus 5 s. No test asserts a fixed instant. The
  hosted `postgres` job runs the Hub's `database::tests` and runs the
  lease's tests a second time.
- A space's container id waits for the deletion of its data row
  (`LOCK_UID_OF_REMAINS`), so a deleted space's id is never handed out
  again while its data is being removed.
- `check` says that it does not read the stored ids on PostgreSQL; a
  start checks them there.
- Tests:
  - A write outside the store's transactions is refused by the server.
  - A schema migrated after the empty look is not migrated again.
  - A writer stalled after its lease read stops no renewal and no take.
  - A move begins no step while the Hub may not work; the next start
    recovers it.
  - While the Hub may not work, no step begins on any backend.
  - A request refused while starts are gated has the one fixed text.
  - The operator reads only the store's own words.
  - A deleted space's id waits for the deletion of its data row.

### Stage 5, piece 5.1-D1: moving to PostgreSQL, and backup on PostgreSQL

- `openseat-hub db copy --config <file> --to <file>` copies an
  installation's SQLite database into the PostgreSQL database of another
  configuration, while the Hub is stopped (C30, C48, C50). It takes the
  lock a Hub takes on the SQLite file and reads it read-only in one
  transaction. It makes a PostgreSQL schema that has no table, and takes
  the schema's `hub` lease with the holder `db-copy` and renews it.
  Every table but `leases` and `schema_migrations` is copied by column
  name, in one transaction. Each table is read back from both sides, and
  the copy commits only when every count and SHA-256 digest is equal and
  the lease still holds. The SQLite main file and write-ahead log are
  hashed before and after, and must not change. On success it writes
  `<data_dir>/database_moved`.
- It refuses, before anything is written:
  - a Hub on the SQLite file, or a Hub holding the target's lease
    (`storage.database_in_use`);
  - a source or target at another schema version;
  - a target with rows;
  - tables or columns other than those this release copies;
  - a text with U+0000, a text longer than 1024 bytes in an indexed
    column, or a flag that is neither 0 nor 1. These name the table, the
    column and the row's id.
- The store's copy interface, `openseat_store::copy`:
  - `TABLES`, the 50 copied tables (52 less `leases` and `schema_migrations`) with their columns, kinds and keys;
  - `differences`, which compares a schema with the list;
  - `copy`, which streams rows and compares digests;
  - `SqliteStore::export` and `PgStore::begin_import`, whose `commit`
    ends with the read of the lease row that ends every write (C57).
  `tests/write_fence.rs` names the copy as the one writer outside the
  repositories and checks its order.
- A Hub on PostgreSQL compares the data directory's installation id with
  a schema that has tables only once it holds the lease. So a Hub started
  on the target during a copy waits for the copy, rather than being
  refused for the id the target's own migrations made. A new schema is
  still compared before it is migrated.
- With `database_moved`, `check` with the old configuration reports
  `MOVED`, and `db copy` with it refuses, as `serve`, `backup` and
  `rotate-keys` do.
- `backup` on PostgreSQL writes the keys, `layout_version` and
  `database.toml`, the `[database]` table without a secret. It prints
  the `pg_dump` command for the schema, without a password. `postgres.md`
  says how to restore with `pg_restore` and a list without the schema's
  own entry (E-14).
- `tests/e2e/upgrade.sh` moves the upgraded installation into a
  PostgreSQL server on the machine with `db copy`, and checks:
  - the old configuration is refused;
  - every space answers through the Hub on PostgreSQL.
  The way back restores the backup on SQLite.
- Docs: `upgrade.md` (moving to PostgreSQL, step by step), `cli.md`
  (`db copy`, `backup` on PostgreSQL), `postgres.md` (the copy, backup
  and restore), `troubleshooting.md`.
- Tests:
  - `crates/openseat-store/tests/copy.rs`:
    - the list is the schema of either database's migrations, and fails
      on a table or column it does not know;
    - every conformance database is copied with equal digests, or
      refused for C39;
    - an export needs the Hub's lock and changes no file;
    - the copy commits only under the lease.
  - `crates/openseat-hub/tests/db_copy.rs`:
    - a copied installation serves on PostgreSQL with its secret, and
      its old database is barred;
    - every refusal leaves the target's tables as they were;
    - a Hub started during a copy waits for it;
    - a backup on PostgreSQL restores into a Hub that serves as before.

### Stage 4, piece 4.3-H: changed after its review (C139)

- **A good output is never lost to a crash (C139(1)).** Finishing a run
  writes the record that its output was taken, whole and synced, before
  the run's tree is removed. A Hub stopped at any step of finishing finds
  the same published output, or the same refusal, at its next look.
- **Each kind of work has its own column, and it gates that work
  (C139(2)).** The protections have a third column, `runs`, beside
  `instances` and `builds` (`ProtectionReport.runs`, the API's
  `ProtectionInfo.runs`). A build is refused where the builds' column
  lacks a required protection, and a run where the runs' column does
  (`Backends::require_on_for`, `Capabilities::missing_for`, the new
  `Work`). Until now only the instances' column was asked. The refusal
  names the column. `admin status`, `admin backends`, `check`, the start's
  messages and the safeguards show and read all three columns.
  - On `podman`, the runs' column comes from two probes shaped as a run
    (`run-write-outside`: the image's root, a read-only tree and the Hub
    socket directory are not writable; `run-log-socket-of-another-space`:
    another space's id does not reach a run's log socket), and from the
    instances' attempts, reused by name and said so, where a run does
    not differ. A record of an earlier release has no runs' column. It is
    read as pending, and the Hub probes again.
  - `resource_limits` is `partial` for runs on `podman`: nothing bounds a
    run's working copy and output while it runs. **With the default
    `isolation.require`, runs on `podman` are therefore refused.**
    (Replaced by C140, below: runs are no longer refused for it.)
    `docs/podman.md` says so and names the smallest mechanism that would
    bound the trees (a project quota, or a filesystem of a bounded size),
    which is not built. A build's scratch tree is not bounded either.
  - On `systemd` and `process`, the runs' column is the instances',
    reused by name.
- **Typed refusals of an output (C139(4)).** Maintenance's `pack` says,
  in a field of its own, whether the content or a limit refused the
  output. Its refusal file starts with `content: ` or `limit: `. A fault
  of the Hub's side (no space, an error of reading or writing) has its
  own exit status (6, or 7 for no space) and no refusal file. The shim's
  `Refusal` has a `kind` (`RefusalKind`). The kind no longer tells a
  limit from a refusal by the words of a message, and a fault of
  packing is an error of the Hub that may be tried again. The output
  stays in the kind's tree for that next try.
- **The log of a run (C139(3)).**
  - The Hub's cap is the runner's log limit
    (`openseat_types::spec::RUN_LOG_LIMIT`, given to the kind as
    `run_log_limit`) plus a margin of 1 MiB.
  - At removal, the log server takes no new connection and keeps what is
    still being sent for 5 seconds. A tail cut then is said by a line.
  - The shim drops a log connection whose write does not finish within 5
    seconds (a frozen Hub) and counts what it lost. It never holds the
    workload.
- **Not seen is not gone, for runs (C139(5)).**
  - A run whose container Podman does not know is lost only when its
    noted scope is empty or gone.
  - A removal acts on the container its note names, and only when its
    labels name the run.
  - A note of a run or of a build that cannot be read is named, with its
    path, by `admin status` and `check` (the new `unreadable_notes` of
    the backend interface).
  - A note of a build written by an earlier release, without a space,
    holds every space's removal until it is healed.
- **One meaning of an end (C139(6)).**
  - On `podman`, a run is `timed_out` from Podman's own times: it ran
    its limit, or to within 1 second of it and ended by `TERM` or
    `KILL`. The shim's exit record is not readable by the Hub on a real
    host, so it is not needed.
  - On every kind, status 0 is a success also where the times cannot be
    read: the helper changed to match.
  - `timed_out`, `oom_killed` and `stopped` carry no exit status on
    `podman`, as on `systemd`.
- **The runner and a missing image (C139(7)).** A run of a version whose
  image has no record is refused with `backend.image_missing`, naming the
  image id, before anything is made.
- **Builds (C139(8)).**
  - A build's log server keeps no handle of a connection that ended.
  - The sweep of builds' leftovers and a build under way exclude each
    other.
  - Each writer of a file written whole has a temporary name of its own,
    and the sweep never removes this process's own.
- **The conformance case of a hostile output** (`refuses_a_hostile_output`)
  no longer fails when a kind prevents an entry. The workload attempts
  each entry (a named pipe, a set-user-id file, a hard link, a link
  leading out) and records whether it was made.
  - An entry that was made must be refused by name.
  - An entry that was not made is accepted only where the caller lists
    it as prevented by the kind's design. The good output is then
    published without it, and the case says so by name.
  - `systemd` lists the set-user-id file (`RestrictSUIDSGID=`).
    `process` and `podman` list none.
  - This mends the `host`, `aarch64` and `userland` jobs.
- **The real Podman checks of runs (C139(9)).**
  - Each check is caught by itself. It prints `F43-CHECK` or
    `F43-FAILED|<check>|<detail>`, and the next check goes on. The test
    fails at the end.
  - RUN-LIMIT prints, when it fails, Podman's raw state, the claims read
    and the notes (`PodmanBackend::run_evidence`).
  - RUN-RESTART's run waits on a gate the test opens, in its Hub socket
    directory, instead of racing a 2-second run.
  - RUN-REMOVED looks at the container (404) and at the run's trees
    (`PodmanBackend::run_tree_left`, asked of maintenance).
  - A new check, RUN-RETENTION, removes a published read-only output by
    the runner's retention path.
  - The documented disk cost of a kept output is three copies at the
    peak, and the run's tree goes when the run is finished.
- Changed statements of tests:
  - On `podman`, `timed_out` and `stopped` runs expect no exit status.
  - `establishment_probes_each_protection` counts six write probes, not
    five.
  - The `check` report of one `systemd` backend
    (`tests/fixtures/check-one-systemd-backend.txt`) has the runs'
    column, one line saying why the runs reuse the instances' attempts,
    and the runs' line of a missing required protection.
  - The helper's end of a unit whose times cannot tell, with status 0, is
    a success.
  - `outlives_the_backend_object` takes an optional `Gate`.
  - The unit test of the removed `over_a_limit` is gone with it; typed
    kinds replace it.
- New tests:
  - In `podman_fake.rs`:
    `a_good_output_is_never_lost_to_a_stop_while_finishing`,
    `a_removal_acts_on_the_container_the_runs_note_names`,
    `a_run_the_runtime_forgot_is_lost_only_once_its_scope_is_empty`,
    `a_fault_of_packing_is_the_hubs_and_never_the_outputs_refusal`,
    `the_tail_of_a_runs_log_is_kept_or_said_to_be_missing`,
    `the_runs_have_probes_of_their_own`,
    `the_sweep_of_builds_leftovers_waits_for_a_build_under_way`,
    `a_build_note_without_a_space_holds_every_spaces_removal`; retention
    in `a_run_is_made_as_planned_succeeds_and_hands_over_its_output`.
  - In `tests/set.rs`: `each_column_gates_its_own_work`.
  - In the shim: `a_frozen_hub_does_not_hold_the_workload`,
    `a_refusal_says_whether_a_limit_or_the_content_refused`,
    `a_failed_write_of_the_archive_is_not_the_trees_refusal`.
  - In `openseat-deploy`: `a_run_whose_image_has_no_record_is_image_missing`.
  - Unit tests of the build log server's handles, of the writers'
    temporary files, and of a record without the runs' column.
  - The fixes of H1, the gating of builds and of runs, H3, DH1, the
    runs' probes, G2-3 and G2-5 were each checked by undoing them: the
    test fails.

### Stage 4, piece 4.3-H: changed after its second review (C140)

- **`resource_limits` means the same on every kind (C140(1)).** It is the
  processor, the memory and the number of processes of the work; disk use
  is not part of it. The runs' column of `podman` is no longer `partial`
  for the runs' trees, and **runs on `podman` are no longer refused by
  the default `isolation.require`**. A record of the establishment taken
  with the old `partial` is not taken: the Hub probes again, and the
  runs' column becomes present.
- **A run's trees are watched while it runs, on `podman` (C140(2)).**
  The shim takes `--watch <bytes>:<entries>:<path>` (up to four) and
  measures each tree every 5 seconds (`openseat_shim::watch`); past a
  limit it ends the workload as at its deadline and exits with 251
  (`TREE_LIMIT_STATUS`). The output is watched against
  `limits.output_size` and `limits.output_files`, the working copy
  against the bundle's limits and the output's together. The kind reads
  251 as the new end `tree_limit` (`RunEnd::TreeLimit`), and the runner
  records it as `run.output_too_large`. A build's scratch tree is watched
  the same way (16 GiB, 2,000,000 entries, constants of the kind), and a
  step ended so fails the build naming the limit.
- **A watch is not a bound (C140(3)).** `docs/podman.md` ("A run's
  trees") and `docs/jobs.md` ("Disk use while a run goes") say so for
  both kinds and name the remedy: a filesystem of its own, or a quota,
  for the runs' directory. `check` prints one line of information
  (`runs' disk (information)`) for each `podman` and `systemd` backend;
  it is never a refusal.
- **Fixes of the review of the first round:**
  - A Hub that stopped after the runner moved a run's output, and before
    it recorded the run's end, deleted the published output when it
    started again. The kind now answers that there is no output to take
    when the place it recorded is gone, and the runner keeps an output
    found in its place when the backend's place is gone (R1).
  - Each API gate asks only the column of its work: deployments and
    rebuilds the instances' and builds', runs the runs'. `admin status`
    is ready when deployments are (R2). `has_protection` and
    `missing_protections` take the `Work` they gate.
  - A fault of the Hub's side while a run is finished is tried again:
    twice as long after each try, up to a minute; the error is said once
    in the run's log after five tries; the run stays to be finished and
    its tree is kept. It is never recorded lost and removed for it (R3).
    The kind's error names the kept tree.
  - The Hub's own reading of its copy of an output is the Hub's fault,
    never the output's refusal (`runs::check_hub_copy`, R4). Whether
    there is an output to take is asked of the kind's tree, and a failure
    to make the Hub's output directory again is said (R6).
  - A run Podman does not know, with no noted scope, is not decided
    (R5): the scope is noted before the start is answered, and a start
    whose scope cannot be noted fails; a note says when nothing was made.
    A removal whose container is gone does the same check first (R14).
  - The log says where it may have a gap across a Hub's stop (R7). The
    shim's last line of lost bytes fits in its wait at the end, and only
    bytes that were not written are counted (R8).
  - A move of a space with jobs, and the warnings of its deployments,
    count the runs' column (R9).
  - A run's limit is compared with the shim's deadline, the limit rounded
    up to whole seconds (R10). An end by `TERM` or `KILL` in the last
    second is still read as the limit's; the documents say why.
  - A temporary file of another process is removed only when that
    process is gone or the file is an hour old (R11).
  - Errors of making or changing entries while unpacking are the
    unpacker's fault, not the content's (`RefusalKind::of_make`, R12).
  - The kind's log cap follows the runner's `runs.log_limit`
    (`kinds::make` takes it, R13).
  - A new note directory is synced into its parent (R16).
  - The sweep of builds' leftovers, skipped six passes in a row, waits up
    to two minutes for the builds under way (R17).
- After the hosted real-Podman checks of 12e27e9:
  - RUN-REMOVED failed on real Podman: the output handed over lies in
    the run's own directory, which the run's removal removes on every
    kind, as `remove_run` says; the runner moves it to its place first.
    The check looked for it where it was handed over. RUN-REMOVED and
    RUN-RETENTION now move it as the runner does, and check the moved
    copy outlives the removal (RUN-RETENTION had passed only because the
    removal had already removed what retention was to remove). The
    in-crate fake's `remove_run` now removes the run's output and work
    copy as the kinds do, and the planned run's test on the Podman
    stand-in moves the output before the removal.
  - The shim kept the ends of the log's pipe it gave the command (held
    by the spawned `Command`) until it exited: a run, or a build's step,
    whose log is a socket ended 10 seconds (the copy's bound at the
    end) after its workload. RUN-LIMIT read 12 s for a limit of 2 s. The
    shim drops them once the command is started, and the watch of the
    run's trees holds no end of the log: its line is written once the
    command has ended. RUN-LIMIT now fails past 2 s, the 5 s grace and
    3 s of margin.
- After the hosted checks of 69da634:
  - The hostile-output case read a plain file left by a prevented
    attempt (the `systemd` unit refuses the set-user-id bit after the
    workload wrote the file) as the hostile entry. Where the kind
    prevented the entry, the case now checks what was published by its
    property: only files and directories, no set-user-id, set-group-id
    or sticky bit, no file of two names, and no name but the page's and
    the attempt's own. Where the entry was made, the refusal must still
    name it.
  - A file of two names is refused by the name the walk meets first, in
    the directory's order; ext4 orders a directory by a hash seeded for
    each filesystem, so the stand-in Podman's test accepts either name.
  - The conformance server wrote its line with `print`, which writes the
    text and its end apart, from a handler of `SIGTERM` that a second
    `SIGTERM` can enter (the shim passes a stop to the group, the first
    process and, as init, every process): two lines were joined. Each
    line is now one write.
- Changed statements of tests:
  - `refuses_a_hostile_output` checks a prevented entry's published
    tree by its entries' properties, not by their names alone;
    `a_hostile_output_is_refused_and_names_its_entry` accepts either
    name of a file of two names.
  - RUN-REMOVED and RUN-RETENTION check the output moved to its place,
    not the one handed over; RUN-LIMIT has an upper bound.
  - `the_runs_have_probes_of_their_own` expects the runs'
    `resource_limits` derived from the instances', not `partial`.
  - The real-Podman record test no longer excepts a `partial` runs'
    `resource_limits`.
  - `stale_temp` takes the file's age: a file of another living process,
    or with no process named, is removed only when old.
  - The `check` report of one `systemd` backend has the information line
    of the runs' disk.
  - `refuses_a_hostile_output` names its entries `qx-…-7`, reads the log
    after the run is finished, and lists the published tree of a
    prevented entry.
- New tests: the shim's watch (`watch.rs` and three in `tests/exec.rs`),
  R1 (`a_good_output_is_never_lost_to_a_stop_while_finishing`, now with
  the runner's move; `an_output_moved_before_the_hub_stopped_is_published_once`),
  R2 (`the_api_gates_each_work_by_its_own_column`), R3
  (`a_fault_of_finishing_a_run_is_tried_again_and_its_output_is_kept`),
  R4 (`a_fault_of_reading_the_hubs_copy_is_no_refusal`), R5 and R14 (in
  `a_run_the_runtime_forgot_is_lost_only_once_its_scope_is_empty`), R9,
  R12, RUN-TREE-WATCH among the real Podman checks, and
  `a_run_with_a_log_socket_ends_with_its_workload` (shim).

### Stage 4, piece 4.3-I: living with images (§5, C81)

- `GET /api/v1/admin/images` answers (it answered `501` since piece
  4.3-D). For each configured image of each backend with images: the id
  its reference resolves to now with its state and platform, and each
  older id recorded under the same name that stored versions still need,
  each with how many versions and spaces are on it
  (`Deployer::image_list`). A backend that cannot list its images fails
  the answer. The CLI has `openseat admin images`.
- `RebuildRequest.image` is accepted (it was refused with `400`). The
  rebuild of piece 4.0-C takes, as its spaces, those whose active
  version runs on an older id of the named image, sorted by name. It is
  refused with `backend.image_unknown` when no backend has the name,
  with `backend.image_unusable` or `backend.image_missing` when the
  current id cannot be used, and with `request.invalid` together with
  `spaces`, `all` or `to_backend`. The event `rebuild.started` names the
  image. The CLI has `openseat admin rebuild --image <NAME>`.
- Keep tags. The `podman` kind tags each image id a stored version or an
  environment needs `localhost/openseat/keep:<id>`, and removes the keep
  tags of ids no longer needed, in its housekeeping (at the start, then
  every hour). It never removes an image. The store has
  `ImageRepo::images_needed`, and the kinds read it through
  `Records::images_needed`. Records that do not know it (the default,
  `MemoryRecords` until told, and `check`) leave every tag as it is.
- A missing image. The kind says which needed ids are gone, in its
  housekeeping and when a start, a run or a create finds the image
  absent (`404`). It tells the records (`Records::note_images`); the Hub
  keeps this in memory (`AbsentImages`, read through
  `Backends::images_absent`). A space whose active version is on such an
  id shows `platform_changed` with the detail `image_missing`
  (`Deployer::image_missing`). A start refused with
  `backend.image_missing` by any kind is noted the same way.
- `openseat-hub detect-interpreters --image <NAME>` starts a self-test
  container from the image of that `[[images]]` entry, tries the usual
  paths, and prints the entry's `python` and `tools` lines for what ran.
  An R it finds is said in a comment and not listed (C108). It stores
  and pulls nothing. `kinds::podman_settings` builds the kind's settings
  for it and for `kinds::make`.
- Documents: docs/podman.md has "Living with images" with the steps of
  updating an image (CUJ-C3), and the command; docs/cli.md has `admin
  images`, `admin rebuild --image` and `detect-interpreters --image`;
  docs/troubleshooting.md says more under `backend.image_missing` and
  `backend.image_unknown`.
- Real-Podman checks: `tests/research/podman-43f.sh` has a section
  `LIVE`, run by default. It builds two images in the job, both `FROM`
  the test image, and takes turns with the new test
  `living_with_images_on_the_real_podman` through gate files: CUJ-OLD-ID,
  CUJ-KEEP, CUJ-PRUNE, CUJ-CONTINUE, CUJ-NEWID, CUJ-OLD-START,
  CUJ-REBUILD, CUJ-UNKEPT and CUJ-GONE, each on a line of its own.
- Changed statements of tests:
  - `in_process.rs`: the image list answers an administrator with `200`
    (an empty list on a `process` backend), not `501`; a rebuild by an
    image no backend has is `backend.image_unknown`, not a `400` about
    the field.
  - `sqlite_pins.rs`: the pin of `src/sqlite/images.rs` counts the new
    statement of `images_needed` (the Postgres store has the same).
- New tests: the store's conformance (`images_needed`), the kind's keep
  pass and detection (unit tests), two on the fake Podman (keep tags;
  a gone image said absent and `backend.image_missing`), two in the
  deployer (`a_rebuild_by_image_takes_the_spaces_on_an_older_id_of_it`,
  `a_start_refused_for_a_missing_image_marks_its_spaces`), the Hub's
  `tests/images.rs`, the CLI's
  `admin_images_lists_the_ids_and_rebuild_takes_an_image`, and the
  output of `detect-interpreters --image`.
- No migration, error code, route or table was added: 139 error codes,
  91 routes, 51 tables, 19 migrations.
### Stage 5, piece 5.1-D1: joined with the main line of stage 4 (4.3-H)

The main line's pieces 4.3-G and 4.3-H, with their fix rounds, are
joined into piece 5.1-D1.

- `CHANGELOG.md` and `check.rs` had conflicts. Both sides are kept:
  `check` lists the backends' notes that cannot be read, and then the
  database's lines.
- The main line adds no table, no column, no store method, no error
  code and no route. The counts stay: 140 error codes, 91 routes, 52
  tables, 20 migrations.
- **The finish of a run is behind the work gate** (C58(2)). On the
  `podman` kind a finish takes the run's output out of its tree, writes
  the kind's note of the finish and removes the run's trees. On the
  `process` kind it removes the work tree. A Hub that may not work now
  does none of this. The run's tree stays as it is, and the Hub that
  may work (this one once its lease is renewed, or the next holder)
  finishes the run.
- The runner tries a finish that keeps an output again. A finish
  refused because the Hub may not work is not counted as a try, and
  nothing is said in the run's log for it.
- The other new backend steps of the main line were already behind the
  gate: the start of a run (with its tree watches), the removal of a
  run, and the sweep of the builds' directories (part of the backend's
  housekeeping).
- Tests:
  `a_run_that_ends_while_the_hub_may_not_work_is_finished_once_it_may`
  (deploy, `jobs`). `while_the_hub_may_not_work_no_step_begins_on_any_backend`
  (exec, `set`) now also says that the finish of a run does not begin;
  before the join it said that a finish ran.

### Stage 5, piece 5.1-C2: changed after the review of 5.1-D1 (C59)

The review of 5.1-D1 also read the third lease round. C59 decides each
point; these are the ones of the lease and the work gate.

- **A Hub that may not work heals nothing** (C59(3)). The heal of a held
  key when a deployment asks to hold it is now behind the work gate,
  like every other heal. A heal skipped at a start is said as skipped:
  `Backends::heal_environments` answers each backend's refusal, never an
  empty list of failures, and the start's recovery stops there, for the
  next holder of the lease. (The finish of a run went behind the gate in
  the join with 4.3-H.)
- **Only the store's own words** (C59(5)). `admin status` says of a run
  whose record could not be read the store's composed cause, not the text
  of the database's error. What a command prints of a database error
  (`init-admin`, `rotate-keys`, `backend open`, `backend assign`,
  `db copy`, and a start that is refused) is the composed cause too; the
  whole text goes to the Hub's log.
- **Every taker of the lease waits for a stalled writer** (C59(8)). A
  command, and `db copy`, ask again for up to 5 seconds when the take
  cannot be answered, as a starting Hub does for up to 35 seconds. A
  refusal of the role's sign-in or of TLS is said at once, by the Hub
  too: `StoreError::is_lasting` tells them apart.
- `tests/write_fence.rs` says what it cannot see: a statement that only
  locks rows, and a statement built at run time.
- Tests: `a_held_key_is_not_healed_while_the_hub_may_not_work` (exec,
  `set`), `while_the_hub_may_not_work_no_step_begins_on_any_backend`
  (now also the heal at start),
  `admin_status_says_only_the_store_s_own_words_of_a_run_it_cannot_read`
  (deploy, `jobs`),
  `a_refusal_of_the_credentials_is_lasting_and_a_lost_connection_is_not`
  (store).

### Stage 5, piece 5.1-D1: changed after its review (C59)

- **Never two databases that both start** (C59(1)). `db copy` writes
  `database_moved` with `state = "pending"` before it commits, and makes
  it `final` after. It holds the lock on the SQLite file and the target's
  lease until the marker is final; the SQLite files are hashed before the
  commit, with the lock still held (`SqliteExport::unchanged`). A Hub on
  SQLite looks at the marker again once it holds the lock. A pending
  marker refuses the old configuration as a final one does. It is
  settled by reading the target under its lease: by `db copy` run again
  (final when the target holds the installation, and nothing is copied
  again; otherwise the marker goes and the copy is made), or by a Hub
  started with the PostgreSQL configuration and the same data directory.
  The marker now names the installation's id and the target's port.
- **An unknown commit is said as unknown** (C59(2)). A `COMMIT` whose
  answer was lost is `CopyError::Unknown`: the message says that the copy
  may have committed, or not, and to run the command again; the marker
  stays pending. A commit the server refused removes the pending marker,
  and says that nothing was committed.
- **The data directory is compared before a holder is displaced**
  (C59(4)). On a schema with tables a starting Hub compares the
  installation's id by a read before it takes the lease, and refuses a
  data directory of another installation without ending the holder's
  sessions. Only while the lease's holder is a `db copy`
  (`PgStore::hub_holder`) does it wait, and compare again under the
  lease.
- **A backup holds nothing readable by others and no lease** (C59(6)).
  The printed `pg_dump` command runs under `umask 077` and leaves out the
  rows of `leases` (`--exclude-table-data`).
- **The marker is read strictly** (C59(7)): one that cannot be read, or
  a dangling link or a directory in its place, refuses with
  `storage.database_moved` and the reason.
- **The copy's transaction has no idle limit** (C59(8)) while the source
  of a large table is read; the commit sets the 2 s of a stalled writer
  again before it reads the lease.
- Tests (C59(9)), in the Hub's library, on PostgreSQL:
  `a_copy_stopped_after_its_commit_leaves_the_old_database_refused`,
  `a_hub_on_the_target_settles_a_pending_marker`,
  `a_commit_whose_answer_is_lost_is_settled_by_running_the_copy_again`,
  `a_lease_lost_during_the_import_commits_nothing_and_leaves_no_marker`,
  `a_hub_started_during_the_command_s_copy_waits_and_starts_on_the_copy`,
  `a_hub_of_another_installation_displaces_no_holder`; and
  `a_marker_that_cannot_be_read_refuses`. In the store:
  `a_commit_without_an_answer_is_unknown`. `tests/db_copy.rs`: the
  backup's dump has mode 0600 under a mask of 022, holds no row of
  `leases`, and the restored Hub waits for no holder; the always-true
  check of 5 seconds is gone from the test of a Hub started during a
  copy.
- Docs: `postgres.md`, `upgrade.md`, `cli.md`, `troubleshooting.md`.

### Stage 4, piece 4.3-K: real moves between `systemd` and `podman` (C78)

- The `podman` kind moves spaces (`src/podman/moving.rs`):
  `space_data_empty`, `hand_over_space` and `take_space` answered
  `Unsupported` and now work, so `Backends::moves` is true for it and a
  rebuild with `to_backend` between a `systemd` and a `podman` backend
  is accepted. A hand-over packs the space's tree with maintenance and
  unpacks it, as the Hub's own, into `moving/.<space>.partial`, renamed
  to `moving/<space>` (the neutral form the helper hands over and
  takes); maintenance then removes the tree. A take counts the neutral
  form by the archive's rules, checks the room, makes the space's tree
  (0700, its container-side id), and has maintenance unpack the Hub's
  archive of it there; the neutral form is then removed.
- Each operation writes a note `<data dir>/podman-moves/<space>`
  (`hand-over` or `take`) whole before its first change and removes it
  after its last. Asked again, it finishes or confirms from the note. A
  refusal by the archive's rules (by the typed `RefusalKind`, naming the
  entry) or for room removes what the operation made and answers
  `refused`: nothing changed, and the frame undoes the move. While a
  note is there, `space_data_empty` refuses: the move is not finished.
  One operation of a space runs at a time in the kind (`busy` else), and
  none while the space is being removed.
- What holds a move on `podman`: a container of this Hub's that names the
  space (`busy`; a stop deletes it), a note of a run or a build of the
  space, an unreadable one included and named (`busy`, C139(5)); a
  container of another installation or none that names the space or
  runs as its id is refused and never touched.
- K-15: the free space for the copies is checked before anything stops.
  Two operations are added to `Backend` (and to `DynBackend`, every kind
  and every test backend): `space_data_size(space) -> Option<u64>` and
  `room_for_move(bytes)`. `Backends::space_data_size_on` and
  `Backends::room_for_move_on` call them by name. The frame of a move
  (`Deployer::move_out`) asks the source's count after the target is
  cleared and before `stopping`; with a count, each of the two backends
  must answer room, else the move ends there with the backend's error
  (`storage.no_space`, or a refusal naming an entry) and the space stays
  where it was. A source that cannot count skips the check and the
  deployment's log says so. `podman` counts with a new maintenance
  operation, `shim maint measure <tree> <answer>` (`MaintOp::Measure`,
  `Maint::measure`), which walks the tree by the archive's rules,
  changes nothing and writes `<bytes> <entries>` into its operation
  directory, read by the Hub with a bound (`OpDir::read_size`); its
  room is the free space of `transfer`, its `data` tree and the Hub's
  data directory, counted per file system, for the archive and the copy
  in each direction. `systemd` answers `None` and room (its helper
  renames, and has no operation that counts). `process` and the test
  backends that do not move answer `Unsupported`; the fake counts its
  files and has knobs for both answers.
- `transfer` has `remove_hub_tree` (the Hub's own tree removed, its
  directories opened first), `measure_hub_tree`, `SIZE` and
  `OpDir::size_path`; `trees::owned` is visible in the crate.
- The refusal of a kind that does not move names `systemd` and `podman`
  (the deployer, the API's `refuse_unless_both_move`, the CLI's help).
- Documents: docs/podman.md has "Moving between the two kinds", with a
  rule for each of modes, set-id bits, the sticky bit, owners, links,
  names, hard links, special files, sparse and very large files, times
  and attributes, the cost of the copies and what holds a move;
  docs/cli.md says that `systemd` and `podman` move and describes the
  check of free space.
- Real-host checks: the Hub's new test `tests/e2e_move.rs`, run by the new
  section `MOVE` of `tests/research/podman-43f.sh` (default; also through
  `scripts/podman-tests.sh`), which builds the helper, the CLI and the
  test, starts the helper as a transient unit on a configuration with a
  `systemd` backend `sys` and the `podman` backend `pod`, and reads one
  `F43-CHECK` or `F43-FAILED|<check>|<detail>` line per check:
  MOVE-SETUP, MOVE-FAIL-HANDOVER, MOVE-FAIL-TAKE, MOVE-TO-PODMAN,
  MOVE-PODMAN-WRITES, MOVE-FAIL-COUNT, MOVE-TO-SYSTEMD,
  MOVE-SYSTEMD-WRITES and MOVE-NOTHING-LEFT. Without both backends the
  test fails, unless `OPENSEAT_SKIP_HOST_TESTS=1` skips it aloud.
- New tests: on the fake Podman, a space handed over and taken with its
  modes and links, repeats confirming, the count and the room; a
  hand-over cut off before its removal finished when asked again; a take
  that fails leaving the neutral form whole, and one cut off given back or
  done again; what a move cannot carry refused by name on both sides (a
  pipe, a second hard link, a long link, a neutral form that is a link, a
  data directory that is not empty); a container or a noted run holding
  the move. In the deployer: a move without room refused before anything
  stops, a source that cannot count moving without the check, a count
  refused by the source ending the move before anything stops. In the
  shim: `maint measure`. Unit tests of the note and of the room.

### Stage 4, piece 4.3-I: changed after its review (C141)

- An id is kept from the moment it is chosen (C141(1)). The `podman`
  kind adds the keep tag when a deployment chooses the image of an
  environment, before the build starts, and at every start of an
  instance and of a run on that id. The hourly pass only adds a tag
  that went missing and removes tags. Before, only the pass added
  tags, so `podman image prune` between a choice and the next pass
  could remove the image.
- Only this installation's keep tags are removed (C141(2)). The kind
  records each id it tagged in `<data dir>/podman-images/keep-tags.json`
  (written whole, then renamed), and the pass removes only recorded
  tags of ids nothing needs. A keep tag it did not record is left, said
  once in the log, and named by `openseat-hub check`. The pass and the
  tag at a choice take one lock, and the pass reads the needed ids
  after it lists the images, so a deployment's tag is never removed by a
  pass that read the needed ids before it (the race of the review's
  I13; the environment's row is stored before its build, and a
  container holds its image while it exists). The store's records
  answer `Unsupported` when no id is needed while versions are stored
  (`ImageRepo::versions_stored`, new): nothing is removed then.
- Missing is decided by asking about the image (C141(3)). After a
  create that answers `404`, the kind inspects the image; only the
  image's own `404` is `backend.image_missing` and marks the id absent.
  A build whose image's inspect answers `404` marks it too. A
  successful inspect or start clears the mark at once, and a backend
  opened again asks again (`Deployer::platform_changed_with`, used by
  `resume_space` without the mark).
- `admin images` and the keep tags say the same (C141(4)). An id is
  listed while a version or an environment refers to it. `ImageIdInfo`
  has `spaces` (now the spaces whose active version is on the id),
  `versions`, the new `environments`, and `examined`; `ImageInfo` has
  `configured`. An id under a name no longer configured is listed,
  marked not configured. The listing never starts a container
  (`Backend::images_listed`, new, with a default that calls `images`;
  `Backends::images_listed`): an image not examined yet is shown as
  such. `ImageRepo::image_use` answers `ImageUseCount`. The CLI's
  columns are `IMAGE WHICH ID STATE PLATFORM SPACES VERSIONS
  ENVIRONMENTS`.
- Smaller points (C141(6)):
  - `rebuild --image` compares the protections of the backends that hold
    the chosen spaces only (`Deployer::backends_of_image_rebuild`).
  - A rebuild by image looks at each space again before its turn, and
    skips one no longer on an older id, with the reason. The image is
    kept in memory, not stored (no migration): after a restart of the
    Hub, a rebuild under way goes on with the spaces it chose.
  - `detect-interpreters --image` waits as long as every candidate may
    take (54 candidates of 11 s and a minute) and reads an answer as
    large as every candidate's whole output can be; meeting either is
    `backend.image_unusable` naming the bound
    (`SelfTest::run_bounded`, `images::detect_bounds`,
    `PodmanBackend::detect_in_image_within`,
    `establish::run_once_within`).
  - The real check's gate files are written whole and renamed.
- The real check (C141(5)). `living_with_images_on_the_real_podman`
  and the section `LIVE` now stop the first instance before the gate
  `kept`, check that no container is on the old id, and prune with only
  the keep tag holding it: CUJ-PRUNE fails without the tag. A dangling
  control image shows that the prune removes what nothing holds. The
  keep tag comes from the start alone. CUJ-CONTINUE is replaced by
  CUJ-STARTED (the instance answered and was stopped). The check covers
  the backend, not a whole Hub: `admin images`, `rebuild --image`, a
  deployment's build and the store's needed ids through a Hub are piece
  4.3-L's.
- Changed statements of tests:
  - `podman_fake.rs`, `a_gone_image_versions_need_is_said_absent_and_image_missing`:
    a create `404` while the image is there is not
    `backend.image_missing` and marks nothing; only one whose image's
    inspect also answers `404` is.
  - the store's conformance (`image_use`): it counts versions, spaces
    whose active version is on the id, and environments, and checks
    `versions_stored`.
  - `sqlite_pins.rs`: the pin of `src/sqlite/images.rs` counts the
    statements of `image_use` and `versions_stored`.
  - the CLI's `admin_images_lists_the_ids_and_rebuild_takes_an_image`:
    the new columns, an image not examined, and a retired name.
- New tests: `an_id_is_kept_from_the_moment_it_is_chosen`,
  `only_the_keep_tags_this_hub_added_are_removed`,
  `a_build_says_its_image_absent_and_a_start_clears_the_mark` and
  `detection_says_which_bound_it_met` (fake Podman);
  `the_bounds_of_detection_hold_every_candidate` (unit);
  `an_empty_list_while_versions_exist_says_nothing` (deployer's
  records); `a_space_moved_onto_the_current_id_before_its_turn_is_skipped`
  (deployer); `an_older_id_is_listed_while_anything_refers_to_it` and
  `a_rebuild_by_image_checks_only_the_backends_of_its_spaces` (Hub).
- No migration, error code, route or table was added: 139 error codes,
  91 routes, 51 tables, 19 migrations.

### Stage 4, piece 4.3-K, after its first review (C142)

- One whole copy at every moment (C142(1)). The note of a `podman` move
  has two more words: `handed-over` (the neutral form is whole) and
  `taken` (the space's tree here is whole). Each is written before the
  side removes the copy it no longer needs; in that state a repeat or an
  undo only continues the removal and never reads or removes the whole
  copy. A removal cut off by a stop of the Hub or by its own time limit
  is continued from the note. A state the note does not explain is an
  error that names the note and the paths. Before, a take cut off during
  the removal of the neutral form, then undone, could remove the only
  copy.
- Durable before the other copy goes (C142(2)). The hand-over syncs the
  partial form's file system before the rename; the take's maintenance
  container syncs the space's tree (`syncfs`) before it answers. The
  note is written and synced after that, and before any removal.
- What the archive cannot carry is refused by name (C142(3)). A file of
  8 GiB or more (`archive::MAX_SIZE`, the most the header holds) is
  refused, by the count before anything stops and again by the packer;
  no size is cut any more (`octal` refuses a number that does not fit).
  An archive with a size the header cannot hold, or that goes on after
  its end marker, is refused. Moves pack and unpack by `Rules::MOVE`
  (`shim maint pack|unpack ... --move`): attributes of the `user` and
  `trusted` namespaces and POSIX ACLs are refused by name in both
  directions. Other crossings keep `Rules::TREE`. The count
  (`archive::measure`) applies every rule the packer applies.
- What is carried (C142(4)): the set-group-id bit of directories, and the
  times of files, directories and links to the second. Times before 1970
  and parts of a second are not carried; docs/podman.md says so, and
  that the helper does not keep a directory's set-group-id bit.
- A step that cleaned up says so (C142(5)). A hand-over or a take that
  failed and removed what it made answers a typed refusal (no space as
  `storage.no_space`, a time limit, or the archive's reason), so that the
  frame gives the space back at once. The shim's `unpack` writes its
  refusal and exits 1, 6 for a fault and 7 for no space. An unreadable
  note is an error naming its path (`backend.runtime_refused`), never
  read as "nothing changed".
- The count is an estimate (C142(6)): bytes plus 5 KiB for each entry
  (`moving::estimate`, `ENTRY_OVERHEAD`), and a file or directory that
  disappears while it is counted is left out. The time limit of a
  crossing grows with it (`moving::move_limit`). From `systemd`, the take
  checks its room and a refusal gives the space back: a stated departure
  from K-15 until the helper counts (docs/podman.md, docs/cli.md).
- The kind holds what the frame holds (C142(7)). While a note of a
  space's move exists, the `podman` kind refuses a start, a run, a build,
  the preparation of the data and the removal of that space, across a
  restart of the Hub. `space_data_size` refuses too, as
  `space_data_empty` does. A note of a space that no longer exists is
  named by `check` and removed by the space's removal. The notes'
  directory must be the Hub's user's with mode 0700, and a note is read
  with a bound. `Backends::space_data_size_on` and `room_for_move_on`
  wait behind the work gate as the other steps of a move do.
- The removal's maintenance container still mounts the kind's whole
  `data/spaces`: a tree cannot be removed through a mount of itself. This
  is stated in docs/podman.md.
- The real test (C142(8)). `tests/e2e_move.rs` adds a failure of the
  deployment after the take in both directions (the application refuses
  to start on the side a file `fail-at` names), so the give-back runs
  from `podman` and from `systemd` (MOVE-FAIL-DEPLOY-PODMAN,
  MOVE-FAIL-DEPLOY-SYSTEMD); a stop of the Hub in the middle of a move
  with a file of 300 MiB, the cut step repeated after the start
  (MOVE-RESTART); the times of entries in the compared tree; a check
  after each move that nothing is left in the Hub's data directory, on
  the `systemd` side and on the `podman` side (asked of the script, which
  looks as root). MOVE-FAIL-TAKE must name `second-name`. Every move and
  CLI call has a bound of time. The section `MOVE` of
  `tests/research/podman-43f.sh` runs the helper as a unit named for the
  run and fails if another process listens on the helper's socket, runs
  the test in a scope of its own stopped at a bound, answers the test's
  questions about the `podman` side, stops only this run's units, leaves
  shared runtime directories as they are, and removes the containers of
  its Hub and its spaces' data after the run (MOVE-CLEAN).
- New tests: on the fake Podman, a removal cut off after each entry in
  turn, then repeated and undone, keeps the whole copy; the crossings of
  a move are asked with `--move`; a crossing that cleaned up answers a
  typed refusal; an unreadable note is named and never read as nothing
  changed; while a note is there nothing of the space starts or is
  removed. In the shim: a sparse file of 8 GiB refused by name, input
  after the end refused, a directory's set-group-id bit and every
  entry's time carried, attributes and ACLs refused by name, a count
  that leaves out what disappears. In the deployer: the count comes
  before the first stop.
- No migration, error code, route or table was added: 139 error codes,
  91 routes, 51 tables, 19 migrations.

### Stage 4, piece 4.3-L: the neutral suite on `podman`, and CUJ-C3 through a running Hub

- The neutral suite (C46) knows a third backend: `OPENSEAT_TEST_BACKEND=podman`
  (`TestBackend::Podman` in `crates/openseat-hub/tests/common/mod.rs`). Its
  Hub takes its whole configuration from `OPENSEAT_HOST_CONFIG` (the
  `podman` backend and the test image), on the test's port and with the
  test's `[content]` table (`common::fresh_podman_config`). Each test
  empties the shared data directory first, but keeps the entries whose
  names begin with `podman-`: the kind's records of images and
  environments, its notes and the installation's id, which name what
  outlives a Hub on the host. A test checks that it runs as the owner of
  that directory. `mechanism_only` skips on `podman` as on `systemd`.
  `common::trees_in_hub_data_only` skips, by name, a part that reads the
  environments in the Hub's data directory, which this kind keeps in its
  own trees. `common::left_out_on_podman(what, row)` prints
  `LEFT OUT on podman (<row>): <what>` for a part a decision keeps off the
  kind. A Hub on `podman` has three minutes to answer at its start (it
  establishes its protections before it listens). A failed test on
  `podman` prints the end of its Hub's log.
- Left out on `podman`, by name: the R tests of `e2e_jobs` (C108), its
  Quarto and Pandoc tests (C138(4): a run's tools come from the image's
  record, and the test image has neither), and the build step of a
  content type in `e2e_unstable_parts` (C138(10)). `e2e_scheduler` writes
  the `podman` configuration too and deletes its spaces at its end on
  every backend but `process`. The test image gains bash, for the
  scripts of the suite.
- The value of an unknown test backend in the `check` job's step is now
  `nonesuch`; the message names `process`, `systemd` and `podman`.
- CUJ-C3 through a running Hub (C141(5)): the new test
  `crates/openseat-hub/tests/e2e_images.rs` deploys two spaces on an
  image, and with the section `CUJ` of `tests/research/podman-43f.sh`,
  which does the operator's Podman commands, checks each step: the keep
  tag from the moment the image was chosen, the reference moved, the
  instance that goes on across the Hub's restart, `admin images` with the
  new id current and the old one older with both spaces, a prune with no
  container on the old id that leaves it, a new instance of the old
  version on the old id, `admin rebuild --image`, `admin images` with no
  space on the old id but its retained versions, and once each space
  keeps one version and the unused environment is removed, the old id
  neither listed nor in the store's ids needed, its keep tag gone and a
  prune that removes it. Without the host the test fails, unless
  `OPENSEAT_SKIP_HOST_TESTS=1` skips it aloud.
- `tests/research/podman-43f.sh` has the sections `NEUTRAL` and `CUJ`
  (default, before `MOVE`): each test of the nine files runs alone, as the
  Hub's user, under a time limit, and prints a `NEUTRAL-<file>::<test>`
  line; what a test left out is printed as a `NEUTRAL-LEFT` line with its
  decision; a failure prints its panics, its output's end, the runtime's
  containers and events of its time, and the suite's containers are then
  removed. Both sections print the runtime's containers before they
  begin and bound every step with `timeout`.
- The `podman` job of `platforms.yml` installs uv and Python 3.13 and
  lets the Hub's user into the checkout, as the `aarch64` job does, and
  may take four hours.
- No product code, migration, error code, route or table was changed.

### Stage 4, piece 4.3-L: a container compared with its plan on a Podman that leaves empty fields out (C143)

- Found on a test host with Podman 5.7.0 (systemd 259, crun 1.21),
  accepted there by `accept_version`: the establishment refused the
  runtime for four differences of the version.
  `crates/openseat-exec/src/podman/drift.rs` now compares every container
  (probes, instances, runs, build steps and maintenance containers: all go
  through `drift::differences`) so:
  - a time zone, sysctl list or `HostConfig.Init` that `inspect` leaves
    out is the field empty, on every version, since the plan asks for none
    (C143(1)); the version list `OMITS_EMPTY` is gone. Present with a
    value, each is still a difference naming its field;
  - `org.systemd.property.KillSignal` and
    `org.systemd.property.TimeoutStopUSec`, which Podman 5.7 adds at
    `init`, are accepted only when they say the plan's stop signal (15) and
    stop timeout (`uint64 <microseconds>`, read strictly:
    `drift::derived_annotation_right`) (C143(2)). Another value, another
    `org.systemd.property.*` key or any other annotation not in the plan
    is refused as before.
- Nothing else changes for another version (C143(3)): it is refused unless
  `accept_version` names it, `check` warns, and every protection is still
  established by its probe.
- The real-host scripts and tests take `OPENSEAT_TEST_PODMAN_ACCEPT_VERSION`
  (C143(4)): set to an exact version, every configuration that
  `tests/research/podman-step0b.sh` and `podman-43f.sh` write, and those
  the tests write (`common::accept_podman_version`, the conformance test),
  names it as `accept_version`; the scripts print an INFO line that it is
  not a tested version. Under it, step0b's V4 reports a host default
  system-call filter other than the pinned source as information.
- Tests (`crates/openseat-exec/tests/podman_api.rs`):
  `an_absent_key_is_empty_on_every_version_and_a_value_is_a_difference`
  and `the_derived_stop_annotations_are_taken_only_when_they_say_the_plans`
  (an instance and a maintenance container: each tolerated shape passes; a
  wrong signal, a wrong or unreadable timeout and an unknown
  `org.systemd.property.*` key are refused).

### Stage 5, piece 5.1-D1: changed after the hosted CI of the join

- The neutral suite (`tests/e2e_fastapi.rs`) on PostgreSQL: `backup`
  succeeds, writes the keys, `layout_version` and `database.toml` with
  mode 0600 and without the password, prints the `pg_dump` command under
  `umask 077` without the rows of `leases`, and refuses a second time into
  the same directory. It said that `backup` refuses until 5.1-D1.
- Docs that still said `backup` on PostgreSQL and moving from SQLite come
  later: `install.md`, `configuration.md`, `troubleshooting.md`
  (`storage.database_unsupported`); and the example configuration
  (`packaging/hub.toml.example`, `crates/openseat-types/hub.example.toml`),
  which still said that the Hub refuses to start on PostgreSQL.
- `tests/e2e/upgrade.sh`, step 3b: the PostgreSQL server is started and
  waited for. On the hosted runner the package's service was not active
  after `apt-get install postgresql`, and the step stopped at the reload
  of `pg_hba.conf`. The step now starts the cluster's unit (making the
  cluster when there is none), waits up to 60 s for `pg_isready` on the
  socket, reloads with `pg_ctlcluster`, uses the cluster's port, adds its
  `pg_hba.conf` line once, and makes the role and an empty database so
  that it can run again on the same host. A failure prints the clusters,
  the units and journal of PostgreSQL, and the end of the cluster's log.
- The Hub's library built without the feature `postgres` (CI's "Test the
  Hub without the Connect extension"): the test
  `sqlite_is_opened_as_before_and_postgres_after_its_checks` expected the
  password file to be read before opening, which only a build with
  PostgreSQL does; that part now runs only in such a build. The step had
  not run in CI since the test changed, because the step before it failed.

### Stage 4, pieces 4.3-K and 4.3-I, after the review of their fixes (C144)

- A count before a move no longer stops the space's work (C144(1)). The
  `podman` kind's count holds the space only against another count and
  a move; starts, runs and builds go on meanwhile. The kind refuses them
  once the move's note exists, and the hand-over counts the stopped
  space again before the copy. A move's hold also waits for a start of
  the space that is under way, and a start waits for an operation of a
  move: no start can slip in between a check and the hand-over.
- A keep tag names the installation (C144(2)):
  `localhost/openseat/keep/<installation>:<id>`, with the installation's
  id from `<data dir>/podman-installation-id`. Two installations that
  share the runtime user and need the same image each keep their own tag,
  and neither removes the other's. A tag of the old form
  (`localhost/openseat/keep:<id>`) the installation recorded is replaced
  at the first housekeeping: the new tag is added before the old one is
  removed, so the image is never without a tag. The record only shrinks
  now. A Hub whose store says that no id is needed (an empty database)
  removes no tag, and says so once in its log. The record is read and
  written off the async threads, the housekeeping lists the images
  before it takes its lock, a start does not tag again an id
  already tagged, and a tag that fails at a start is said in the log
  and repaired by the housekeeping instead of failing the start.
- The real test cuts a step off at a named phase (C144(3)). MOVE-RESTART
  kills the Hub while the `podman` take is under way (its note says
  `take`, the neutral form is there), checks that the note still says
  `take`, and that the restarted Hub says it repeated that take before
  it undid the move. MOVE-FAIL-HANDOVER-PODMAN makes the `podman`
  hand-over refuse past the count (a pipe the instance makes as it
  stops); MOVE-FAIL-TAKE-SYSTEMD makes the helper refuse its take. The
  frame says in its log when it repeats an operation to its end before an
  undo.
- A state the note cannot explain keeps its note (C144(4)): a `hand-over`
  note with neither the data nor the neutral form there is an error that
  names the note, and the partial copy stays for the operator.
- An undo of a `podman` hand-over that renamed its whole copy into place
  but had not yet said so keeps the data here and removes the neutral
  form. `moving/` must be a directory of the Hub's user's, closed to
  others, as `podman-moves/` must. A build step whose image went away is
  `backend.image_missing`, as a start is. `admin images` reads each image
  once at a time per backend, and `VERSIONS` counts the retained versions
  apart from the active ones, which `SPACES` counts.
- The undo of a hand-over the source refuses by the move's rules now ends
  (found by the first real run of MOVE). The helper's take, which
  confirms data in place by walking it, refused the same entry (a pipe)
  as the hand-over, and the undo was tried again without end with the
  space stopped. When the source refuses its hand-over again, the undo
  keeps its phase, and a take and a hand-over both refused end it when
  the source's data directory is there and not empty: the data never
  left it.
- The documents say where the 8 GiB bound is checked from each side.

### Stage 4, piece 4.3-L: from the runs on a test host with Podman 5.7

- `tests/research/podman-43f.sh`: the Hub's tests (NEUTRAL, CUJ, MOVE) run
  as the Hub's user from the checkout. Calls of the runtime user's and the Hub's user's helpers are bounded by
  `CALL_LIMIT` (`timeout` cannot run a shell function). A failed listing
  of a test program says why.
- The neutral suite runs in an image of its own,
  `tests/images/podman-neutral.Containerfile` (Python 3.13 on glibc, uv),
  since on Alpine the Shiny fixture's `libsass` has no wheel and needs a
  compiler. The other sections keep the Alpine test image.
- `e2e_images` reads the store's ids needed with the Hub stopped (the Hub
  holds its SQLite file while it runs); CUJ-HUB-UNKEPT waits for the
  Hub's clean-up. `e2e_unstable_parts` sets its copied content types to
  0644 whatever the checkout's mode.
- On the test host (Ubuntu 26.04, x86_64, Podman 5.7.0 accepted by the
  switch): NEUTRAL 42 tests listed, 0 failed, of which 15 were left out
  whole and wrongly counted as passed (see the review's fixes below for
  the counts that tell them apart); CUJ-HUB 17 checks passed; MOVE 15
  passed; the earlier sections passed in the run before.

### Stage 4, piece 4.3-L: the sources of liveness are tried on a running container

- Fixed: on a Hub that took its stored record with nothing running, the
  `podman` kind tried its sources of liveness on the first container it
  started, also when that container had already ended. A run that exits
  at once has, in Podman's inspect, no conmon pid and no cgroup; the
  kind found no source, failed the run's start (the run was recorded
  `lost` and not tried again, though it had run) and refused every later
  start of that backend until the Hub restarted. Seen on the hosted
  aarch64 job (`e2e_jobs`, a run that exits with 1 started before a
  run that sleeps). The sources are now tried only while Podman reports
  the container running, and the verdict is kept only when it still
  runs after the test; an ended container leaves them for the next
  start. A running container whose conmon pid or cgroup Podman does not
  name yet is asked again for up to 5 seconds; past that the sources are
  tried on what it shows and refuse as before.
- The fake runtime of the tests answers, for an ended run's container,
  no conmon pid and no cgroup when asked to, and can name them late;
  `the_sources_are_tested_only_on_a_container_that_runs` covers both.

### Stage 4, piece 4.3-L: what the `podman` job being required means (C148(5))

- `platforms.yml` says when it runs (after a push to `main`, and when it
  is asked for) and no longer that its jobs do not gate a change; the
  `podman` job's failure fails the workflow run, once a change is
  merged. `docs/platforms.md` says the same.

### Stage 4, piece 4.3-L: a move note that cannot be read is told to the owner without its path (C148(4))

- A start, run or build the `podman` kind refuses because the note of
  the space's move cannot be read tells the owner the space, that the
  note cannot be read and that nothing was started; the path and the
  reason are in the Hub's log. The refusal is marked as made before
  anything, so a run is tried again under the job's retries, with an
  attempt used, and an instance's start is no crash. The operator's
  move commands still name the path.

### Stage 4, piece 4.3-L: the keep tag is decided under the image's lock (C148(3))

- A start decides whether its image has the installation's keep tag
  under a lock of that image, which the housekeeping takes to remove the
  image's tag, and holds it until what it starts exists. A tag the
  housekeeping removed after the start's look is seen, and added again;
  the housekeeping leaves the tag of an image a start holds, or chose
  after it read the ids needed, for its next pass. Before, a start that
  saw the tag in its look did not wait for the housekeeping, which
  could remove the tag between the look and the start.
- No lock of the whole backend is left: the housekeeping no longer holds
  one while it removes tags. The lock of an image that is gone is
  dropped.
- The fake runtime of the tests can answer a look at an image late;
  `a_tag_the_pass_removes_after_a_starts_look_is_there_when_it_starts`
  uses it.

### Stage 4, piece 4.3-L: a refusal of the runtime that stands made nothing, and is tried again (C148(1), C148(2))

- While the `podman` kind refuses its runtime (no source of liveness
  sees the runtime user's containers), the start of a run or of an
  instance it refuses on that ground says that nothing was started.
  Before, a run's first attempt so refused was recorded `run.lost`,
  given up and counted as a unit of unknown state of its space, and an
  instance's start counted as the application ending at its start.
- The Hub holds every waiting run on a backend that refuses its
  runtime, the first attempt as much as a retry, while the refusal
  stands; the log names each run so held once, with the refusal, at the
  level an operator reads. (C149 changed when the refusal ends, and
  which runs are held; see its section.)
- The Hub looks every 30 seconds whether a backend refuses its runtime,
  and while it does, has the kind try the refusal again at once, and
  then after 10 seconds, doubled each time up to 5 minutes
  (`Backend::retry_runtime`, a new operation of the backend interface):
  the `podman` kind tests its sources of liveness on a running instance
  of the Hub's, and starts no probe and touches nothing that runs.
  Before, the refusal stood until the Hub restarted. With nothing
  running, this round left the sources untried for the next start, so a
  try withdrew the refusal without a test; C149 changed that.

### Stage 4, piece 4.3-L: the `podman` job is required (C145(6))

- The `podman` job of `platforms.yml` is required on both hosted
  architectures: it no longer runs with `continue-on-error`. Its hosted
  run passed with the neutral suite, the images journey through a Hub
  (CUJ-C3) and the moves, and a run of the sections IMAGE, NEUTRAL, CUJ
  and MOVE on a test host with Podman 5.7 passed with nothing failed.

### Stage 4, piece 4.3-L: a neutral form no move explains is named (C147(4))

- `openseat admin status` and `openseat-hub check` name the neutral form
  `moving/<space>` of a space on a `podman` backend that has no note of
  a move there and no move under way in the store: every start of that
  space is refused while it is there, and before, only the start errors
  pointed at it. The records of the set of backends say whether a move
  of a space is under way (`Records::move_under_way`: a space of the
  running or an unsettled rebuild that is `deploying` with a phase);
  `check`, which reads no moves, names it with that condition.

### Stage 4, piece 4.3-L: a verdict on the sources of liveness stands (C147(5))

- Fixed: of two starts that tested the sources of liveness at once, the
  later one stored its verdict over the first; a container whose proofs
  Podman named late could so replace a verdict a running container had
  just proven, and refuse every later start until the Hub restarted. The
  verdict stored first now stands, and a start is refused only when the
  verdict in effect finds no source. (That a look which fails during the
  bounded wait no longer fails the start came with C146(4).)
- A run stopped after its runtime was refused says so after the refusal's
  own text, separated by a semicolon.

### Stage 4, piece 4.3-L: the keep tag is asked for only when missing (C147(2))

- Fixed: every start, run and build on `podman` called the runtime's
  `tag` while it held one lock of the whole backend, so one slow tag
  call (Podman's image store busy) held up every start in line. The look
  at the image every start makes now decides: the tag is added only when
  the image's tags do not name the installation's. The pass of the keep
  tags holds its lock for writing; starts hold it for reading, with one
  lock per image across the tag call.
- The fake runtime of the tests names the tags added in an image's
  inspect, and can make the tag call of one image slow.

### Stage 4, piece 4.3-L: refusals before anything was made say so (C147(1), C147(3))

- Fixed: a start, run or build the `podman` kind refused because an
  image's keep tag could not be added, or because the space's data is in
  the neutral form or under the note of a move, made no container, but
  its error did not say so. The runner then counted a unit of unknown
  state, recorded the run `lost` and never tried it again; the
  dispatcher counted the instance as ending at its start (toward
  `space.crash_loop`, and failing a deployment's candidate as the
  content's fault). The errors now carry the mark of a refusal made
  before anything was made (`openseat_exec::error::mark_not_started`),
  read by `refused_before_start`: the runner records the refusal's code,
  counts no unit, and tries the run again under the job's `retries`;
  the dispatcher refuses the start without a crash.
- The refusals of a move tell the owner the space and its state ("in the
  middle of a move", what the note says); the path of the note or of the
  neutral form goes to the Hub's log only.

### Stage 4, piece 4.3-L: a run started before its runtime was refused (C146(4))

- A run whose container started before the `podman` kind refused its
  runtime (no source of liveness, C134(1)) is stopped by the kind, which
  keeps what it made; the start answers the refusal's own code marked as
  a run that started and was stopped. The Hub records the run
  `backend.runtime_refused` (state `failed`), not `lost`, with no unit
  of unknown state, then removes it. It is tried again under the job's
  `retries`; the retry waits, queued, while the backend's refusal stands
  (`Backend::runtime_refusal`, which the `systemd` and `testing` kinds
  answer `None`), and starts once the backend is established again. A
  run the kind could not stop is answered without the mark, as a start
  whose outcome is not known, as before.
- A look at the started container that fails while the sources are
  tested decides nothing: the run started, and the next start tests
  them (it used to fail the start).
- The fake backend has `RunBehaviour::StartedThenRefused` and
  `set_runtime_refusal`; the fake runtime of the `podman` tests can fail
  the n-th look at a running run's container.

### Stage 4, piece 4.3-L: the review's fixes (C145(3), C145(4))

- What the neutral suite leaves out on `podman` is a fixed list in
  `tests/research/podman-43f.sh` (`neutral_left_out`): each line a test
  prints for what it leaves out, with its decision row, and whether the
  whole test is left out. The run compares the lines with the list and
  fails on a difference either way (NEUTRAL-LIST); a test left out whole
  is reported `LEFT-OUT`, never PASS, and NEUTRAL counts tests run and
  tests left out apart.
- The tests of published outputs, their retention, old versions'
  outputs, a failing run, cancelling a deployment's run, hostile output
  and output limits in `e2e_jobs` no longer need Quarto: their output is
  written by a script of the bundle, with the test content type
  `output-script` (`tests/fixtures/output-type`, project
  `tests/fixtures/output-script`), so they run on `podman`. The Quarto
  document test keeps what is Quarto's: the render, its resources, and
  Quarto's own words when a render fails. Left out whole on `podman`
  are only the tests all of which need Quarto, Pandoc or R (C145(3),
  C108) and those whose runs wait for files of the test's directory
  (C46).
- The build step test of `e2e_unstable_parts` checks on `podman` that the
  deployment is refused when it is planned, with `plan.tool_unavailable`
  (C138(10)), instead of returning.
- The part of `e2e_sessions` that reads the environments in the Hub's
  data directory names its own row, C89 (the kind's trees are its own).
- The script changes no access of the machine (C145(4)): the access
  entries for the Hub's user are gone; where that user cannot reach the
  checkout, the script names the closed directory and stops.
- CUJ-UNKEPT and CUJ-HUB-UNKEPT judge only on the runtime's answers: the
  old id must still be there, and a runtime that does not answer fails
  the check instead of reading as "no keep tag".
- The suite's directory of content types on `podman` is
  `/run/openseat-podman-test-types`, its own, made only when absent and
  removed only when the run made it.
- A test on `podman` empties its data directory only when it holds
  `.openseat-test-data`, a file of root's that the script writes into the
  data directories it makes.
- `e2e_variants` sets its content type's file to 0644: on the hosted
  runners the umask left it open to the group, and the Hub skipped it
  (all four tests failed with "no content type `page`").
- The neutral image has g++, gcc and the C library's headers from
  Debian's archive (not pinned): `libsass` has no wheel for glibc on
  aarch64 and is built from source there.
- On the test host (Ubuntu 26.04, x86_64, Podman 5.7.0 accepted by the
  switch), before the merge of the main line's fix round 3 and before
  the two points above: NEUTRAL 34 tests run, 0 failed, 9 left out whole,
  the left-out lines equal to the fixed list (24 lines); CUJ-HUB 17
  checks passed; IMAGE passed.

### Stage 5, piece 5.1-D2: the copy back to SQLite

- `openseat-hub db copy --config <postgres> --to <sqlite>` copies an
  installation from PostgreSQL back to a new SQLite file. Both
  configurations must name the same data directory. It takes the lock on
  the SQLite file's place and the schema's `hub` lease (holder `db-copy`),
  refuses another schema version, another installation, and a file or a
  side file at the SQLite place, reads every table but `leases` and
  `schema_migrations` in one `REPEATABLE READ READ ONLY` transaction,
  builds `hub.db.copying` by the release's migrations, compares every
  table's count and SHA-256, checks the references, and commits.
- Around the rename into place it writes `database_moved` with
  `state = "pending"` and the new key `to = "sqlite"`, and removes it when
  the file is in place; the lease and the lock are given up only after
  that. A missing `to` means `postgres`, as markers written by 5.1-D1. A
  final marker with `to = "sqlite"`, or an unknown `to`, is unreadable and
  refused.
- A pending copy-back marker is settled by running the same command again
  or by starting a Hub on PostgreSQL, under the lease: the marker is
  removed when the new SQLite database holds the installation, and written
  again as final `to = "postgres"` when there is no SQLite database. A Hub
  on SQLite refuses it.
- New rule: a Hub, `backup` and `rotate-keys` on PostgreSQL refuse with
  `storage.database_moved`, and `check` reports `MOVED`, when the data
  directory holds `hub.db` and no `database_moved` names this PostgreSQL
  database, or when the marker names another one.
- The store: `PgStore::begin_export` and `PgExport` (a `Source`),
  `SqliteStore::lock_target`, `SqliteTarget`, `SqliteImport` (a
  `Target`), and `ident::insert_values`.
- The test `a_hub_started_on_the_target_during_a_copy_waits_for_it` writes
  the final marker after its own copy, as `db copy` does; without it the
  new rule refuses the Hub on PostgreSQL.
- Docs: `postgres.md` ("Back to SQLite"), `upgrade.md` (the way back),
  `cli.md`, `configuration.md` and `troubleshooting.md`
  (`storage.database_moved`, `storage.database_unsupported`) no longer say
  that the copy back comes later.

### Stage 4, pieces 4.3-K and 4.3-I, after the review of their second fixes (C145)

- The neutral form counts on `podman` as on `systemd` (C145(1)). While
  `moving/<space>` exists, the `podman` kind refuses starts, runs, builds
  and the preparation of the space, naming it, and does not answer
  whether the space's data is empty. A neutral form beside data here with
  no note (a start after the hand-over, a removal that was not durable, a
  note removed by hand) is a state the note cannot explain: the hand-over
  and the take refuse it naming the neutral form, both copies stay, and
  the frame keeps the space held. Before, the undo could end with "the
  data never left" in that state and run the space on stale data.
- Runs, builds and preparations are registered under the lock a move's
  operation takes its hold with, before they look at the note and the
  neutral form, as starts are; a move's operation waits for one under way
  (A3).
- A keep tag that cannot be added fails the start, the run or the build
  again (C145(2)), with `backend.runtime_unavailable`, which the caller
  may repeat. The runtime is asked at every start, so a tag removed behind
  the Hub's back is added again; the Hub no longer remembers which ids it
  tagged.
- An undo that ended on a later try says so in the rebuild's reason, no
  longer that the Hub stopped. MOVE-FAIL-TAKE-SYSTEMD says when the test
  removed its directory in plain words.
- A Hub that let go of its runs no longer stops a run that is cancelled
  after that (C136(2)). The look at a going run asked whether the Hub had
  let go before it read whether the run was cancelled, so a cancel made
  between the two was carried out by this Hub. The look now asks again
  after the read, right before each stop, and so does the stop that a
  cancel starts in the background. Hosted CI showed it as a rare failure
  of `a_cancel_after_the_hub_let_go_of_its_runs_is_carried_out_by_the_next_hub`.
  The new test `a_look_that_reads_a_cancel_made_after_the_release_stops_nothing`
  holds the look's read at the test store (`Faulty::hold`), so it reaches
  that moment every time.
- The test `a_settings_patch_keeps_the_schedule_its_mark_and_its_pause`
  reads the schedule's row to compare with only once the scheduler has
  worked out its next firing. A look of the scheduler between the two
  reads wrote `next_at`, which a paused schedule keeps too, and the test
  failed in hosted CI on PostgreSQL; a look at the same moment on SQLite
  writes the same. The store and the scheduler are unchanged.
- The test `a_run_the_backend_keeps_refusing_to_report_on_ends_as_lost`
  sweeps the runs directory only after the task that carried the lost run
  has asked for its removal. The end of a run is stored before its traces
  are removed (C128(5)), and the sweep leaves a run alone while its task
  is still there; a sweep that came in between skipped the run, and the
  test failed in hosted CI on PostgreSQL. The runner and the sweep are
  unchanged.
- The test `nothing_of_a_space_falls_through_to_another_backend` stops
  backend `b` and clears what the backends were asked only after the run
  it ran there has had its traces removed. That removal comes after the
  run's end is stored (C128(5)) and is work of the backend while it was
  open; when it landed after the clear it was counted as a call to the
  stopped backend. A stopped backend still stops and removes what was
  under way on it, as `docs/configuration.md` says; nothing in the Hub
  changed.

### Stage 5, piece 5.1-D2: changed after the review of the copy back (C61)

- A pending `database_moved` of a copy back is settled only under the
  lock at the SQLite database's place, by a rerun of `db copy` or a
  starting Hub on PostgreSQL, so never while the copy that wrote it still
  runs. A Hub that finds the lock held refuses with
  `storage.database_in_use` ("the copy still runs"). The copy looks at its
  lease again before its rename, before it marks the source, and before it
  removes the marker; a lease lost there stops it with the marker pending
  (C61(1)).
- The PostgreSQL database says itself that it was left: once the SQLite
  file is in place, the copy back writes a row `database-left` into
  `leases`, which never runs out. A Hub, `backup` and `rotate-keys` refuse
  such a database with `storage.database_moved`, and `check` says MOVED,
  from any host and data directory. A settling that finds the copy's file
  in place writes the mark before it removes the marker. A copy into such a
  schema is refused, as a schema with rows is (C61(2)).
  `PgStore::mark_left` (kind R) and `PgStore::left`.
- A final marker is matched by the installation it names, not by its
  address: a marker of the first builds (no port, no installation), a
  changed host or port, a fail-over and a restore under another name
  start; one naming another installation is refused, and the message
  names both in full, the port included (C61(3)).
- `check` reports a pending marker as MOVED, with the command that
  settles it (C61(4)); `backup` on PostgreSQL now reads the database (its
  mark and installation) before it writes anything.
- The new SQLite file is made with mode 0600 and given to the owner of
  the data directory, whoever runs the command; markers written by root
  are given to that owner where possible (C61(5)).
- The copy back reads the data directory's `installation_id` strictly
  (C61(6)), and puts the file in place with a rename that fails when a
  file is there (`RENAME_NOREPLACE`, or a hard link where the file system
  has no such rename) (C61(7)).
- Only `db copy` and a starting Hub settle a pending marker; `backup`,
  `rotate-keys` and the other commands refuse it. The pending marker of a
  copy back names the SHA-256 of the file it made (`sqlite_sha256`): a
  file at the place is its result only when it is that file (C61(8)).
- A SQLite database that cannot be opened is said in the store's words,
  not SQLite's own (C61(9)).
- Tests (C61(10)): the copy back is stopped as a killed process is, with
  its lock and lease held; markers of earlier formats and another
  installation; the race of a Hub started between the lease check and the
  rename; a lease lost during the copy back; a copy back while a Hub
  holds the lease; a killed copy settled by a rerun and by a Hub; an older
  file under a pending marker; a database left, from another data
  directory; the rename that replaces nothing; the new file's and a
  marker's owner (as root). Changed statements: a second copy back is
  now refused by the mark rather than by the file in its way.

### Stage 5, piece 5.1-D2: the mark comes before the rename (C62)

- The copy back to SQLite writes the `database-left` mark into the
  PostgreSQL database, fenced by its lease, before it renames the new file
  into place; it looked at its lease before the rename before. A copy that
  stalled after its last look at its lease could put its file in place
  after a Hub with another data directory had taken the lease and accepted
  writes, and a later settling lost them. Now the lease's own check refuses
  the mark, and the copy stops with nothing in place and the source
  unmarked; once the mark is written no Hub accepts writes there, from any
  data directory (C62(1)). A file that appeared at the place is looked for
  again before the marker is written. A lease found not renewed before the
  mark puts the marker back as it was; a refused mark leaves it pending and
  the new file beside its place.
- Settling a pending copy back reads the mark first (C62(2)). Marked and
  nothing in place: the file beside the place is renamed into place when
  its SHA-256 is the marker's; otherwise it is refused with the `pg_dump`
  command of the way out, and the marker stays pending. The mark is never
  taken back, and such a marker is no longer rewritten to a final one
  (review A-L3). Not marked and nothing in place: the installation stays on
  PostgreSQL, as before, and the file beside the place is removed. The
  copy's file in place and no mark is refused: the source may have been
  written to since.
- `init-admin` refuses a pending marker rather than settling it, as
  `rotate-keys`, `backup` and the `backend` commands do; only `db copy` and
  a starting Hub settle (C62(3)).
- The lock file `hub.db.lock` is made with mode 0600 and given to the owner
  of the data directory where possible, as the new file and the markers are
  (C62(4)).
- `SqliteTarget::publish` keeps a committed file that cannot be put in
  place beside its place; `SqliteTarget::put_in_place_from_beside`,
  `remove_beside` and `beside` are new.
- Tests (C62(6)): a Hub with another data directory takes the lease while
  the copy is held before its mark (the copy stops, that Hub works on,
  nothing is in place, and a rerun copies what it wrote); a crash after the
  mark and before the rename, settled by a rerun and by a Hub; a marked
  source without the copy's file, or with another file beside the place,
  refused with the way out; the copy's file in place without the mark;
  `init-admin` refusing a pending marker; the lock file's mode and owner;
  the file beside put in place only with its digest. Changed statements:
  the race test with a Hub on the same data directory, held before the
  rename, now ends with the copy committed (its source is marked by then);
  a lease found lost after the marker now leaves the marker as it was and
  the source unmarked, rather than the marker pending.

### Stage 5, piece 5.1-D2: the mark names its copy (C63)

- The `database-left` mark carries the SHA-256 of the SQLite file its copy
  back made, the same digest as `sqlite_sha256` in that copy's pending
  marker (C63(1)). The mark said only that the database was left. So a
  pending marker in one data directory was settled by the mark of a copy
  back from another data directory: its stale file was renamed into
  place, and one installation had two SQLite databases, one without the
  later writes.
- Settling takes the database as marked by this copy only when the mark's
  digest is the marker's (C63(2)). A mark with another digest, or with
  none (an earlier build wrote such marks), is refused with
  `storage.database_moved`, whatever is at the place: the message says
  that another copy left the database, prints what the mark says, and
  says that this data directory does not hold the installation's database
  and that its file beside the place is stale. Nothing is renamed or
  removed, and no dump is offered. The copy back itself refuses the same
  way when the mark it finds after writing is not its own.
- The way out for a mark of this copy whose file is lost is given as two
  steps, dump and restore (C63(3)): check the dump with `pg_restore -l`
  before the schema is dropped; steps 1 and 2 of "Backup and restore"
  only, no Hub started. The message prints what the mark says, and warns
  that the rerun removes any file at `hub.db.copying`.
- A file system that makes neither a rename that replaces nothing nor a
  hard link is named in the message when the copy back fails on it after
  its mark, with the way out: move the data directory to a file system
  that does and settle again, or the two steps there (C63(4)). A settling
  that finds the copy's file in place removes a second name of it at
  `hub.db.copying`, which a rename by a hard link can leave; a hard link
  whose old name cannot be removed is reported, and settled the same way.
- On a marked database with a pending marker of the copy that marked it,
  the refusal of `backup`, `rotate-keys`, `init-admin` and the `backend`
  commands, and the line of `check`, name what settles it: `db copy` or a
  starting Hub (C63(5)). They said to use the SQLite configuration.
- The lock file `hub.db.lock` is set to mode 0600 also when it exists; a
  mode that cannot be set and a hand-over to the directory's owner that
  fails are logged (C63(6)).
- Store: `PgStore::mark_left` takes the digest and answers the mark the
  database has now; `PgStore::left` answers a `LeftMark` (what it says,
  and the digest, `None` for a mark that names no copy).
  `sqlite::copy::is_no_safe_rename` is new.
- Tests (C63(7)): the two data directories of this row, with the other
  copy in full and stopped after its mark; a mark that names no copy; a
  failed mark keeps the file beside its place; a mark written although the
  copy was told it failed, settled by a rerun and by a Hub; the mark
  refused by the server's lease check with the renewal held (in the Hub's
  test, and in the store with the local deadline open); a Hub on the same
  data directory that takes the lease before the mark; a file and a side
  file that appear at the place between the mark and the rename; a file
  system without a safe rename; the way out with a real `pg_dump` and
  `pg_restore`, skipped with a line where they are not installed; the
  rename by a hard link; a lock file that exists. Changed statement:
  `init-admin`'s refusal of a pending marker is now tested with a backend
  of the kind `test`, so it is no longer skipped as root.

### Stage 5, piece 5.1-D2: a copy's id in its mark and marker (C64)

- The pending marker of a copy back and the `database-left` mark also
  carry a random id of the copy (`copy_id` in the marker; 32 hex digits).
  Settling asks for both the id and the SHA-256 (C64(1)). The digest
  alone told two copies apart only because the new file holds the time of
  its making; two copies of the same content must not be taken for one. A
  marker or a mark without an id, as the builds before wrote them, is
  another copy's: a pending copy back of such a build is finished with
  that build. The refusal says so when the mark has no id.
- The refusal of a data directory as stale says how the directory is
  cleared for use again: remove its pending marker and the file beside the
  place, once the installation's database is seen to be elsewhere, and put
  that database's `hub.db` in place before a start (C64(2)).
- "Operation not permitted" from making a hard link is no longer taken
  for a file system without hard links. The message gives the system's
  error and names both causes: no hard links, or a link the host does not
  let this user make. The link limit of a file is an ordinary failure. The
  case is told by a kind of error of its own, `CopyError::NoSafeRename`,
  not by how a message begins; `sqlite::copy::is_no_safe_rename` is gone
  (C64(3)).
- Settling looks at what is beside the place before it removes it. It
  removes only the file its copy made, by its digest, and leaves any other
  file with a line in the log; it does so before the marker is removed or
  rewritten (C64(4)). `SqliteTarget::remove_copy_beside` replaces
  `remove_beside`.
- A copy whose file is in place by a hard link, with the file's other name
  not removed, says that its database is in place; it said that it could
  not be put in place. The advice to move the data directory names
  `server.data_dir` and says to keep no second copy of the directory
  (C64(5)).
- Store: `PgStore::mark_left` takes the copy's id; `LeftMark` has `copy`;
  `LeftMark::names` asks for both; `postgres::new_copy_id` is new.
- Tests (C64(6)): two copies made equal, with and without an id in the
  marker; a mark with a digest and no id; the settling's own path on a
  file system without a safe rename; a file beside the place that is not
  the copy's, left by both settlings; a copy in place with its other name
  left, settled by a rerun and by a Hub; in the store, the id in the mark,
  the two causes of a link not made, and the removal by digest.

### Stage 4, piece 4.3-L: a refusal of the runtime ends only by a start that is seen (C149)

After the review of the C148 round.

- A refusal of the runtime of a `podman` backend now ends only when a
  source of liveness sees a container of this Hub's that runs, or when
  the Hub is started again. Before, a try of the refusal with nothing
  running withdrew it without a test: every held run was then started,
  stopped when its container was not seen, ended with
  `backend.runtime_refused` and charged an attempt, at each try. A job
  with no retries failed at the first try.
- A try with nothing running leaves the refusal and lets exactly one
  start through as the test (`Backend::runtime_test`, a new operation of
  the backend interface, says that the kind offers it). A test start
  that a source sees ends the refusal. One that no source sees is
  stopped; the refusal stands until the next try; a run waits again with
  its attempt unused, and an instance's container is removed and its
  start is no crash. A test whose container ended before it could be
  tested decides nothing, and the next start is the test. A new
  establishment that finds nothing running to test leaves the refusal
  too.
- A try with a run of the Hub's running tests the sources on it, as it
  did on a running instance.
- A run whose start the kind refuses as not started, though the Hub had
  chosen it before it knew of the refusal, goes back to `queued` and
  uses no attempt. Before, it ended with the refusal, and a job with no
  retries had failed.
- A start whose container starts after another start stored that no
  source sees is stopped too. Before, its container was left running
  under the refused runtime, and each later try tested on it and failed.
- An instance's start that the check after the start refuses has its
  container removed and is answered as a refusal that left nothing
  started. Before, the dispatcher counted it as the application ending
  at its start.
- A render of a deployment or of a rollback is no longer held while its
  backend refuses its runtime (this takes back a part of the C148
  round): it is refused at once, and the deployment or rollback fails
  with `backend.runtime_refused`. Held, it gave its owner no sign, had
  no bound and kept the space's other changes waiting.
- A run that is held is shown as waiting: the run of the API is `queued`
  with the reason `backend.runtime_refused` and a sentence that names
  the refusal. Nothing of it is stored; the reason goes when the run
  starts. A job's queue keeps its usual bound during the wait.
- The keep tag: the count of removals is raised when the runtime has
  answered the removal, under the image's lock, not before the removal
  is asked for; a start that looked at its image while the removal was
  under way now looks again. The order in which starts chose an image
  only grows. The lock's entry of an image is kept while a start holds
  the lock, also when the runtime's list did not name the image.
- The removal of a space and the look whether its data is empty no
  longer tell the path of a move note that cannot be read, nor the path
  of a readable note; the path is in the Hub's log.
- The Hub's timer asks through `Backends::retry_runtime`. Its test runs
  on the test clock (`tokio`'s `test-util`, for the Hub's tests only).
- Tests changed because what they stated is no longer true: the fake
  backend's refusal no longer ends at `establish` or at `retry_runtime`,
  so the tests of the runner and of the dispatcher end it by a test
  start that is seen; `an_unreadable_note_is_named_and_never_read_as_nothing_changed`
  no longer expects the note's path from the look whether a space's
  data is empty. New tests: the hold over several tries with a job of
  no retries, the test start that is not seen (a run, an instance, a
  render), the first attempt refused after it was chosen, the start that
  finds the refusal stored, the try on what runs, one test start at a
  time, the three cases of the keep tag, and the held run as the API
  shows it.

### Stage 4, piece 4.3-L: what an unseen test start leaves; untried sources are gated (C150)

What the review of the C149 round left. It found no fault of high
severity.

- What a test start that no source saw left does not cost its run. A
  start of a run on a `podman` backend first removes what an earlier
  start of the same run left: its stopped container and the kind's note
  of it. Before, a removal that failed, or a Hub that stopped before the
  removal, left the note; the run's next start was answered that its id
  was in use, and the run was recorded `run.lost` and given up. While
  the leftover cannot be removed, the start is answered busy and asked
  again.
- The task of an earlier try touches nothing of a later start of the
  same run. It stores that the run waits again and gives the run up in
  one step with the scheduler; it then removes what its own start left
  in one try, with no further tries in the background; and the run is
  not started again before that try has answered.
- A run is shown as held by the refusal only while its backend refuses.
  Before, a run that still waited for another reason kept the reason
  `backend.runtime_refused` after the refusal had ended.
- While the sources of liveness are untried (a Hub started from its
  record, with no instance running), the kind lets one start through at
  a time as their test, and a start beside it waits inside the kind for
  it. Before, every start went through; when the first was not seen,
  those beside it were stopped, and each of their runs had used an
  attempt, at each restart of a Hub whose unit was not corrected. The
  starts that waited are now refused with nothing started, and their
  runs wait. The first start itself is treated as the test of a
  refusal: its run waits again with its attempt unused. A start that
  was already past the gate when the sources were tried anew is still
  stopped when it finds the refusal stored (C149(3)).
- A test start of a refusal that fails before its container ran no
  longer gives the test to the next start: the test is offered again at
  the next try. Before, a passing fault of the host could fail each
  held run in turn, one for each pass of the scheduler.
- The test of a refusal is not the same run each time when another
  waits: the Hub passes over the space and variant that were the test
  last. Runs of one variant keep their order.
- Not changed, and now said in the documents: a build is not under the
  refusal; a container can still be found running under a refused
  runtime after a stop or an inspect that failed; only runs the
  scheduler reached show the reason; `run.started` repeats for a run
  that was the test; a test start runs the beginning of a run's script;
  restart the Hub only after the unit is corrected.
- Tests changed because what they stated is no longer true: the first
  start at untried sources that is not seen is now marked as the test
  (`a_run_whose_runtime_is_refused_after_its_start_is_stopped_and_kept`);
  the two tests of a start beside another at untried sources
  (`a_start_that_finds_the_refusal_stored_by_another_is_stopped`,
  `a_verdict_stored_first_is_not_replaced_by_a_concurrent_start`) now
  make their second start one that was past the gate before the sources
  were tried anew, because two starts no longer test at once. The
  keep-tag test holds the pass at a gate instead of a delay, and no
  longer claims the order of choices, which a test of the kind's own
  now pins. New tests: the removal that fails and the Hub that stops
  (the kind and the runner), the reason that goes with the refusal (the
  runner and the API), two starts at untried sources (the kind, and the
  runner with jobs of no retries), the start that waited as the next
  test, the test start that fails before its container ran, and the
  runner against test starts that decide nothing.

### Stage 5, piece 5.1-D2: what the review of the C64 round left (C65)

- A Hub on PostgreSQL that settles a copy back which did not get as far
  as its mark now starts when what that copy left at `hub.db.copying`
  cannot be read or removed. Before, the start was refused, although
  the installation was whole on PostgreSQL. The Hub leaves the file and
  the pending marker and says so in its log at each start. `check` and
  the commands that refuse a pending marker name the file. A rerun of
  `db copy` in this state goes on to its new copy. A name of the
  database in place that cannot be removed still stops the settling
  (C65(1)).
- The documents say that a rerun of `db copy` which makes a new copy
  removes whatever is at `hub.db.copying` before it begins. Only the
  settling looks at the file first (C65(2)).
- Side files at `hub.db.copying` without their database are removed
  with the copy's file. The side files of another file there are left
  with it (C65(3)).
- The lock at the SQLite database's place is given up when the copy's
  hold on it is dropped, not only when its file is closed.
- The advice for a link the host refuses names an immutable or
  append-only file.
- Tests: the copy stopped as a killed process now closes its database
  connections, as the end of a process does, and the killed-copy test
  names its turn in every assertion. That test failed once, in one run
  as root, and the cause was not found (C65(4)). New tests: a Hub that
  starts with a side file beside the place that cannot be removed, and
  with a file there that cannot be read (not as root); side files
  without their database; the lock given up on a drop.

### Stage 4, piece 4.3-L: the wait for the test start is short and costs nothing (C151)

What the review of the C150 round left. It found no fault of high
severity, and found the waking of the starts that wait correct.

- The gate of untried sources is narrow. While the sources of liveness
  are untried, the `podman` kind takes the gate just before a container
  is started and gives it back at the verdict on it. The working copy,
  the image, the directories and the making of the container are done
  beside other starts. Before, a start waited at the top of the kind
  for the whole of another start.
- The wait at the gate is at most 15 seconds. A start that waited that
  long is refused with `backend.runtime_refused`, marked as one that
  made nothing; the container it had made, never started, is deleted.
  A run so refused waits again with its attempt unused. An instance's
  start so refused is no crash. Before, the wait had no bound: an
  instance that waited met its `startup_timeout` and was counted a
  crash. The wait still counts against `startup_timeout`, so a limit of
  less than about 15 seconds can still end such a start.
- On `podman`, a run stored as `running` of which the next Hub finds
  neither the kind's note nor a container is queued again with its
  attempt unused, and is not ended as `run.lost`: it was not started.
  The kind removes a run's note only at the run's removal, which the
  Hub asks for after the run's end is stored. The other kinds keep the
  loss. A start that failed after its container had run for a moment,
  with the Hub stopped before the failure was stored, is now run again
  where it was lost before.
- A test start that gave its verdict no longer hands the test on when
  it ends. Before, the end of a first test start, slow to be stopped,
  could offer the test again while a second start held it, and a third
  start went through beside the second.
- A run whose start cannot remove what an earlier start of it left, for
  the whole 10 minutes a busy start is asked again, is queued again
  with its attempt unused, and its start is asked again. Before, it was
  ended as `run.lost`. The cause is logged as a warning at each try.
- The removal of what a run's test start left has a time limit of 60
  seconds, and the run's entry goes when the removal answered, failed,
  ran out of time, or its task ended in any other way. Before, a
  removal that never answered kept the run from being chosen for good.
- The test of a refusal goes to each waiting space and variant in turn:
  the one whose turn was longest ago is taken. Before, the Hub passed
  over only the one tested last, so two of them took the tests by turns
  and a third was never tried. The turn is counted only for a run whose
  start was asked. A pass of the scheduler reads once whether a backend
  offers the test: an offer that came while a pass looked at the runs
  was seen by the later runs only, and the turn went to one of those.
- Not changed: a start that was past the gate when the sources were
  tried anew, and whose container starts after another start found the
  refusal, is still stopped, and its run has used an attempt (C149(3)).
  So the sentence of the C150 section that two starts no longer test at
  once holds for the starts that come to the gate while the sources are
  untried, and is to be read with this.
- The fake backend can hold a start at the gate (`hold_gate`,
  `leave_gate`), refuse it there (`refuse_at_gate`), and say that its
  record of a start lasts (`set_start_record_lasts`). The fake Podman
  of the kind's tests can hold a `start`, a `stop` or a `kill` of a
  container, before it is done or before it is answered.
- Tests changed because what they stated is no longer true:
  `a_start_beside_the_test_of_untried_sources_waits_for_it` now states
  that the second start makes its container beside the first and waits
  before it starts it. Tests changed to stand on a gate and not on a
  race of an 1800 ms delay against a 2 s limit:
  `a_start_that_finds_the_refusal_stored_by_another_is_stopped`,
  `a_verdict_stored_first_is_not_replaced_by_a_concurrent_start`,
  `a_start_that_waited_is_the_next_test_of_untried_sources`; the
  keep-tag test of the pass has 30 seconds for its held call. New
  tests: a run and an instance that wait past the bound (the kind, the
  runner, the dispatcher), a Hub stopped while a run waited at the
  gate, on a backend whose record lasts and on one whose record does
  not, the guard of a test that gave its verdict, the earlier try that
  stays unremovable, the removal that never answers, and the test start
  over three waiting runs.
- A test fault of the C150 round, found by a hosted run:
  `a_run_is_shown_as_held_only_while_its_backend_refuses` said how its
  second run goes only after the first had ended, and the Hub starts
  the second as soon as the first is over. A second run started in
  between hung, and the test waited for its end in vain. The test now
  says it before the first run ends. The product was not at fault.

### Stage 5, piece 5.1-D1: a closed SQLite store has no connection left

- `SqliteStore::close` could answer while its writing connection was
  still open. The pool of the database driver looks for idle connections
  when it is closed; a connection that was on its way back to the pool
  at that moment was put among the idle ones afterwards and stayed
  open. It was closed only when the last clone of the store was
  dropped, on a thread of its own. As the last connection that can
  write, it then moved the write-ahead log into the database file,
  after the lock on the database had been given up.
- Seen as: `db copy` from SQLite to PostgreSQL, started in the same
  process right after a store on the file was closed, refused with "the
  SQLite files changed while they were copied". The copy read the files,
  the late close changed them, and the copy's comparison found it. This
  happened in the Hub's tests on a busy machine. The comparison did what
  it is for: nothing was committed. An operator's `db copy` runs in a
  process of its own and opens the file only to read, so it does not
  meet this by itself; a Hub that gave its lock up and had not yet
  ended could in principle have caused it.
- Now every connection of a pool is taken out and closed before the
  pool is closed, and a connection on its way back is waited for, for
  up to 10 s. This holds for the store's two pools and for every other
  place that opens a SQLite file through a pool for a short time (the
  export's catalogue, the copy back's new file, the peek at the
  installation, `backup`, and the three checks before a start). What a
  stopped Hub leaves is as before: the database file and its
  write-ahead log.
- The export is not changed. It still compares the database file and
  the write-ahead log before and at the end, and does not compare
  `-shm`, which reading rewrites.
- Test: `a_closed_store_has_no_connection_left` makes the return of a
  connection slow and asks that no connection is open after the close,
  and that the files stay as they are once the store is dropped. It
  fails without the change each time.

### Stage 4, piece 4.3-L: what the review of the C151 round left (C152)

The review found no fault of high severity.

- A run whose Hub stopped while its start waited at the gate is no
  longer lost. The gate comes after the run's note and container are
  made, so such a run has both; the C151 round queued again only a run
  with neither, and its test showed that on the fake backend only,
  whose gate left nothing. The `podman` kind now says of a run whose
  container was made and never started (Podman's state `created`,
  `configured` or `initialized`, the run's label, the note naming it,
  no start under way) that nothing of it was started. The next Hub
  queues the run again with its attempt unused and removes the
  container and the note before the run is chosen. A test of the kind
  stops a Hub at the gate; the fake backend's gate now leaves a record
  and a unit that was made and never started. Not covered: a Hub that
  stopped while a start was still preparing, before its container was
  made. That run is lost once its time limit has passed, as before.
- The removal of what a run's start left is no longer cut off after 60
  seconds. A maintenance operation must run to its own limit: one cut
  off half-way left its directory busy until the hourly housekeeping,
  and counted against the backend's limit of operations left over. The
  removal now runs to the kind's own limits. The run is not chosen
  while it goes on, and other runs are.
- A run whose start cannot remove what an earlier start of it left
  waits `queued`, not `running`. Before, it was `running` for 10
  minutes at a time without end, held its job's place and a slot, and
  `run.started` was written every 10 minutes. Now the start is asked
  again after 30 seconds, then after twice as long each time, up to 10
  minutes; other runs of the job start meanwhile; the run is shown with
  the reason `backend.runtime_unavailable` and the backend's words; and
  `run.started` is written once.
- A run refused at the gate because its wait ran out is chosen again
  after 15 seconds, not at once. Before, its working copy and container
  were made and deleted in a loop while another start was tested. The
  starts that wait at the gate are now woken at the verdict, not only
  when the test start is over.
- A deployment's candidate that waited the bound at the gate is asked
  for once more before the deployment fails. No refusal stands in that
  case, and nothing is wrong with the backend. The answer has a mark of
  its own (`waited_at_gate`).
- The turns of the test are forgotten when a backend no longer refuses.
  A space's removal is asked about again after a wait at the gate.
- Tests: the test start goes to each of three variants of one space in
  turn (the test over three spaces did not need the fix it named). The
  kind's tests that hold a first start by withholding its proofs no
  longer depend on the kind's fixed wait of 5 seconds for them: the
  wait is a setting of the test.
  `a_run_cancelled_before_its_unit_exists_is_stopped_once_it_does` now
  waits until the held start is reached before it cancels; the one
  failure seen was the test's order, and the product is right in both
  orders.
- Tests changed because what they stated is no longer true:
  `a_removal_that_never_answers_does_not_keep_the_run_from_starting`
  is now
  `a_run_whose_removal_is_under_way_is_not_chosen_and_others_are`;
  `a_run_that_waited_at_the_gate_when_the_hub_stopped_is_queued_again`
  is now
  `a_run_that_was_never_started_when_the_hub_stopped_is_queued_again`,
  with the record and the unit that the gate leaves;
  the test of the unremovable earlier try states the wait, the reason
  and the one event; the two tests of a start that waited too long
  state the pause and the second asking.
- Corrected in the C151 section's claims: "a Hub stopped while a run
  waited at the gate" was shown there for the fake backend only, and
  the removal's limit of 60 seconds is gone.

### Stage 4, piece 4.3-L: a mark says that a run was started (C153)

- On `podman`, whether anything of a run ran is now read from one
  place. The kind writes a mark (the empty file `started`) in the run's
  note directory, synced, immediately before it asks Podman to start
  the run's container, after the gate. The run's note says that the
  mark is written. A run was not started exactly when it has no note,
  or when its note says so and the mark is absent. The next Hub then
  removes what was made (nothing, the working copy, or a container
  never started), and queues the run again with its attempt unused.
  With the mark, or with a note of an earlier build, the run counts as
  started.
- Podman's state is no longer read for this question. Before, a
  container shown as `created` counted as never started. Podman shows
  `created` again for a container that ran, after a restart of the host
  or the loss of the runtime user's run directory, so a run that ran
  could be run a second time without its attempt. Such a run is now
  `run.lost`, as a run whose container is gone is.
- A Hub stopped while a run's start was still preparing (the note
  written, no container yet) no longer loses the run. The C152 round
  left this case as lost.
- Removed: the reading of Podman's state, of the run's label and of
  the starts under way in `run_was_started`; the writing of the note
  file `not-made` (a note of an earlier build that has it is still
  read). The fake backend answers the question from its record of
  started runs alone.
- A deployment's or rollback's render whose start waited the bound at
  the gate, with no refusal standing, is asked once more before its
  deployment fails, as a service's candidate is.
- Those who wait for a page are no longer refused while a deployment's
  candidate is asked for once more. Before, they were told
  `backend.runtime_refused` for a start that then succeeded.
- A run that waited behind an earlier try and is then queued again for
  another cause is no longer shown with the earlier try's reason.
- Documents: under `concurrency = "skip"` a run that waits behind an
  earlier try holds its variant, and later requests are skipped. The
  documents said that it holds no place, which is so under `queue` and
  `allow` only. C152(4) is read as built: a fixed pause of 15 seconds.
- Tests: the kind's tests stop a Hub while a run is prepared (before
  and after the removal is asked), stop it at the gate, show a run that
  ran with Podman's state back at `created`, and a note without the
  field. A unit test states the rule on the note and the mark alone.
  The runner has a test of the render's second asking, the dispatcher
  one of the waiters.
- Test changed because what it stated is no longer true: in
  `a_hub_stopped_at_the_gate_leaves_a_run_that_was_never_started`, a
  start that waits at the gate is now answered as not started also
  while it is under way, since the mark is written after the gate.
  `run_status` still answers it as busy, and the Hub asks the question
  only of a run its backend shows as gone or never started.
- Not closed: a start that failed after its container had run for a
  moment, where the Hub stopped before it stored the failure, is still
  run again. The kind had deleted the container and the note, so no
  mark is left.

### Tests on slow machines, and a rebuild that met a deployment that had just ended

- Product fault, found through a test that failed on a hosted machine: a
  rebuild read which version of a space is active, and made its own
  deployment of that version's bundle a moment later. A person's
  deployment of the space that ended in between was not seen: the
  rebuild's deployment was no longer refused, because nothing was in
  progress any more, and it put the older bundle over the person's new
  version. Now the rebuild reads the space again once its own deployment
  exists, when no other deployment of the space can begin. If the active
  version is another one, it asks its deployment to stop. A rebuild in
  place then looks at the space again, as it does after it waited for a
  deployment: the space is skipped, or the new version is rebuilt. A
  move takes the end of its cancelled deployment as it takes any other.
  The cancelled deployment stays in the space's list of deployments.
- Test: `a_deployment_that_ends_between_the_rebuild_s_look_and_its_deployment_is_kept`
  holds the rebuild between its look and its deployment, lets a person
  deploy, and asks that the space is skipped and the person's version
  stays active. It fails without the change each time.
- The deployer has two additions that only tests use: `run_in_hand`
  says whether a task of the runner still works on a run, and
  `runs_in_hand` counts the runs a task of the runner works on.
- Test faults, none of them a fault of the product:
  - The helpers that wait for the end of a run returned when the run's
    end was stored. The runner removes the run from its backend after
    that. A test that then set how the fake backend answers, cleared or
    counted its calls, or put files in place could meet that removal.
    The helpers of all suites are now one, `Hub::run_ended`, which also
    waits until the run's task has finished. Seen once with the
    processor throttled, as a removal counted too early in
    `a_run_whose_removal_is_under_way_is_not_chosen_and_others_are`.
  - The wait of the tests about runs that are held back moved the clock
    and waited a fixed number of short pauses. On a slow machine a
    start was asked for and its refusal not yet stored, and the run was
    read as `running` where `queued` was expected (seen twice with the
    processor throttled). The wait now also lasts until the runner has
    no run in hand that the backend does not run.
  - A test's hook that waits at an event was called with a lock of the
    test's event list held, on a thread of the runtime. Another event
    recorded meanwhile waited for the lock on the runtime's second
    thread. With both threads held nothing read the database
    connections, and the test's next read failed after 30 s with "no
    database connection became free or could be made in time". The hook
    is now called without the lock, and the one hook that waits tells
    the runtime so. Test:
    `a_hook_that_waits_at_an_event_does_not_hold_other_events_or_the_store`
    fails without the change each time.
  - The count of the tries of a move that cannot end moved the clock
    twelve times with a few short pauses each. It now waits for the try
    that follows each pause.
  - `each_mail_sent_is_recorded_at_once_so_a_stop_mails_nobody_twice`
    stopped the look at the outbox after 300 ms of real time, and
    expected the first mail to be sent by then. With the processor
    throttled it was not (seen once). The test now stops the look once
    the second mail is under way.

### Stage 4, piece 4.3-L: the kind keeps its record of a start that failed after the mark (C154)

- On `podman`, a start that fails after the mark of the start was
  written keeps its note directory. Before, the kind removed the note
  and the mark itself. A Hub that stopped, or let go of its runs,
  before it stored the failure then left a run that may have run and
  that the next Hub ran again with its attempt unused. Now the kind
  removes the container and the run's directories, keeps the note and
  the mark, and stores the run's end there as lost once the container's
  deletion answered. The Hub removes the rest after it stored the end.
  The same holds when the note cannot be read at that moment, and for a
  start whose scope could not be noted. This closes the case the C153
  section named as not closed.
- A note directory is removed in one step: it is renamed to a name
  that is no run id, and then removed. A removal that was cut off no
  longer leaves a mark or an end without its note for a later start of
  the run to take over.
- The removal of a run is refused as busy while a start of the same
  run under the same instance id is under way in this process.
- A render that is asked once more after a wait at the gate is asked
  under a new instance id, stored in the run's row first.
- `docs/upgrade.md` says that an earlier release cannot read the notes
  of this one, so a way back is taken with no run going.
- Tests: a Hub stopped between the mark and Podman's answer to the
  start (the start is held in the fake Podman) reads started and lost;
  a start that Podman refuses after the mark keeps the note, the mark
  and the end, and the Hub's removal takes them; a unit test of the
  one-step removal; the render's test states the new instance id.

### Stage 5, piece 5.2-H: the cluster harness

Test code and CI only. No behaviour of the Hub changes.

- New: a harness for the tests of several nodes, in
  `crates/openseat-hub/tests/common/`. `cluster.rs` holds `Cluster`,
  `Node`, `NodeOptions` and `ClusterOptions`: node processes started
  from the built `openseat-hub` binary, each with a name, a port, a
  configuration file and a log of its own, all with one data directory
  at one path and one PostgreSQL database. A test includes `cluster.rs`
  beside `mod common;`.
- A node can be started, stopped cleanly, have its Hub alone killed, be
  "powered off" (the Hub and everything it started are killed), and be
  frozen and woken with the stop and continue signals: the Hub alone,
  or the Hub with every process it started.
- `cluster_net.rs`: one TCP relay per node between the node and the
  database. It passes, holds every byte (a network that drops
  packets), delays what the node sends, or refuses (a stopped server).
  One switch sets all relays at once. A relay counts the bytes it saw,
  so a test can show that a node sent nothing, or that what it sent got
  no answer.
- `cluster_db.rs`: `Database`. For the tests that fault the server, the
  harness runs a PostgreSQL server of its own from the server programs
  on the machine, with a certificate it makes, and owns the process
  (C112). `stop` and `start` stop and start it. `restart_shifted` starts
  it again on the same data with a clock that is ahead, by the library
  `libfaketime`; it reads the server's time afterwards and fails when
  the shift does not show within 2 s. The other tests use the server
  `OPENSEAT_TEST_POSTGRES` names; there "stopped" is the relays'
  switch. `sql` runs a statement beside the nodes and gives rows as
  JSON; `sql_through` sends one through a node's relay.
- `cluster_ns.rs`: a node whose Hub is process 1 of a process-id
  namespace of its own, with `/proc` of that namespace alone and a
  runtime directory of its own, or another node's, mounted for it. It
  needs root; the Hub runs as the user `OPENSEAT_TEST_CLUSTER_USER`
  names.
- `balancer.rs`: a small reverse proxy with a cookie that names the
  node. It carries WebSockets, asks every node's readiness address
  every two seconds, takes a node out after two failed checks, keeps a
  node's browsers and sends it no new ones after a `404`, and leaves
  alone a cookie of its name that the node set. Stand-in nodes are in
  the same file.
- `tests/cluster_harness.rs`: the harness's own tests. Each fault is
  shown with one node. The balancer is shown with stand-in nodes. Three
  real nodes are shown one after another on one database and one data
  directory behind the balancer, with a second node beside the first
  that waits and stops with `storage.database_in_use`.
- The Hub's `Cargo.toml` has a feature for several members that changes
  nothing (C112). Piece 5.2a2 gives it its meaning.
- CI: a job `cluster` with PostgreSQL 19 in a container, the server
  programs of PostgreSQL 19 and `libfaketime` from packages. It sets
  `OPENSEAT_REQUIRE_CLUSTER=1`, so a test that lacks its database fails.
  The `host` job runs the test of a node in a namespace as root, before
  the host tests, with `OPENSEAT_REQUIRE_CLUSTER_ROOT=1`.
- The README describes the harness and what its tests need.
- Not yet possible, and said in the harness and the README:
  - Two nodes that serve at the same time. Until piece 5.2a2 a Hub
    takes the `hub` lease of its database.
  - A runtime directory per node outside a namespace. A Hub on the
    testing backend keeps its runtime files in `run` below the data
    directory and has no key for another place. The nodes share it.
  - Nodes on the systemd backend, with a helper per node. The harness
    runs nodes on the testing backend only. The lines of the plan that
    need a helper bring it.
  - `[node] name` in a node's configuration. The Hub refuses a table it
    does not know; one constant in `cluster.rs` turns it on.
- Not run: the two CI jobs have not run on a hosted runner. The server
  of the harness's own was run with PostgreSQL 16 only.

### Stage 5, piece 5.1-D2: what the review of the C65 round left (C67)

- A side file beside the place of a copy back's database
  (`hub.db.copying-journal`, `-wal`, `-shm`) that cannot be removed no
  longer stops the settling of a copy back that committed. Since C65 it
  did: the marker stayed pending, and no Hub started on SQLite until an
  operator removed the file. A side file is no name of the database in
  place. It is now left, and the log names it; the marker is removed. The
  copy itself does the same when it removes its file's other name. The
  copy's file itself, the second name of the database a rename by a hard
  link leaves, still stops the settling when it cannot be removed. For a
  copy that did not commit nothing changes: the Hub on PostgreSQL starts
  and leaves the marker (C65).
- While a Hub runs on PostgreSQL with the marker of a copy back pending,
  `rotate-keys` and the backend commands now say that this Hub runs, that
  it settles the marker only when it starts, and that it must be
  restarted after `hub.db.copying` and its side files are removed. Before,
  they said "start the Hub with this configuration", also after the file
  was gone, while a Hub was running. `docs/postgres.md` says the same.
- A close of a SQLite database that could not take every connection out
  within its 10 s, because something still uses one, is now logged with
  the number of connections it left to the driver's own close. The wait
  is measured on the clock it sleeps on.
- A SQLite store that opened its writer and cannot open its readers
  closes the writer before it answers, as it does after a failed
  migration. Before, the writer was closed later, after the lock on the
  database had been given up.
- Tests:
  - `a_side_file_that_cannot_be_removed_does_not_stop_the_settling_of_a_committed_copy`
    (by a rerun and by a Hub) and
    `a_hub_that_runs_with_the_marker_pending_is_to_be_restarted_and_keeps_the_copy_out`,
    which also reruns the copy against a Hub that holds the lease: the
    rerun answers `storage.database_in_use` and changes nothing. Both
    fail without the change.
  - `a_store_that_cannot_open_its_readers_closes_its_writer` fails
    without the change most times (the late close is a race), and
    `a_close_that_falls_back_says_how_many_connections_it_left`.
  - The tests' own pools on a SQLite file (ten places in the Hub's
    tests) are closed as the store's pools are, through
    `close_test_pool`, before the file is read or a store opens it.
- A comment that had lost its first line in C65 has it again.
- The PostgreSQL store is not changed: its advisory locks end with their
  transactions, and the `hub` lease has a connection of its own that is
  closed by name.

### Stage 4, piece 4.3-L: a kept record can be found again; a rebuild that cannot take its second look cancels (C156)

- On `podman`, the kind that keeps its note of a start that failed
  after the mark (C154) now keeps the run's scratch directory too. The
  sweep of left runs finds runs by that directory. Before, a kept note
  had none: when the Hub stopped, let go of its runs, or ran out of
  tries before the removal was done, the note stayed until the space
  was removed, and a move of the space was refused as busy.
- No note at all is no record to keep: the failure arm then keeps
  nothing and stores no end. Before, it could store an end without a
  note.
- The removal of a run that has no note also removes what a removal of
  the note that was cut off left under its other name.
- The set of backends does not forget the instance of a run's start
  that failed with its record kept. The runner's stop and removal then
  reach the backend that holds the note, also for the render of a
  move's deployment, for which the store still names the source.
- A rebuild whose read of the space fails after its own deployment was
  made (C155) treats that as "cannot tell". It cancels the deployment
  on the same path as for another active version. A rebuild in place
  waits for it and looks at the space anew; a move records it and is
  undone by its usual ending. Before, the failed read left the turn
  with the deployment running, not cancelled and recorded nowhere, and
  a move begun and not undone.
- The rebuild's cancellation is written to the Hub's log, and a cancel
  that fails is logged as a warning.
- The message of a start whose scope could not be noted says that the
  run was stopped and removed, not that it was not started.
- `docs/podman.md` says what an operator sees and does if a note is
  left. `docs/upgrade.md` says to go back only when `podman-runs` is
  empty.
- Tests: the kept record's test states that the scratch directory is
  there and that the sweep's listing finds the run; a set test that a
  start failed with its record kept is still found on its backend
  after many other failed starts; a runner test that a kept record
  whose removal failed is removed by the next sweep; a rebuild test
  with the store failing at the second read, in place and for a move.
  The fake backend has a start that fails with its record kept.

### Stage 5, piece 5.2a1: members in the store

- The store knows the members of a cluster. Migration 21, with the same
  number on SQLite and on PostgreSQL, adds three tables: `nodes` (one
  row for each time a node started), `node_beats` (the heartbeat of a
  member that is not ended) and `space_placement` (one row per space,
  made when first needed). Nothing reads them in a running Hub yet: a
  Hub on SQLite or on PostgreSQL behaves as before. Piece 5.2a2 makes
  the Hub a member.
- New in the store's interface: `MemberRepo` (join, activate, witness,
  heartbeat, drain, declare gone, clean, leave, list, remove ended
  rows, the database's time), and on `LeaseRepo` the leases of members,
  `hold_lease` and `drop_lease`. On PostgreSQL every time of a member
  and of such a lease is the server's.
- A handle of the PostgreSQL store can write "as" a member
  (`as_member`, and the handle of a `MemberHold`). Each of its writing
  transactions ends with a read of the member's row, under the
  member's own advisory lock, and commits only while the member is not
  ended. Whoever ends a member takes that lock alone, so it waits for
  the member's transactions that are committing, and every later one
  commits nothing. A handle "under" a lease (`under`) also reads the
  lease's row first.
- `hold_member` joins and holds the member: on PostgreSQL the hold has
  a connection of its own for the heartbeat, and its handle sends
  writes only until 20 seconds after the last heartbeat that succeeded
  was sent. Once a store holds a member, the store's own handle sends
  no write but a join.
- A member is ended in one place, whatever ends it: its heartbeat row
  is deleted and the heartbeat's time is kept in `last_beat_at`. A
  successor (`join_member` with `succeeds`) takes over the running
  runs of the earlier member and ends its unfinished deployments in
  the same transaction. A deployment whose version is already the
  space's active version is recorded as succeeded; the others fail
  with `deploy.interrupted`. `clean_member` does the same for a member
  that was declared gone, and records the event `node.gone` once.
- A command's take of the `hub` lease (`hold_hub`) now looks at the
  members. It is refused while a member is not ended and its
  heartbeat is fresh, naming the nodes. Members with a stale heartbeat
  it ends itself, and it is then refused, with the time left, until
  the wait has passed since their last heartbeat. A member that was
  stopped on purpose does not hold it up; the lease says which runs
  such a member left. A join is refused while a command holds the
  lease. With no members the take is as before. `hold_hub_among`
  takes the node timeout and the wait; `hold_hub` uses 30 seconds and
  340 seconds.
- On SQLite the lock on the database file is the fence. A join there
  ends every other row that is not ended, whatever its name, cleans
  it, and removes ended rows older than a day. It is never refused.
- `db copy` leaves out `nodes`, `node_beats` and `space_placement`, as
  it leaves out leases. An import refuses a target that has a member
  that is not ended.
- Tests: the conformance suite has the cases of members, run on both
  databases; the PostgreSQL tests show the fence, the hold, the
  leases, the succession and a command's take with the store's race
  hooks; the kinds table lists every new write method; the pins of
  SQLite's earlier SQL are unchanged, with new pins for the migration
  and for `src/sqlite/members.rs`.
- Tests changed because what they stated is no longer true: the
  schema's version is 21, and it has 55 tables. The tests that undo
  migration 20 (SQLite) or 18 (PostgreSQL) to make an older database
  now undo migration 21 first, and expect 21 in the list of applied
  migrations.
- Not in this piece: any change to the Hub, the deployer or the
  commands. No error code is new.

### A test fault: a deletion's ten seconds, used up by the test's clock

- Seen on a hosted run (PostgreSQL 19):
  `a_store_error_at_each_read_leaves_the_space_with_its_run_and_its_deployment`
  found one thing "not tried yet" after a deletion where it expected
  none. The product was not at fault. A deletion has ten seconds of the
  clock for its removals once its store step is done, and leaves what it
  has not begun by then to the housekeeping (C131(7)). The tests moved
  their clock by half a second for each pause of 5 ms until the deletion
  had answered, so the ten seconds were over after a tenth of a second
  of real time. A machine that kept the deletion's thread waiting that
  long made it give the data to the housekeeping.
- Three places waited so: the helper `delete_busy` of the `remains`
  suite, `an_environment_stored_while_a_deletion_waits_has_its_row`
  there, and one test of the `jobs` suite. They now share
  `Hub::deletion_over`, which lets time pass only while the space is
  still stored: the runner's looks that end the space's runs need it,
  the removals do not.
- Evidence, with the database server and the tests on one processor
  beside two busy loops: before, the `remains` suite failed in 3 of 25
  runs, with the hosted run's message; with the helper alone changed, in
  2 of 40, both in the second place; with all three changed, in 0 of 40.

### Stage 5, piece 5.2a1, the C113 round: what the review found

- A join makes a `hub` lease that has run out unrenewable. A command
  that stalled past its lease's time could renew the lease beside a
  member that had joined meanwhile, and both wrote. The join now
  raises the fencing number of a `hub` row that has run out, as a take
  by another holder does; the command's renewal then answers that the
  lease is lost. A lease that has not run out refuses the join as
  before.
- `hold_lease` on PostgreSQL locks no row of `nodes`. It locked the
  member's row before the member's lock, the reverse of the order of
  every ending of a member, so a leave, a declaration, a join over a
  stale row or a command's take could deadlock with it. For the
  handle's own member the check at the commit is enough; for another
  node the member's lock is taken shared, after the lease's row.
- The succession on PostgreSQL locks the earlier member's running runs
  and unfinished deployments before it takes the member's lock alone.
  It changed those rows under that lock, and a writer of the member
  that held one of them waited for the lock at its commit: the two
  waited for each other until the server ended one. The strengthened
  test found this.
- A member's id, a member's name and a lease's name have a bound in
  the store, the same on both databases: not empty, no U+0000, at most
  1024 bytes (`check_name`). A wait longer than about 73 million years
  is taken as that long (`LONGEST_WAIT_MS`), so that a time plus a
  wait stays a number the database holds.
- The trait says what a join does with a row of its own id (step 0),
  and that a caller whose join or hold failed joins again with the
  same id.
- Tests: a command that stalled past its lease against a join, with
  the join held at its hook and without; a lease taken for a member
  against the member's leave, by its own handle and by another's; a
  commit under a lease against the take that follows it. The "meets no
  deadlock" test declares through the janitor's own handle, has
  writers that take leases for the member, and ends the member in each
  of five ways in turn. The 100 ms line of the heartbeat holds for
  every beat of nine but the slowest. "Timed by the server" runs on
  servers whose clocks are ahead and behind, which
  `OPENSEAT_TEST_POSTGRES_AHEAD` and `OPENSEAT_TEST_POSTGRES_BEHIND`
  name; without them those two tests are skipped with a line each.
- The test hook `move_clock_back` is removed: no test uses it.

### Stage 5, piece 5.2-H: the harness says only what it did (C114)

Test code and CI only. No behaviour of the Hub changes. The review of
the harness found places where it reported an effect it did not have.

- A node's processes are known for as long as they live. Each Hub is
  started with `setsid` as the leader of a session of its own. A node's
  processes are those in the sessions of its Hubs, those below the Hub
  that runs, and those an earlier look found. Before, they were found
  by their parent alone, and a Hub that ended by itself took its job
  out of the books. `Node::power_off` stops the Hub first, ends
  everything, looks again until a look finds nothing, and fails the
  test if a process is left. The end of a cluster does the same, and
  also fails the test for a process that names the cluster's directory
  and was in no node's books. `Process` has the new field `session`.
- The end of a cluster stops the harness's own database server in
  order, after the nodes. Before, it was killed with everything else
  and left shared memory. `Database::close` names what the server left
  of its System V segments and its files under `/dev/shm`, and removes
  it; the cluster fails its test for any. `Database::shared_memory`
  lists what is there now.
- A required test does not skip. With `OPENSEAT_REQUIRE_CLUSTER=1` a
  test for an unprivileged user fails when the test program is root.
  `verdict` decides from `Facts` whether a test runs, is skipped or
  fails; `can_run` uses it. One test fails where a variable requires
  the cluster tests and a kind of them cannot run.
- CI, job `host`: the step that runs the harness as root names its one
  test with `--exact` and fails unless the result says that one test
  passed. Where it has to install the server programs it runs
  `apt-get update` first and makes no cluster of the system's own.
- "Slow" says what it is. `Mode::Delay`, `Node::slow_database` and
  `Database::slow` are now `Mode::DelayPieces`,
  `Node::slow_database_pieces` and `Database::slow_pieces`. They delay
  every piece that arrives from the node, a read of up to 16 KiB: once
  for a simple query, twice for the first use of a prepared statement,
  once for every piece of a long statement or of a new connection's
  handshake. `Counts::pieces_from_node` counts the pieces,
  `Through::prepared` runs a prepared statement, and
  `Database::new_connection` measures the pieces and the time of a new
  connection. On PostgreSQL 16 with TLS and a password that is six or
  seven pieces.
- A switch that cannot act fails. A node's way to the database is not
  cut, slowed or reconnected while the database as a whole is slowed
  or stopped, and the database as a whole is not slowed, stopped or
  restarted while a node's way is cut or slowed. Each such call fails
  the test with the reason and changes nothing. `Relay::try_set` gives
  the reason as a value. `Database::start` undoes a stop and nothing
  else: a slowdown that was set stays. `Database::whole` and
  `Relay::own_mode` say what is set.
- A change of a relay's mode is exact: when the call returns, no piece
  passes under the mode that was in force before. The first run of the
  hosted `cluster` job failed in `after_cut_off_...` because 99 bytes
  of an answer reached the node just after `cut_database` had
  returned: the relay had read the piece before the cut and wrote it
  after. The cause was this race, not the server's version.
- While a node is cut, a relay also holds the end of a connection:
  the server does not learn that the node closed, and the node does
  not learn that the server did.
- The superuser's password of the harness's server is written with
  mode 0600 into a directory of mode 0700 and removed once the server
  has it. The cluster's directory is closed to other users; where the
  nodes run as another user than the test, that user's group may
  enter.
- `RuntimeDir::Shared` is new and the default: the one place a Hub has
  for its runtime files. `RuntimeDir::Own` for a node outside a
  namespace is refused at `Cluster::start` with the reason, as is
  `RuntimeDir::Of` a node whose directory cannot be given.
  `runtime_places` says where each node's files are.
- The balancer closes a connection on which nothing passes for
  `BalancerOptions::idle_limit`, 75 seconds by default: an upgraded
  connection is cut, and a request whose answer does not come gets
  `504`. It removes the forwarded headers a browser sent and sends
  `X-Forwarded-For`, `X-Forwarded-Proto` and `X-Forwarded-Host` of its
  own. The nodes of a cluster with a balancer list this machine in
  `server.trusted_proxies`. The head of `balancer.rs` lists what the
  balancer does not do that a real one does: it keeps no connection to
  a node, tries no other node, and brings a node back after one good
  check.
- Smaller points of the review. A start of the harness's server that
  fails leaves no server behind. A signal goes to a process only while
  it is still the same process. A Hub in a namespace that ends before
  the test saw it is told from one that does not start.
  `Node::kill_hub` and `Node::stop_clean` keep what is frozen right;
  `stop_clean` refuses a frozen node. As root, the Hubs and the server
  get a small environment: the `PATH` and their user's home.
  `Database::sql` gives the rows of `TABLE` and of `RETURNING`, and
  fails for a statement it cannot classify, where it gave no rows
  before. A second cluster on the thread that holds one is refused.
- Tests: 12 new tests in `tests/cluster_harness.rs`, 26 in all. Each
  of the eight points of C114 and the exact cut has a test that fails
  without it. Of the smaller points only the environment and `sql`
  have one.
- Not built: the two kinds of fault in force together; a runtime
  directory of a node's own outside a namespace, which needs a key in
  the Hub.
- Not run: this round has not run on a hosted runner. The server of
  the harness's own was run with PostgreSQL 16 only.

### Stage 5, piece 5.2-H: what the review of the C114 round left (C115)

Test code only.

- A look at a node's processes goes below the Hub's number only while
  that number is still the Hub's, by number and start time. The Hub of
  a node in a namespace is collected by another process, so its number
  could pass to a stranger before the test knew of the Hub's end, and
  the test runs as root there.
- A session stays a node's while the Hub that led it is there, or,
  once that Hub is gone, while somebody is in it whom an earlier look
  found. A Hub that is the test's own child is collected only after a
  last look, made while its number is still its own.
- A System V segment or a file of the time-shifting library counts as
  the harness's server's only when it is no older than that server's
  start, not by a process number alone.
- The head of `cluster.rs` says which variable requires the test that
  needs root.
- Not taken from the review: a time limit for a relay's write (B4),
  and reporting a stray process without killing it (B5).

### Stage 5, piece 5.2a1, the C115 round: one reading, one lock order

- A join reads the `hub` lease once. It raised a lease that had run
  out in one statement and refused beside a valid lease in the next,
  each with its own reading of the server's clock. A lease that ran
  out between the two was neither raised nor a refusal, and the
  stalled command could renew beside the member. The join now locks
  the `hub` row and decides on one reading: a valid lease refuses the
  join, any other is raised.
- One lock order for every transaction that ends or cleans a member
  and changes its work: the rows of runs and deployments first, by id,
  then the member's row, then the member's lock. The succession and
  `clean_member` are the two such transactions. The cleaning locked
  the member's row first and the deployments after, the reverse of the
  succession since the last round, and the two could deadlock. The
  cleaning now locks the deployments first; the succession also locks
  the member's row, where it is ended and not cleaned, before the
  member's lock.
- A renewal that finds its lease ended by a join says so: "the `hub`
  lease ran out before it was renewed, and a node has joined this
  database since". It named the command itself as "another Hub".
- `hold_lease` refuses a node id that `check_name` refuses, on both
  databases.
- CI: the job `cluster` starts two PostgreSQL servers whose clocks are
  a minute ahead and a minute behind, and runs the store's three
  "timed by the server" tests against them. With
  `OPENSEAT_REQUIRE_CLUSTER=1` the two tests that need those servers
  fail without them, and no longer report a pass.
- Tests: a join held right after it read the lease, with the lease
  made to run out there; a cleaning and a succession, each held with
  its locks taken while the other comes; in the test that meets no
  deadlock, a sixth kind of round races a cleaning with the
  successor's join.

### Stage 5, piece 5.2a2: the Hub joins its database as a member

- Every Hub joins its database as a member when it starts: a row in
  `nodes` with the node's name, the release, the platform and a mark
  of its host. A release admits one member that is not ended (C90). A
  second Hub of another node waits 35 seconds and stops with
  `storage.database_in_use`, naming the first, and leaves no row that
  is not ended. Several members at once need the feature
  that feature of `openseat-hub`. No release is built with it:
  the scripts that build the package and the image refuse a Hub that
  has its marker.
- New configuration: `[node] name` (default: the host's own name on
  PostgreSQL, `local` on SQLite) and `[cluster]` with `node_timeout`,
  `run_grace` and `poll_interval`. `[cluster]` is refused with SQLite.
  A Hub with the configuration of 5.1 starts as before and is the one
  member.
- Every Hub holds an exclusive lock on `member.lock` in its runtime
  directory for its life (C93). The lock, with the boot's identifier
  and the file's device and inode numbers in the member's row, proves
  to the next start that the earlier process has ended. A Hub that was
  killed and is started again on the same host takes over at once: the
  earlier row becomes `gone` with `succeeded`. Until now a Hub on
  PostgreSQL waited up to 30 seconds for its old lease. A second Hub
  with the runtime directory of a running one is refused at once with
  `node.name_taken`, on SQLite as well.
- A start with a name whose row is fresh and was written by another
  boot, or with another lock file, waits. It joins once the row's
  heartbeat is older than `cluster.node_timeout`, and declares the row
  gone itself (C106). In a build that admits several members it refuses with
  `node.name_taken` after 45 seconds.
- On PostgreSQL a member sends a heartbeat every 5 seconds. On SQLite
  nothing periodic is written for the membership. From 20 seconds
  after its last answered heartbeat a Hub starts no work and sends no
  write, as 5.1's Hub did for its lease.
- A Hub whose heartbeat is answered "gone" rejoins (C92): it cancels
  the work of the earlier member, joins as a new member, keeps what it
  runs and is `active` again. Its readiness does not change meanwhile.
  A task of the earlier member commits nothing afterwards (C96): the
  deployer's tasks keep the store handle of their first call.
- A Hub stopped by the stop signal ends its row as `left`: `stopped`,
  or `stopped_running` while instances or runs go on (C111). The next
  start does not wait.
- The Hub no longer holds the `hub` lease; the commands do, as before.
  The scheduler, the follower and the outbox hold the lease
  `scheduler` as a member (`hold_lease`), and write under it. A schema
  from before the members is still migrated under the `hub` lease, and
  the Hub joins after that.
- `/.openseat-hub/ready` needs an active member, or one that rejoins.
- `GET /api/v1/admin/nodes` and `openseat admin nodes` list the
  members that are not ended and those that ended within a day.
  `admin status` names the node.
- `openseat-hub check` prints a `node:` section: the name, the runtime
  directory, who last took the lock, and on PostgreSQL the members,
  this host's clock beside the database's, and whether a Hub started
  now could join. A runtime directory outside the data directory that
  is not in memory is a problem. A unit that would remove the
  directory at a stop, and a host that was suspended since it booted,
  are warnings. `check` takes no lock.
- New error codes: `node.name_taken`, `node.mismatch`,
  `node.filesystem` and `node.session_elsewhere`. The last two are not
  given by any Hub yet.
- `openseat_types::release::SERIAL` is 1. A member whose release is
  more than one before or after another's is refused with
  `node.mismatch`.
- In the store (a commit of its own): a handle that follows the
  member (`HubStore::following`), and the task scopes `pin_task` and
  `under_lease`.
- New guide `docs/cluster.md`; `configuration.md`, `postgres.md`,
  `cli.md` and `troubleshooting.md` are brought up to date.
- Tests: `tests/members.rs` (one Hub as a member, on both databases),
  `tests/e2e_postgres.rs` (several Hubs on one database, a Hub cut
  off, a rejoin), `tests/cluster_harness.rs` (as root: two Hubs with
  one name in namespaces, three nodes at once, the schedules across
  three nodes), unit tests of `case_of`, of the lock and of `check`'s
  findings, and store tests of the follow handle and the scopes.
- Tests changed because what they stated is no longer true. A Hub
  killed and started again no longer waits for a lease; the test now
  states the succession within 10 seconds. A Hub cut off is no longer
  displaced by a second Hub that takes its lease; the test now states
  that it carries on as the same member. In the harness's test of
  three nodes in turn, the second node beside the first now stops at
  once with `node.name_taken`, because the two share a runtime
  directory. The harness's test of a node in a namespace reads the
  Hub's own process number from `nodes.pid`. The deployer's tests join
  a member before they start, because the leases are held by members.
  The route count is 92 and the error code count 144.
- Not in this piece: the janitor (5.2a3), the checks of the shared
  data directory, the take-back of runs and instances at a rejoin
  beyond keeping them, and a way to give a Hub outside a namespace a
  runtime directory of its own.

### Stage 5, piece 5.2a1: an ending stores one time

- On PostgreSQL a member that is cleaned with its ending (an orderly
  leave with nothing running, the succession) could get `cleaned_at`
  one millisecond after `ended_at`: the statement read the server's
  clock twice. It now reads it once. The same for the other statements
  of the members that used the time in two places: the two that end a
  member's deployments (`finished_at`, `updated_at`), the two of a
  member's lease, and the read of how long a silent member still keeps
  a command out. SQLite always took one time.
- Tests: each of these statements reads the clock once (read from the
  source); 300 leaves and 300 successions each store one time.

### Stage 5, piece 5.2a2, the C116 round: what the review found, and `[node] runtime_dir`

- A rejoin ends what the earlier member left (C116(1)). At the step
  `joined` the Hub ends, through the new member's handle, the
  unfinished deployments that name the earlier member and that no task
  of this process drives, as `deploy.interrupted`, fails the changes
  that were under way when the rejoin began, and frees their spaces.
  The space no longer answers `deploy.in_progress` until a restart.
  The deployer learns the new member's id before the handles follow
  it. The housekeeping counts the earlier ids of its own process as
  its own.
- A start recovers its own earlier member's work only (C116(2)).
  With one member (a build that admits one member, and SQLite) a
  start does what 5.1 did: it takes up or fails everything that no
  live other member holds. With several members it takes the work
  that names its own id, the work of ended members with its own
  node's name, and the rows that name no member. It leaves the work
  of ended members of other names to the janitor (5.2a3), and the
  work of live members alone. While another member lives it leaves
  unfinished changes, environments in `building` and temporary
  directories of uploads as they are and says so in the log: such a
  row names no member, so the start cannot know whose it is.
- New key `[node] runtime_dir` (C116(3)): the directory of the
  member's lock. It must be an absolute path. The default is as
  before. A Hub that cannot make or lock the directory refuses to
  start with the new code `node.runtime_dir`. `check` judges the
  directory that is used, and warns about
  `RuntimeDirectoryPreserve=restart` as well. The error code count is
  145.
- A node's default name is made from the host's name (C116(4)):
  lower case, every other character than `a` to `z`, `0` to `9` and
  `-` becomes `-`, cut to 40 characters. A name set with `node.name`
  is still checked strictly. The message of `node.name_taken` names
  the key.
- The outbox is not marked before sending (C116(5)): nothing changed
  in the product. A new test kills the sender between sending and
  recording: the mail arrives twice at most and is recorded once.
- In the store (commits of their own): the succession locks runs
  `FOR NO KEY UPDATE` (C116(7)), and a store says whether it was
  closed (`is_closed`).
- Two faults that the first hosted run of the tests showed. A start
  that was refused, and a Hub that was dropped, kept the member's
  lock and the database open: the rejoin steps held the deployer,
  the deployer's start gate held the membership. The gate now holds
  it weakly. And a Hub whose store was closed counted as running for
  the lock: the next Hub of the same process was refused by its own
  process's lock. A process now holds one lock per directory, and a
  later Hub of the process takes it over from an earlier one whose
  store is closed. Another process is refused as before. A start that
  is refused after it opened the database now closes it before it
  answers: on SQLite the next start in the same process was refused
  with `storage.database_unavailable` by the connections still open.
- The tests never make or lock anything in the machine's
  `/run/openseat`. The host tests on the `systemd` backend put the
  member's lock in a directory of the test user's own in the temporary
  directory, with `node.runtime_dir`; so do the tests of
  `[isolation] require` and of the safeguards on `systemd`.
- The line that says how the Hub joined is written after the
  warnings of the start, so that the start log of a Hub with a
  backend for testing begins with `TESTING ONLY` again (the image's
  test).
- The harness gives a node outside a namespace a runtime directory of
  its own through the key. The tests of three nodes at once and of
  the schedules across three nodes need no root and run in the
  `cluster` job. `tests/members.rs` on PostgreSQL without the feature
  runs in the `postgres` job.
- Tests: a deployment under way at a rejoin, end to end on
  PostgreSQL; a first Hub that lives but is silent, for the build
  without the feature; the lock's directory and its refusal; a Hub
  stopped by closing its store, and a Hub dropped, in one process;
  the deployer's `tests/members.rs`; the store's test of the lock
  mode; the name made from the host's; the mail test above. The body
  of `a_backend_without_a_required_protection_serves_the_api_and_deploys_nothing`
  is back.
- Tests changed because what they stated is no longer true. The
  harness's test that a runtime directory of its own outside a
  namespace is refused now states that it is given, and that a
  directory "of" a node that does not exist is refused before
  anything starts; it has a new name. The unit test of `check` now
  states that `RuntimeDirectoryPreserve=restart` is warned about. The
  test of a node without a name now states the mapped name. The test
  of the schedules across three nodes waits, before it stops the
  holder, until the run of the last firing has ended and the next
  firing is at least 20 s away. A run that is under way when its
  member stops stays unfinished until the runs of an ended member are
  taken over (5.2d1; the janitor of 5.2a3 ends the member, not its
  runs), and holds every later firing of the schedule back with
  `run.already_active`, whichever node holds the lease. That, not a
  late take-over of the lease, made the hosted run fail: in a run
  here with a job of 20 s the lease was taken over within 10 s, and
  each later firing was refused. The test of the start log's first line
  reads the first line on SQLite only, as the image's test does; on
  PostgreSQL the lines of the database's opening come first.
- Comments only (C116(8)): a run's watcher will pin its handle at its
  spawn with piece 5.2d1; a refused rejoin will stop the runs it
  could not keep with the take-back.

### Stage 4, C157: no host path in a move's refusals; a refused record keeps the output; 251 by itself

- On `podman`, the refusal of the look at a space's data while its
  neutral form is there, the error of a move's note that does not fit
  what is there, and the error of a neutral form that no note explains
  no longer name a path of the host. They can become a deployment's
  failure, which the space's owner reads. They name the space and the
  state; the paths go to the Hub's log as a warning. C147(3) did this
  for one refusal and missed these three.
- A run whose output is kept: when the database refuses the record of
  the output after its tree was moved into place, the tree is no longer
  removed. An error that says the database cannot be reached is asked
  again, twice as long after each try, as the finish of a kept run is;
  the run stays `running` meanwhile. A Hub that lets go of its runs
  records nothing, and the next Hub finds the stored tree and records
  it. A run cancelled meanwhile gives its output up. Before, the tree
  was removed, the run recorded lost, and the next look answered that
  the run "left no output directory".
- New: the sweep of a job space's outputs. Each pass of retention, and
  each run's end, removes an output directory that no record names,
  once its run is over or its run's record is gone. Before, nothing
  removed such a directory; the plan's "sweep that already removes
  outputs no run names" did not exist.
- The shim's exit record says whether the watch of a run's trees ended
  the workload (`tree_limit=true` or `false`). Status 251 with a record
  that says `false` is the workload's own: the run fails with
  `run.failed` and exit code 251, not `run.output_too_large`. A record
  without the field (a shim of an earlier release) and a record the Hub
  cannot read leave the reading by the status, as before. On a real
  host the Hub usually cannot read the record (the file is the
  runtime's, 0640), so there a workload's own 251 is still read as the
  limit. A Hub of an earlier release refuses a record with the new
  field and reads it as no record.
- A build step that ends with 251 has no exit record the Hub reads. Its
  message now names the status and both readings, and points to the
  shim's line in the build's log, instead of saying that the scratch
  tree grew past its limit.
- `docs/podman.md` and `docs/troubleshooting.md` say this.
- Tests: the move's refusals hold no path of the host's data directory
  (`a_neutral_form_beside_data_with_no_note_is_kept_and_named`,
  `a_state_the_note_cannot_explain_keeps_its_note`); a record of an
  output refused once is recorded at the next look
  (`a_refused_record_of_an_output_keeps_it_for_the_next_look`); the
  sweep of outputs; `run_end` with and without the claim and with an
  older shim's record; the shim's record with the limit and with a
  workload that exits 251 by itself.
- Tests changed because what they stated is no longer true:
  `a_neutral_form_beside_data_with_no_note_is_kept_and_named` asserted
  that the errors name the neutral form's path; it now asserts that
  they name the space and no path of the host.

### Tests on slow machines: a log written after its result, and faults taken by the wrong reader (51D1)

No fault of the product was found in this round. Each failure below was
a test that looked or acted before the thing it waited for had happened.

- Hosted failure on PostgreSQL 19:
  `a_deployment_cut_off_by_a_hub_stop_is_marked_interrupted_at_the_next_start`
  found no phase in the error of the interrupted deployment. The test
  plays a stopped Hub by holding the build of the first process; that
  process still runs in the test and writes to the same log file. The
  helper `Hub::until_state` returned once the state was stored, before
  the phase's `started` event was written. The next Hub then wrote the
  result, the first process wrote its events after it, and a log whose
  last event is not the result names no phase. A Hub that has really
  stopped writes nothing. `Hub::until_state` now also waits for the
  phase's `started` event, for all its callers. This test also waits
  until the build has begun; the first process writes nothing after
  that.
- Hosted failure on SQLite:
  `a_rebuild_that_cannot_take_its_second_look_cancels_and_looks_again`
  timed out waiting for the cancel of the rebuild's deployment. The test
  held the rebuild's second read of the space, and then set a fault for
  the next read of a space that succeeded. Other tasks read the space
  too (the deployment's own task, the move's), and on a slow database
  one of them took the fault while the held read was still on its way.
  The faulty store has a new call, `Faulty::let_go_and_lose`: the calls
  held now go on and lose their answers, and no other call does. This
  test and its twin for a move,
  `a_move_that_cannot_take_its_second_look_is_cancelled_and_undone`, use
  it. The test also waits until the deployment stands in its build
  before it lets the read go.
- The twin for a move failed once more in the sweep, with the move
  finished on `b` where it should be undone. The test let the move's
  take go on once the move's row named its deployment. The move's first
  phase stores that name already, so the wait ended at once. When the
  read that was let go took longer than the test's own reads, the take
  ended and the move passed its last step before the rebuild asked the
  deployment to stop, and nothing was left to see the cancel. That is
  the intended order: a cancel is seen between the steps of a move
  (C114). The test now waits until the rebuild has asked the
  deployment to stop. For this, the deployer has an addition that only
  tests use: `cancel_asked` says whether a deployment that this process
  drives was asked to stop.
- Found by the sweep, before this round's last change:
  - `a_failed_run_is_retried_after_a_wait_that_doubles` moved the clock
    by 28 seconds after it had waited for the first run to end. That
    wait moves the clock too, so on a slow machine the retry's time had
    passed already. The clock is now moved to two seconds before the
    retry's time, measured from the failure.
  - `test_starts_that_decide_nothing_spend_at_most_their_own_attempt`
    counted the test starts before the start of the last run, which the
    runner makes at a later look. It now waits for that start.
  - `a_run_that_does_not_fit_keeps_its_turn_before_smaller_runs` and
    nine other waits of the `jobs`, `mail` and `moving` suites gave up
    after 20 to 400 short pauses. They now give up after 4000 (2000 in
    `mail`), as the harness's own waits do.
  - `two_starts_racing_the_end_of_a_rebuild_leave_one_driven` now says
    what each start left when it fails. It did not fail again.

### Stage 5, piece 5.2a2, the C120 round: what the last review found

- The first start after an upgrade serves (C120(1)). On PostgreSQL a
  start on a schema of the release before takes the `hub` lease,
  migrates and gives the lease up. Giving it up shut the store for
  good, the Hub joined through the same store, and the start ended
  after 5 seconds with `storage.database_unavailable`; only the second
  start served. The start now closes that store and joins through one
  opened anew. SQLite and `db copy` did not have the fault: SQLite has
  no such lease, and `db copy` closes its store after the release.
- A rejoin does not wait on itself (C120(2)). The rejoin ran inside the
  task that sends the heartbeat. A rejoin that was not active within
  20 seconds of its join could then never become active: writes
  answered `503` until a restart. The rejoin now runs in a task of its
  own, and the heartbeat of the new member is sent while it waits. A
  member that cannot become active within an hour gives up, at a
  rejoin and at a start, and says what it waited for; a rejoin is then
  refused as any other refused rejoin. While it waits, the warning is
  written once, not each second.
- A deployment that a stop or a kill cut gets its end as before
  (C120(3)). The join of the next start ends such a deployment in the
  database, so the recovery found nothing: no failed phase and no
  result in the log, no event `deployment.failed`, no failed try of a
  followed commit. The join now answers the deployments it ended, each
  with the state it was in (`MemberRepo::join_member_ending`,
  `MemberHold::ended_deployments`), and the start writes for each what
  the recovery writes (`Deployer::write_ends`). A join whose answer is
  lost with its connection after it committed still leaves such a
  deployment without these.
- Documents (C120(4), (5)). `docs/upgrade.md` has the twenty-first
  migration and what the member changes for an installation of the
  release before: the lock and its directory, the node's name, the
  rows in `nodes`, the longer wait of commands after a Hub that did
  not stop, a Hub that cannot join again, and cut deployments.
  `docs/postgres.md` and `docs/troubleshooting.md` say that a command
  waits 5 minutes and 40 seconds after the last heartbeat of a Hub that
  was killed. Commands that take these times from `[cluster]` come with
  piece 5.2a3.
- The host tests put the member's lock in memory. The round before put
  it in the temporary directory, which is on a disk, and `openseat-hub
  check` then reports a problem and ends with 1, as it must: the tests
  on the `systemd` backend that run `check` failed on the hosted
  runners. `scripts/host-tests.sh` now makes `/run/openseat-test-lock`
  for the test user and removes it when it ends; without the script the
  tests use a directory of the user's own on `/dev/shm`. The tests look
  at the file system and stop with a reason where neither is in memory.
- Tests: a Hub on a schema at migration 20 serves at its first start,
  on PostgreSQL, also while a lease of the release before is still
  valid, and on SQLite; a rejoin whose activation the database refuses
  for 25 seconds becomes active afterwards; the wait for the activation
  ends after its bound; the succession answers what it ended (the
  store's conformance case, on both databases); the deployer writes
  the ends; a Hub stopped, and killed, during a deployment has the
  event and the end of the log after its start, on both databases.
- Tests changed to check what they said (C120(6)). The test of `admin
  nodes` now also asks with an administrator's token without the
  `admin` scope and as a user who is no administrator, and expects
  `403`. The harness's request that is asked again while statements are
  slow reads each refusal and accepts only `503` with
  `storage.database_unavailable`.

### Stage 5, piece 5.2a2, the C121 round: the end of a cut deployment is read from its log

- The end of a cut deployment does not depend on one start's memory
  (C121(1)). The join of a start ends such a deployment in the database
  and answers it, and the start wrote the rest of the end much later.
  A start that was refused or killed in between lost the answer, the
  join of the next start answered nothing, and the deployment kept a
  row with no failed phase and no result in its log, no event
  `deployment.failed` and no failed try of a followed commit. The
  recovery (`Deployer::recover`) now asks the logs: each log file of
  the data directory whose last record is not the result names a
  deployment, and where its row is `failed` with `deploy.interrupted`
  and is this start's work, the end is written. The phase that failed
  is the one the log says began last and did not end.
  `RecoveryReport::ends` lists these deployments. This also covers a
  join whose answer was lost with its connection, which the round
  before named as a limit.
- An end is written only where the log has no result, so it cannot be
  written twice: not by a second start, not by the same list given
  again.
- An end that cannot be written is logged, and the next is written.
  It does not end the start: `Deployer::write_ends` answers no error
  any more. Where the log cannot be opened, nothing of that end is
  written, the event included, so that a later start writes all of it
  once.
- The join still answers what it ended, and the start still writes
  those ends first (`Deployer::write_ends`). The list is a help only:
  it carries the state each deployment was in, and names one that was
  cut before its log had a file, which the logs cannot name.
- A deployment that a join recorded as `succeeded` because its version
  is active is treated the same way: where its log has no result, the
  recovery writes the note, the result and the event
  `deployment.succeeded` with `written_late`. The decision names the
  failed ones; the lost answer loses both alike.
- `docs/upgrade.md` (C121(2)). `openseat-hub check` asks for memory
  (tmpfs) only of a runtime directory outside the data directory, and
  accepts the default inside it, with a warning on PostgreSQL. A start
  ends the row of the start before at once only on the same boot; after
  a reboot it waits up to 45 seconds for that row's heartbeat to be
  old. A cut deployment gets its end also after a refused start.
- Tests: a join whose answer is dropped, a second join that answers
  nothing, and a recovery that writes the end once, with a third start
  that writes nothing; two cut deployments of which one log cannot be
  opened, from the join's list and from the logs alone; a Hub killed
  during a deployment, a first start refused after its join, and a
  second start that serves, with one event and one result, also after
  one more start.
- Test changed to state what is true: the deployer's test of the join's
  list said that the recovery before `write_ends` writes nothing. The
  recovery now writes such an end itself, so the test gives the list
  first and then sees the recovery and the same list write nothing
  more.
- Left as they are (C121(3)): the hour's bound on a start's wait, the
  rejoin's flag after a panic, the strong reference a rejoin holds, a
  stop racing a rejoin, no test for a failed migration or a failed
  reopening.

### Stage 4, C159: no host path in any refusal of a move; the sweep of outputs tested and going on

- No refusal of a move on `podman` tells the owner a path of the host
  (C159(1)). C157 took the path out of three refusals; others still
  named one: a neutral form that is not the Hub's directory, something
  else where the space's data is, runs that still hold the space (this
  one is written into the deployment's log at each try), a path that
  could not be looked at or removed, a note that cannot be read, and a
  file system without room. The rule is now applied once, where the
  answer of a move's operation leaves the backend
  (`PodmanBackend::move_answer`, for `space_data_empty`,
  `hand_over_space`, `take_space`, `space_data_size` and
  `room_for_move`). A path in the message or in the detail is replaced
  by `(a path on the host; the Hub's log names it)`, and the message as
  it was goes to the Hub's log: as a warning, or as information for a
  busy answer, which is asked again every few seconds. A path is found
  by the directories the kind works in and by its form (a `/` at the
  start of a word). What the error is (busy, refused, its code) does
  not change.
- Changed for the operator: the errors of a move's steps for a note
  that cannot be read named the note's path. They no longer do; the
  Hub's log and `openseat-hub check` name it. The message of
  `storage.no_space` for a move no longer names the file system
  without room; the Hub's log does.
- The sweep of a job space's outputs goes on after a removal that
  failed (C159(3)). It logs the failure as a warning, removes the
  directories after it, and answers the first failure at its end, so
  the retention pass still reports it. Before, the first failure ended
  the sweep, and at a run's end nothing said so. The sweep now takes
  the directories in the order of their names.
- `docs/podman.md` says the rule for every step of a move.
- Tests (C159(1)): `no_refusal_of_a_move_names_a_path_of_the_host` goes
  over the refusals whose words are made with a path. Every refusal of
  a move's operation in the tests of the `podman` kind with a fake
  runtime (37 places) now passes through one check: none of the
  place's directories, and nothing of the form of an absolute path, in
  the message or the detail. A unit test states the rule on texts.
- Tests (C159(2)): the sweep removes the output directory of a run that
  is over, keeps the one of a run that still goes, and keeps one whose
  record was stored after the records were read
  (`the_sweep_removes_the_output_of_a_run_that_is_over_and_keeps_one_recorded_late`);
  storing a kept output ends `released` (the next Hub records and
  publishes the output), ends `cancelled` (the run ends cancelled and
  the space serves what it served), and ends with an error of the
  store that is not "unavailable" (the run ends lost, the sweep takes
  its tree).
- Tests (C159(3)): three directories no record names, the first deeper
  than a removal goes; the other two are removed and the pass reports
  the failure.
- Test changed because what it stated is no longer true:
  `an_unreadable_note_is_named_and_never_read_as_nothing_changed`
  asserted that the errors of the hand-over, the take and the count
  name the note's path. It now asserts that they do not, and that
  `unreadable_notes`, which `check` prints, still does.
- Left (C159(4)): a kept output waiting without a line in the run's
  log; a late record by a Hub that lost its lease; an older Hub reading
  a record with a tree limit; the build message quoting the shim's
  line.

### Stage 5, piece 5.2b1a: the shared directory, first round (C117)

The first of two rounds of piece 5.2b1. A build without the feature
the several-members feature admits one active member as before; on SQLite the
only change of behaviour is the refusal below.

- New in `openseat-types`: `shared.rs`. `Guarded` is a set of at most
  sixteen threads for calls on the data directory. A call has a time
  limit (5 s on PostgreSQL, none on SQLite); a call that passes it is
  let go and never waited for, and its thread comes back to the set
  when the call returns. With all sixteen waiting, a call is refused
  at once. When no call was answered in time for 30 s the state is
  `stuck`; one call answered in time ends it. `open_named` opens the
  parent directory before the name. `Layout::members_dir()`.
- New in the Hub: `mounts.rs` reads the mount of a path from the
  mount table: its kind, the NFS version, and the options that are
  refused (`soft`, `softerr`, `nolock`, `local_lock` other than
  `none`, read-only) or warned about (`noac`, `actimeo=0`,
  `acregmax=0`, a network file system that was not tried).
- New in the Hub: `shared.rs`. On PostgreSQL, before a member becomes
  active, it checks the mount's options, that the instances' sockets
  are not on the data directory's network file system, and that the
  lock's directory is not inside a data directory that is a network
  mount or that a node of another name uses (C116(3), C117(3)); it
  writes and syncs `members/<its id>` with the value of its row, and
  reads the file of the oldest active member. A failed check stops the
  Hub with `node.filesystem`, which names the check; the row stays
  `joining` and carries the message. Then the member waits until an
  active member has read its file: every active member looks every
  5 s. A member not seen after 15 s logs why and shows it in
  `admin nodes`, and keeps waiting. A rejoin makes the checks again.
- A member whose data directory is stuck starts no instance, run or
  build, logs it, records the event `node.storage_stuck`, and tries a
  small read every 10 s. While it answers it tries one every 5 s, so
  that a node without work finds an outage too.
- A member publishes `{"storage":"answers"|"stuck","warnings":[…]}`
  with its heartbeat. `GET /api/v1/admin/nodes` has the two new fields
  `storage` and `warnings` for each node; `openseat admin nodes` has
  the column `STORAGE` and a line for each warning.
- `/.openseat-hub/ready` has three answers: `200`; `404` for an active
  member that is stuck while another active member's directory
  answers; `503` as before. Another member's heartbeat counts when it
  is at most three heartbeats old and was written at least 10 s after
  this node became stuck. With the directory stuck for every node,
  each answers `200`.
- A Hub on SQLite whose database file is on a network mount that keeps
  locks locally refuses to start with `storage.database_unsupported`
  (C76); on any other network mount it warns at each start.
- `openseat-hub check` prints `filesystem:` lines: the mount, the
  findings (a problem on PostgreSQL, a warning on SQLite), the SQLite
  case as a problem, a file written and synced, the files of the
  active members, and that the trial as root is not tried.
- Only in a build with the several-members feature, for tests: a stand-in layer
  in front of the guarded calls, steered by a control file that a
  variable names (`stand_still`, `slow_ms=N`, `refuse_chown`,
  `no_noreplace`), and a file of mount-table lines that a second
  variable names. The Hub logs a warning when either is in use.
- Tests: unit tests of the set of threads and the state; of the mount
  table on given texts; of the findings, the three answers, what is
  published, the SQLite decision and a real SQLite start on a given
  mount; the member's file and the witness on PostgreSQL; a test that
  reads the Hub's source and fails when a guarded call is made while a
  lock is held. New `tests/cluster_storage.rs`, in the CI job
  `cluster`: a refused mount leaves the node `joining` with
  `node.filesystem`; a warned one joins and shows the warning; a node
  on a copy of the directory stays `joining` and is active on the real
  one; a guarded call of 60 s succeeds on SQLite; a node whose
  directory stands still is shown as stuck, answers `404`, keeps its
  heartbeat and answers `200` again within 15 s; with the directory
  standing still for every node each answers `200` and a run waits.
- A test changed because what it stated is no longer true:
  `three_nodes_on_one_database_are_all_active_and_each_lists_the_three`
  in `e2e_postgres.rs` gave each node a data directory of its own. A
  second node on another directory is now never seen. The three nodes
  share one data directory, each with a runtime directory of its own.
  For the same reason the second Hub of
  `a_second_hub_of_another_name_waits_then_refuses_and_a_clean_stop_lets_it_in_at_once`,
  in a build with the feature, now uses the first one's data directory
  and a runtime directory of its own; the part for a build without the
  feature is unchanged. In `members.rs` the comparison of the list of
  nodes before and after `check` leaves out `storage` and `warnings`,
  which are there from a member's first heartbeat on.
- Not in this round (5.2b1b): the executor's, the deployer's and the
  proxy's work on the data directory through the guarded threads; the
  syncing of logs; putting in place without the no-replace rename and
  the helper's new protocol version; the helper's trial as root; `503`
  for published output while stuck.

### Stage 5, piece 5.2a3: the janitor, retention under its lease, and the commands that need the database alone

- On PostgreSQL every Hub runs the janitor; the one that holds the
  lease `janitor` (30 s, a pass every 10 s) declares `gone` (`silent`)
  each other member whose heartbeat is older than
  `cluster.node_timeout` by the database's clock, with one event
  `node.gone`, and cleans up after each `gone` member and each member
  that `left` as `stopped_running` once its heartbeat is that old. The
  deployments a cleaning fails end with `deploy.interrupted`: the
  cleaning now answers their ids (C118(4)), and the janitor writes
  their log's last line, the event `deployment.failed` and a failed
  source deployment, under its lease. Rows that ended more than a day
  ago, or longer while a command still waits for them, are removed.
  There is no janitor on SQLite (C90).
- A node judges others only while it may work and its own last
  heartbeats were on time: six, or as many as cover
  `cluster.node_timeout` (C118(1)). A database slow for every node
  declares nobody.
- The wait for a silent node (`cluster.run_grace` + 10 s + the longer
  of 30 s and a tenth of `run_grace`) is counted on the database's
  clock and on the holder's own; the count starts again when the lease
  is lost, its holder or fencing changes, or a renewal came more than
  20 s late (C95).
- Retention cleans up old parts only as the holder of the lease
  `retention`, renewed every 10 s, and stops between parts when a
  renewal fails or 20 s pass without one. Forgetting old uploads is
  not under the lease.
- A start that finds earlier rows of its node ended while the host
  lived takes back what they still run (C100); until piece 5.2d1 that
  moves nothing.
- `rotate-keys`, `init-admin`, `backend open`, `backend assign` and
  `db copy` count every member, by the command's own `[cluster]`
  times: a fresh node is named, a silent one is waited for and the
  refusal says how many seconds are left, and a node that left with
  runs going on lets the command run, which names those runs on its
  standard error (C106, C111).
- Tests: the janitor's decision, its waits and `wait_of`, without a
  database; a pass end to end and a pass without the lease, in the
  deployer, on both databases; the store's conformance case of the
  deployments a cleaning names, on both databases; retention under its
  lease; the janitor's lease on PostgreSQL and none on SQLite
  (`tests/members.rs`); `rotate-keys` after an orderly stop and after a
  kill, and beside a node that is cut off, in `e2e_postgres.rs`; three
  nodes with one killed and one powered off, and a slow database and a
  slow node, in the new `tests/cluster_members.rs`, which the `cluster`
  job runs (about 6 minutes; the two new lines of `e2e_postgres.rs`
  take about 4).
- The helper of `e2e_postgres.rs` that ends a member as the janitor
  does deletes its heartbeat row too, as the janitor does. Comments
  that said the janitor would come with this piece now say what it
  does; the run that a stopped member leaves unfinished is ended once
  piece 5.2d1 takes runs over, not by the janitor.

### Stage 5, piece 5.2a2, the C122 round: the log's result is written last

- The log's result is the last thing written of an end (C122(1)). The
  result in the log is what says that an end is written. It was
  written and synced before the event was queued, so a start that was
  killed or refused right after its recovery left the log finished and
  the event lost for good. The order is now: a line in the log that
  says the Hub writes the end, the event, the failed try of a followed
  commit, the events flushed, then the failed phase and the result in
  the log. This holds for an end the recovery writes for a row it ends
  itself, for one a join ended, and for a late success.
- A start that was cut between the event and the result leaves a log
  that ends with that line. The next start writes the end again, and
  the detail of its event `deployment.failed` has `written_late`. An
  event twice is the lesser fault. The line is not synced by itself:
  after a loss of power the second event may come without the mark.
- `EventSink` (`openseat-types`) has `flush`, which waits until what
  was recorded is written. The store's `EventWriter` implements it;
  the default does nothing.
- A result that could not be written is no result (C122(2)).
  `DeployLog::result` answers whether the record is in the file and
  the file was synced. An end whose result failed is not counted as
  written, is logged, and is not tried again by the same process, so
  one start writes one event. A later start tries again.
- Tests (C122(3)): the event is recorded while the log has no result,
  and a repeat after a cut says `written_late`; a log whose last record
  is half written gets its end on lines of its own; the deployment of
  a member that lives gets no end from another start, though its log
  is in the directory and has no result; a log that opens and takes no
  write (the device that is always full stands for a full file system)
  gives one event in that start and the whole end at the next. Unit
  tests of the result that is not written and of how a log ends.
  `DeployLogs::open_on` is for these tests only.
- Left (C122(4)): the whole log read to find the phase that was cut;
  the scan of the log directory at every start; the phase differing by
  which start wrote the end; a late success whose line says the
  database was out of reach; the owed ends of a node that was renamed.

### Stage 4, C160: a move's preparation and removal pass the rule; a root only where a path begins

- Two more ways out of a move are closed (C160(1)). A move also
  prepares a space's data on its target and removes what an earlier
  move left there. Those two operations of the `podman` kind did not
  pass the rule of C159(1), and the first one's message goes into the
  deployment's log. `Backend::move_refusal` is what the error of
  `prepare_space` or `remove_space` says where a move asked for the
  operation. On `podman` it applies the rule of a move's refusals; the
  other kinds give the error back. `Backends::prepare_space_for_move`
  and `Backends::remove_space_for_move` call it, and the deployer uses
  them at its three places in a move: the preparation of an empty
  target, the preparation at the activation of a move's deployment,
  and the removal of what an earlier move left on the target.
- What was chosen, and why: the two operations also serve a
  deployment that is no move, a run and a deletion, and the removal of
  what a move left on its source, which an operator reads in `admin
  status`. Those answers are not changed: only an error that a move
  asked for passes the rule. The method has no default, as no
  operation of a backend has, so an implementation that wraps another
  must state it.
- A directory of the host is replaced only where a path begins
  (C160(2)). A short data directory such as `/data` was replaced inside
  a relative name of the owner's (`docs/data/x.csv`), and an address
  `unix://` kept a mark and the rest of the path. The rule now looks at
  each place where a path can begin: a known directory there, `~/`, or
  the slashes of an absolute path. An address `unix://` or `file://`
  in front of one is replaced whole. The rule no longer puts a mark
  into the text, so none can be left in a message.
- The Hub's log gets the detail of the error as it was, not only the
  message, where a path stood in the detail (C160(3)).
- Tests: the unit test of the rule has the texts of C160(2), among
  them `docs/data/x.csv` with the directory `/data`, the two schemes,
  `~/`, a relative directory that is a common word, and a check that
  nothing but the text and the placeholder comes out; the test over
  every refusal of a move covers the preparation and the removal, each
  with a path before and none after, and the same kind of error; the
  deployer's tests see that a move's preparation and removal passed
  the backend's rule and that a deletion's removal did not.
- `docs/podman.md` says the seven steps and the rule of a path's start.
- Left (C160(4)): the same move on the `systemd` kind still names host
  paths; the two orderings the sweep's tests rely on. Also left: the
  keys of an error's detail; `file://` with a host name before the
  path; the busy answer's original is logged at level info only.


### Stage 5, piece 5.2b1b: the shared directory, second round (C117, C123)

- Published output is served through the guarded threads. While the
  data directory does not answer, a request for a space's output gets
  `503` with `Retry-After` and the code `node.filesystem` within about
  5 s, and a read that is not answered in the middle of a file ends the
  response. No new error code.
- Logs. A reader of an instance's, a build's or a run's log opens the
  file again for each look, its directory first, in guarded calls. On
  PostgreSQL each Hub syncs once a second the logs that are written on
  its node (`logs::Syncer` in `openseat-exec`), so that a run's log can
  be followed through another node. Rotation and the Hub's own lines in
  a log are guarded calls.
- The deployer stores, measures and removes an output, puts a bundle in
  place and reads a deployment's log in guarded threads. A line of a
  deployment's log is one guarded call; after a write that was not
  answered the file is left alone for 10 s, so a deployment is held
  once and not at each line.
- The record of a finished environment is opened from the directory
  that holds the environment, in one guarded call.
- The helper puts a space's data in place without the rename that
  refuses to replace, where the file system does not know it
  (`files::place_new`): it opens the target's directory, sees that the
  name is free and renames; a file is placed by a hard link. A target
  that holds something is an error and nothing is removed.
- The helper's protocol is version 5. It adds `probe_shared`, the trial
  as root on the data directory: in a directory of its own under
  `probes/` the helper makes a directory, gives it to a space's user
  and to an id without an account, writes into it again, takes it back,
  and puts a tree and a file in place both ways. On PostgreSQL a Hub
  with a `systemd` backend asks for it before it becomes active and is
  refused with `node.filesystem` (check `root is root`) when it fails;
  `openseat-hub check` asks for it too. An older helper does not know
  it: the trial is then "not tried", a warning that says to upgrade the
  helper together with the Hub. Every older operation is sent in the
  version that has it. The kind `systemd` now gives `helper protocol 5`
  as its version.
- What the review of the first round found (C123):
  1. A node that no member has seen for 60 s, while another member's
     directory answers, ends its start with `node.filesystem`; its row
     stays `joining`. Before, it waited without end.
  2. A Hub that rejoins makes the checks of its data directory again
     and waits for them, asking every 5 s for up to an hour; it is not
     ended for a directory that does not answer.
  3. A guarded call is answered by the guarded threads alone: no thread
     of the runtime waits for it.
  4. The trial of a stuck node is a small write with a sync, to
     `members/<id>.try`, not a read.
  5. An abandoned call's work, its answer and its open files are
     dropped by a guarded thread, outside the pool's lock.
  6. The test that reads the source for a guarded call under a lock
     sees a guard held in the value of an `if let`, `while let`,
     `match` or `for`. The harness reads which node started a run, and
     shows the bound of sixteen threads on a Hub under more requests
     than that.
  7. `fuse.ceph` is no longer taken for a tried file system; an unknown
     FUSE file system gets the warning "not tried"; a member that
     cannot read a joining member's file says so once.
- Tests: the pool's awaited calls and what is dropped where; the trial
  and `place_new` in the helper (as root); `tests/output_stuck.rs`
  (proxy) and `tests/log_stuck.rs` (deployer), each a program of its own
  with a pool that stands still; the syncer; a test that reads the
  source of the converted files and fails on a call on a file outside a
  guarded call, and names what it does not cover. In
  `tests/cluster_storage.rs`: output `503` within 6 s, the balancer
  sends a stuck node no new browser and keeps its own, sixteen guarded
  threads under load and two minutes later, which node started a run,
  a run's line read through another node within 3 s.
- Tests changed because what they stated is no longer true:
  `a_node_on_a_copy_of_the_data_directory_stays_joining_and_is_active_on_the_real_one`
  expected the node to wait without end; it now ends after 60 s with
  its row `joining`. Two assertions of the helper's protocol version
  (`PROTOCOL_VERSION == 4` in `openseat-types`, `helper protocol 4` in
  the `systemd` kind's tests) state 5.
- Not in this round: the trees of builds, runs and instances and the
  unpacking of an upload through the guarded threads (5.2b2); requests
  to a running instance while a directory stands still, and an
  instance's line read through another node, which need a service on a
  chosen node (5.2c); `/serving` (5.2e1); the line on a real NFS mount,
  run by hand.

### Stage 5, piece 5.2d1, round a: the gate of a space's runs, and a run's holder (C124)

The first of two rounds of piece 5.2d1. With one member, and on
SQLite, every answer is the one of before: `tests/jobs.rs` passes
unchanged.

- Migration 22, `0022_run_holder.sql`, on both databases: the column
  `has_deadline` of `runs`, false for every run there is. A take of a
  run writes it; nothing reads it yet (round b does).
- The store decides a request for a run, in one transaction under the
  guard of the space's placement row. New methods, each on both
  databases, with their kinds, conformance cases and pins:
  `request_run` (the answers of `skip`, `queue` and `allow`, and the
  queue's bound), `fire_run` (the same gate for a schedule's firing,
  asked before the firing is written), `take_run` (a waiting run
  becomes `running` and names the member that took it, if the space
  has room and is not held by another member), `move_run`,
  `end_run_as`, `insert_output_as` and `publish_output_as` (written
  only while the run's row names the member that writes).
- A space's row of `space_placement` is deleted with the space.
- The deployer asks the store: `enqueue_run_with` through
  `request_run` or `fire_run`; the scheduler takes a waiting run with
  `take_run`, so `limits.runs_per_space` and `skip` hold across
  members. `limits.concurrent_runs` counts the runs of this process: it
  is a limit of each node.
- The end of a running run, its mail rows, its retry, its output's
  record and the publication are written as the run's holder. A
  member that is no longer the holder writes nothing, logs a warning
  and leaves the output's tree where it is.
- A run's watcher belongs to the member that started it: its work is
  pinned to that member's fence, and after a rejoin in the same
  process the watcher of the earlier member stops and commits nothing
  (C116(8)).
- A start that resumes the runs of its node's earlier rows moves each
  to its new member (`move_run`) before it watches it.
- `wait_run` reads the database for a run that another member watches,
  and `cancel_run` stops the unit only where the run is this
  process's.
- Not in this round (round b): the take-back of a member's runs after
  a rejoin in the same process (`take_back_member` still moves
  nothing, so such a run stays `running` under its earlier member
  until the Hub starts again), the runs of a member that is gone, and
  the sweep for each member.
- Tests: the store's conformance cases of the gate, the take, the
  holder's writes and a held space, and a race of many members, on
  both databases; three races on the placement row on PostgreSQL; the
  deployer's `tests/cluster_runs.rs` (two deployers on one database);
  the Hub's `tests/cluster_runs.rs` (line H1: thirty requests across
  three nodes that run one run each at a time, so that only the
  space's limit keeps them at two), which the `cluster` job runs.

### Stage 5, C125: the janitor's heartbeats by time; one writer for the end of a deployment

- The janitor's own heartbeats are judged by the time they cover
  (C125(1)). The membership counted heartbeats that were each answered
  in time and did not see a gap between them. Two nodes that were
  paused together for longer than `cluster.node_timeout` woke, the
  janitor's next heartbeat was on time, and it could declare the other,
  living node before that node's first heartbeat arrived. Six
  heartbeats also span 25 seconds, not 30. `janitor::OwnBeats` keeps
  when the first and the last heartbeat of an unbroken row were sent
  and how many they are. A heartbeat that was not written, or one sent
  more than two beats (10 s) after the one before, begins the row
  again. The janitor judges when the row spans the node timeout, has
  six heartbeats, and its last one is at most two beats old.
  `janitor::beats_needed` and the membership's count are gone.
- One writer for the end of a deployment (C125(2)). The janitor wrote
  the event and the failed try of each deployment a cleaning failed,
  asked only the log, and knew what it had failed only within one
  pass. The end is now written by `write_end` alone, for a start and
  for the janitor.
  - The event `deployment.failed` or `deployment.succeeded` of such an
    end is stored under an id made from the deployment and the time
    its row was ended (`EventId::of_end`). It is written to the store
    with an answer, not put on the queue of events. The database holds
    it once, whoever writes it and however often, and every node can
    ask whether it is there. This is the fact every node reads.
  - The two parts of an end are asked by themselves: the event of the
    database, the result of the log's file. A writer that finds the
    event stored writes only the log. The failed try of a followed
    commit comes before the event, so that a writer cut between the
    two repeats the try.
  - The janitor asks the rows for what a cleaning failed (the store's
    new `interrupted_deployments_of`) for every ended, cleaned member,
    at each new holder and again after a minute while an end could not
    be written. A janitor killed after its cleaning committed leaves
    nothing unwritten.
  - Where the log is: the janitor writes the log only where the file
    is in its own node's log directory, and makes no file. Without a
    shared data directory it writes the event and the failed try, and
    the node that drove the deployment writes the failed phase and the
    result into its log at its next start, with no second event.
  - It writes the failed phase's line and removes what a cut-off
    resolution left, as the one writer does.
  - Changed for an owner: an end repeated after its event was stored
    has no second event. `written_late` is in the detail of an event
    that could not be stored at the first try. The event stands in the
    list of events at the time the deployment was ended.
- Tests (C125(3)). Unit tests with a clock the test moves: two nodes
  paused together declare nobody until the window is covered again;
  the span, not the count. `tests/janitor.rs`: the end with the log
  and without it, with the other node's next start; a janitor killed
  after its cleaning; an end that could not be written; a pass that
  stops midway; a declaration with a lease that is not held, tried with
  the heartbeat that is in the database; a heartbeat before every pass
  of a test that waits out a short timeout. `tests/retention.rs`: a
  clean-up that loses its lease stops between two parts
  (`Deployer::hold_retention` is for this test only).
  `tests/cluster_members.rs`: the declaration is timed in the database
  from the node's last heartbeat; the deployment that is failed has a
  log without a result, and gets one event and its result; the
  deployment after a rejoin goes through the node that rejoined; the
  bound of the rejoin is 30 s in the test.
- `docs/cluster.md` (C125(4)) says what a command does that needs the
  database alone, that a cleaning fails deployments and not changes,
  that the take-back moves nothing yet, and the rule of the janitor's
  own heartbeats as it is now.
- Left (C125(5)): see `HANDOVER.md`.

### Stage 5, C127: the mark of an end can be relied on; a dropped event leaves the end unwritten

- The recovery's own ends remember a refused result (C127(1)). The
  two paths that end a row themselves did not note a result that the
  log did not take, and the search for owed ends later in the same
  recovery wrote the event a second time.
- The flush says whether an event was dropped (C127(2)).
  `EventSink::flush` answers `true` when every event before it was
  written. The store's writer answers `false` when an event was
  dropped since the flush before: the queue was full, the store
  refused the batch, or the writing task has ended. After `false` the
  result is not written. The log stays on its mark and the next start
  writes the end. The event of the end itself is written to the store
  directly since C125(2); the flush guards the events before it, such
  as `source.follow_failed`.
- The mark is a record that can be relied on (C127(3)).
  `DeployLog::end_begun` writes it, answers whether it is in the file
  and synced, and writes it also into a log at its cap of lines. No
  event is written without it. The failed phase, and the Hub's line of
  a late success, go before the mark, so the mark is the last record
  until the result, and a repeat writes only the result. A repeat's
  result names the phase the first try wrote.
- Tests: each point has one that fails without its fix. A log can be
  told to take some records and then none (`DeployLog::refuse_after`,
  for tests only).

### Stage 4, C161: a path after `://` of any scheme, and after a written line break

- Two forms in which a known directory of the host stayed whole since
  C160 are closed. An address of a scheme other than `unix` and
  `file` that names no host holds an absolute path: in
  `http+unix:///run/x.sock` the path is replaced and the scheme stays.
  A path after a line break, a tab or a carriage return that a program
  wrote out as `\n`, `\t` or `\r` in a quoted message is replaced. An
  address that names a host stays as it was.
- The unit test of the rule on texts has both forms, and two texts
  that stay.
- Left: `~name/`, a path glued to a character of a name, the tail of a
  path after a space, the keys of an error's detail, `file://host/`.

### Stage 5, piece 5.2c1, round a: the places of instances in the store and in the dispatcher (C126)

A space's limits are to hold for a cluster as a whole. This round builds
the store's side and the dispatcher's side. The Hub does not use them
yet: it gives its dispatcher no placement, so a Hub behaves as before.

- Migration `0023_placement.sql` on both databases adds the tables
  `placement_entries` (how many instances of a space, a version and a
  `wanted` number a member has) and `bound_instances` (which member has
  a user's own instance). The number 22 is the migration of piece 5.2d1
  (the column `has_deadline`); the migrations of a database are 17 to
  23, with no gap. `openseat db copy` leaves both tables out, and
  deleting a space removes its rows.
- `PlacementRepo` in the store, on both databases: `claim_place`,
  `release_place`, `shrink_place`, `restamp_place`, `declare_place`,
  `raise_wanted`, `set_own_entries`, and the readings `entries_of`,
  `entries_all`, `below_minimum`, `wanted_of`, `placement_of` and
  `bound_instance`. The rules are in the store (`placement.rs`): a
  claim for demand is refused at the space's maximum, a claim for the
  minimum also when the minimum is met or the member drains, a claim
  for a candidate only at twice the maximum; an idle instance may stop
  only when the minimum still holds without it. On PostgreSQL every
  such write takes the space's placement row first, then entry rows,
  and the member's lock last.
- A member that succeeds an earlier one of the same name takes its
  entries. A member that left and runs nothing, and a member that is
  cleaned, lose theirs.
- `NodeId` is in `openseat-types` (C126(7)); the store uses it from
  there.
- The port `Placement` in `openseat-types`: `claim`, `give_back`,
  `shrink`, `restamp`, `declare`, `compare`.
- The dispatcher with a `Placement` (`Dispatcher::place_with`): it asks
  for a place before it asks a backend to start an instance, and gives
  the place back when the instance has ended. A give-back that fails is
  not tried again; the comparison, which subtracts the give-backs that
  are queued, sets the count right. A refusal starts
  nothing, counts no crash, and holds new starts of the space for 2 s;
  requests are answered as on a node without room. An idle instance is
  stopped only after the placement said yes, one at a time; after a no
  it is not asked again before the idle timeout, or 60 s if that is
  longer. A spec that differs only in its number moves the places and
  restarts nothing. Told that a space is below its minimum
  (`below_minimum`), it waits 500 ms for each instance the node has,
  and up to 500 ms more at random, and then asks. `compare_places`
  tells the placement what runs, and asks again for the place of each
  instance it believes placed and the store has no entry for, oldest
  first, and stops those that are refused, with the event
  `space.over_limit`. An instance adopted at a start gets no place from
  the adoption itself: one of the version the space wants is counted as
  placed at the spec's number, and the comparison finds out whether the
  store agrees; one of an earlier version drains and never has one.
- A call to the placement has 5 s. While it does not answer nothing
  starts, nothing counts as a crash, and open sessions are served.
- With a placement the event `instance.starting` is written when the
  instance has its place, not when the start was decided. A start that
  got no place writes no event.
- `WantedSpec` has the field `wanted`, the space's number the spec was
  built with. It is `0` everywhere in this round.
- Tests: the store's conformance cases of placement on both databases;
  on PostgreSQL the order of locks of every placement write, sixteen
  claims at once with and without the lock, the member's check at
  commit, and three pairs of writes that must not deadlock; the copy
  in both directions; the dispatcher against a placement held in
  memory (`tests/placement.rs`), with fifty requests at two nodes that
  never pass a maximum of four.
- Tests changed because what they stated is no longer true: the tests
  that list the migrations of a database (store conformance on both
  databases, and the Hub's lists of what an upgrade undoes) state the
  list with 22 and 23 after 21.
- Not in this round: the Hub's use of all this (its `placement.rs`, the
  look every few seconds, the comparison at a join and a rejoin), the
  number raised by the writes that change a spec, `docs/cluster.md`,
  the harness file `cluster_limits.rs` (round b); a user's own instance
  on one node only (5.2c2).

### Stage 5, piece 5.2c1, round b: the Hub asks for places (C126, C131)

On a database of a cluster (PostgreSQL) the Hub now gives its dispatcher
a `Placement` over the store, for the member the process is; on SQLite it
gives none and the dispatcher decides alone, as before.

- `openseat-hub/src/placement.rs`: the port over the store; a look every
  5 s at the spaces below their minimum, which makes a node that has no
  spec of such a space, or one built from another number, get the spec
  from the deployer; a comparison of the node's places with what it runs
  every 60 s, after the adoption at a start, and after a rejoin has taken
  back what the earlier member ran. A spec is built with the space's
  `wanted` number, read from the store (the row is made if there is none).
- The wait before a start for the minimum is seeded with the node's id as
  well as the clock, so that two nodes started in the same millisecond
  draw different waits.
- C131(1): an idle instance takes work while the question about scaling
  it down is open; if it took work and the answer was yes, its place is
  claimed again for demand, and it is stopped only if that is refused.
- C131(2): a give-back that is queued counts as given up until the store
  has answered, so a comparison in between does not subtract the place
  twice.
- C131(3), (4): a space told that it is short and cannot act waits for
  its back-off; the wait for the minimum counts the instances of the
  space, with a cap of 10 s.
- The store: a handle that writes as a member writes that member's places
  only (a claim, release, scaling down or restamp that names another node
  is `Invalid`). The dispatcher claims no place for an instance that has
  no specification: it is stopped with the others that have none.
- Tests: the first assertion of "no placement, no place asked" is made on
  the Hub's own places; the strict order of the migrations (17 to the
  schema's version, each the last plus one) is asserted again on both
  databases; the upgrade script checks that migrations 21, 22 and 23 are
  back and that the schema has the release's own version; the port is
  shown over PostgreSQL (`tests/placement_port.rs`).
- Left to the next rounds: the number raised by the writes that change a
  spec and a place stamped anew with a check of the limit (5.2c2); the
  binding of a user's own instance counted per claim (5.2c2); the minimum
  that two nodes with different settings write in turn until 5.2c2 makes
  one write it.

### Stage 5: what the review of round 5.2b1b found (C128)

- A call on the data directory that its caller gave up, as a cancelled
  download does, no longer counts as a directory that did not answer.
  Before, on SQLite, thirty quiet seconds after one cancelled download
  made the node say it could not work, until some request touched the
  directory. Only a call that is still in its thread at its limit
  counts. On SQLite the state of the directory never stops the node's
  work (`Membership::can_work` asks `Shared::stops_work`).
- Long work on the directory (removing or measuring a tree, reading a
  whole file) has at most eight of the sixteen guarded threads, so the
  small calls always find a thread. No long work is begun while a call
  has waited longer than the limit of one call, and the threads in
  long work then count for the rule that a call fails at once
  (`Guarded::start_long`, `Tuning::long`).
- The deployment log:
  1. Lines go to a queue, and one writer for each log puts them in the
     file in guarded calls that it awaits. A line no longer waits on
     the directory in a thread of the runtime. Followers get an event
     after it was written or given up, in the order of the ids.
  2. While a write of a log was given up and has not returned, nothing
     else is written to that log, so a late write cannot land after a
     later line or after the result. This replaces the pause of 10 s.
  3. `DeployLog::result` is now awaited and is always tried. It waits
     for a write that was given up, at most the limit of one call; a
     result that still cannot be begun is not written, and the next
     start writes the end.
  4. Reading the end of a log has a fourth answer, "not read"
     (`LogEnd::NotRead`), for a directory that did not answer or a
     file that could not be opened. No end is written on that answer
     by `write_end`, the one writer of such ends, which the janitor
     calls too.
  5. `DeployLog::end_begun`, the mark of an end (C127(3)), is awaited.
     The log's one writer writes the mark alone and syncs the file, as
     it does for the result, and the answer says whether both were
     done. The mark is written at the cap of lines and also while the
     queue is full. The test seam `DeployLog::refuse_after` counts
     the records as they are given, and the writer leaves a refused
     record out of the file.
  6. A line that comes while more than 8 MiB of lines wait to be
     written is left out, and the log says how many were.
  7. `DeployLogs::close` waits for nothing. A writer that still has
     events to write is forgotten once they are written, and a log
     that is opened again meanwhile waits for them first.
  8. For tasks: `DeployLogs::tail_of`, `result_of`, `lacks_result`,
     `is_here` and `Deployer::error_of`. The forms that wait in the caller's thread
     stay for code that is not a task.
- No call on the directory from these places holds a thread of the
  runtime any more: the heal of an environment and the record that
  `prepare` reads (executor), the runtime directory that the `process`
  kind makes at a start, and the export of instance logs, whose thread
  now looks at each file through a guard that the Hub gives
  (`LogTail::start_guarded`) and begins no look while one has not
  returned.
- The trial as root: a helper that answers that it is busy is asked
  again, five times at most, 2 s apart. Only a step of the trial that
  failed refuses the node. A helper that stays busy, or a fault of the
  helper itself, is a warning that the trial was not made.
- The look for logs written lately reads at most 4096 names in one
  look and goes on in the next; no look is begun while the one before
  has not returned. A Hub syncs its open logs only where a Hub on
  another node can read them: another member exists, or the data
  directory is on a network file system. It says in its log when that
  changes.
- `openseat_types::shared` is built on unix only. It uses what only
  unix gives, and the CLI, which is also built for Windows, uses
  nothing of it.
- Tests: the pool's dropped answers and long work; `tests/log_stuck.rs`
  (deployer) with a result after an unanswered write, a result that
  cannot be begun, an end that is not answered, and a runtime of one
  thread that keeps its turns; an end that is not written while the end
  of the log cannot be read; the tail reader with a guard that stands
  still; the helper's busy answer; the bounded look. The test that
  reads the source for files touched outside a guarded call now sees a
  file opened with options and the looks that a path makes itself
  (`.exists()`, `.is_dir()`, `.is_file()`, `.symlink_metadata()`,
  `.metadata()`).
- Tests changed because what they stated is no longer true:
  `an_answer_that_is_dropped_gives_the_call_up_and_all_stuck_refuses_at_once`
  (the pool) is now two tests, since a dropped answer alone is not a
  stuck thread. `a_log_whose_directory_stands_still_holds_a_deployment_once_and_readers_not_at_all`
  is now `..._holds_no_line_and_readers_for_one_limit`: no line waits,
  and the one write that was in its thread lands when the directory
  answers. The test of a run's line read through another node says in
  its title and text that it runs on a local directory, where the file
  system carries the line, and asserts that the writer says it syncs.
- Not in this round: what C128(8) names; the other direct file calls
  of the executor, which belong to the trees of 5.2b2.

### Stage 5, C140: what the review of the C135 and C137 fixes found

- A note that an earlier version left beside its log (`<id>.owed`) is
  read when the end of that deployment is written, if there is no note in
  the runtime directory. It is removed with the end it gave, and with its
  log. A file there that is not a note is logged and left. No listing of
  the directory of the logs is made for it.
- A listing of the notes in the runtime directory that fails is now
  logged. Before, it was answered as an empty list.
- A note lost with a reboot loses only the message and the phase the task
  noted. The next start writes the result from the stored record. The
  Hub's log line says so (it said "after the database was out of reach").
- With a shared data directory, only the node whose task wrote a note can
  read it (`docs/cluster.md`).
- The two tests that shorten the wait between rereads take turns.

### Dashboard, piece D1: the front page lists your spaces

- The Hub's front page (`/` on the Hub's host) now lists the spaces you may
  open. It has search by name or title, filters for type and owner, four
  sorts, and fifty spaces to a page. Everything is in the address, so a
  result can be linked. The page has no script. Each space is a link to its
  primary address, in the same tab, with no referrer. A signed-out visitor
  goes to the sign-in page and comes back to the same list. A Hub with a
  testing-only backend shows its usual warning here too. The page still
  says "You are signed in as ..." and has the sign-out button.
- `GET /api/v1/spaces` takes `sort`: `name` (the default), `-name`,
  `updated` and `-updated`. Paging holds for each. The `next` of a sort by
  time holds the time and the name together, so spaces that changed at the
  same moment keep one order. `after` now means "after this place in the
  order", so a page after a deleted or changed space goes on, where the
  list before refused it. A value of `after` that does not fit the sort is
  refused with `request.invalid`. Because the query refuses fields it does
  not know, an older Hub refuses `sort`.
- Each row of the list has `my_role`: the caller's role in the space
  (`viewer`, `collaborator` or `owner`), left out when only the space's
  visibility lets the caller open it. The name is not `role`, which is the
  filter.
- A change of what `role=collaborator` returns: the filter now also applies
  to the caller's own spaces. Before, an owner got every space they own
  under `role=collaborator`. Now an owner whose server role is `viewer` no
  longer gets their own spaces there, because a viewer may not deploy. This
  holds for the Connect-compatible lookups, which use the same list.
- The API's list and the page are made by one function. It reads the rules
  of access with one query for the caller and their groups, where it read
  them space by space. With 4,000 spaces, a page of fifty took 643 ms and
  now takes 250 ms; all 15 pages of 200 took 11.4 s and now take 4.1 s.
  How it was measured is in [docs/performance.md](./docs/performance.md#the-list-of-spaces).
- A test goes over every route of the Hub's host, signed in and signed
  out, and checks that each answer is marked (`nosniff`, no framing, a
  policy, no caching and the cross-origin headers). All are. Three kinds of
  answer are marked less on purpose: the health addresses, the `421` for a
  host the Hub does not serve, and `/s/<space>/` in the `same-origin` mode.
  The reason for each is in [docs/spaces-list.md](./docs/spaces-list.md).
  The test also found seven routes that the Hub mounts and the list
  `ROUTES` of the types crate did not hold: `DELETE
  /spaces/{name}/source/follow` and the six routes of the Hub socket's
  attachments. They are now in `ROUTES`, which holds 99 routes. The `421`
  answer now carries `nosniff` and `no-store`, as the health answers do.
  A second test makes a real space with a bundle and a deployment and
  checks the marks of the answers that carry a publisher's bytes: the
  deployment's log, the space's logs and outputs, and a file of the bundle.
- New document: [docs/spaces-list.md](./docs/spaces-list.md).
- Not in this change: a link to the dashboard (there is none yet), the
  account pages, and a `--sort` option of the `openseat` command.

### Dashboard, piece D3a1: the dashboard's address, its policy and the second guard

- New `[dashboard]` table: `enabled` (default `false`) and `host`. With the
  dashboard off nothing is served and no cross-origin header is sent; a table
  with `enabled = false` is still checked for form. The second guard below
  holds whether the dashboard is on or off. With it on, the Hub serves a placeholder page on
  `dashboard.host`, with its files embedded in the binary under hashed names
  kept for a year. The page carries the policy of decision DB-21, never
  framed, with no referrer and no caching; violations that browsers report
  to `/csp-report` are counted by rule and blocked origin, in memory and
  bounded. The real dashboard is a later piece.
- The Hub refuses to start, and `check` reports, a `dashboard.host` that is
  the Hub's host, the content host or domain or a name under it, an address
  of a space, or any host in `same-origin` mode. It warns of a name under
  the Hub's host. The API refuses to attach the dashboard's host to a space.
  `check` has a `dashboard:` line and warns when the Hub's certificate does
  not name the host.
- With the dashboard on, the API (`/api/...`) allows calls from the
  dashboard's origin alone: `Access-Control-Allow-Origin` is that origin,
  never `*`, with no `Access-Control-Allow-Credentials`; a preflight from any
  other origin is refused. With it off, no `Access-Control-*` header is sent.
- The origin rule for changes on the Hub's pages has a second guard: a
  request that carries `Sec-Fetch-Site` with any value but `same-origin` is
  refused, besides one whose `Origin` is not the Hub's. A request without the
  header is judged by `Origin` alone. Calls with a token and no cookie, and
  SAML's response address, stay exempt. A `GET` of the Hub's pages creates
  only protocol state (a sign-in flow, a one-time code, a pending
  connection) and changes no setting, password, token or grant.
- New test program `dashboard_serving`. The configuration example gains the
  table. Not in this change: the dashboard's code, its token and sign-in
  (D3a2), and the count's display to administrators.

### Dashboard, piece D3a2: the dashboard's token

- New token form `dashboard` (values begin with `osd_`). The dashboard
  gets one by the exchange of a space's content session: it keeps a secret,
  sends the browser to `GET /auth/dashboard?challenge=<digest>&state=...`,
  and the Hub, for a signed-in browser, redirects to the dashboard's address
  with a one-time code in the fragment (a minute, one use). The dashboard
  gives `POST /api/v1/auth/dashboard-token` the code and the secret. With
  the dashboard off the page answers 404.
- The token lives ten minutes and never past its sign-in session, and is
  bound to it: sign-out, "sign out the others", the end of the session, a
  changed password and a disabled account end it. `POST
  /api/v1/auth/dashboard-token/renew` gives a successor, which replaces it,
  without counting as activity of the session. A replaced token that is used
  again ends every dashboard token of its session and records the event
  `dashboard.token_reused`.
- What the token may do is one table of the API
  (`api/dashboard_table.rs`): every read the person's role allows; an
  administrator's reads only after a sign-in by proof within fifteen
  minutes (`403 auth.fresh_signin_required`); starting and cancelling runs,
  cancelling deployments, pausing and resuming schedules; everything else
  `403 auth.review_required`. A route with no row is refused, and a test
  fails until it has one. The token makes no token, changes no password and
  is accepted by no API extension.
- New error codes `auth.review_required` and `auth.fresh_signin_required`.
  `ROUTES` now holds 101 routes. The exchange's `POST` is exempt from the
  origin rule, like the SAML response address.
- Migration 24 (the next free number at merge time), tables
  `dashboard_codes` and `dashboard_tokens`; `db copy` carries them. New
  document [docs/dashboard-token.md](./docs/dashboard-token.md). Not in this
  change: reviews and their page (D3a3), the dashboard's pages (D3b).

### Dashboard, piece D2a: the password and tokens pages

- Two pages of the Hub, beside `/auth/account`, with no script:
  `/auth/account/password` changes the password and has "Sign out
  everywhere else"; `/auth/account/tokens` lists your own tokens with
  their last use, makes one (label, scopes `read`, `deploy`, `run` and,
  for administrators, `admin`, an optional space, an expiry) and revokes
  one. The value of a new token is shown once. The account page links to
  both and no longer says that passwords and tokens are for the command
  line only. New document: [docs/account-pages.md](./docs/account-pages.md).
- A fresh proof, at most five minutes old, is needed to make a token (for
  every scope) and to change the password (DB-17): the password typed
  again on the page; the host password for a `pam` account; or a sign-in
  again at the provider. The page for Posit Connect's tokens uses the same
  proof in place of its 15-minute window, so there is one mechanism.
  `Auth::create_token`, which the API calls, refuses a caller that is a
  browser session unless its sign-in is at most five minutes old. The
  Hub's API takes no cookie today, so no cookie can reach that rule
  through a route; a caller that is a token is not asked.
- One rule for providers (DB-24): the new key `fresh_sign_in` of
  `[[auth.providers]]` (`oidc` and `saml` only, off by default) says that a
  provider may be asked to sign a person in again, for `--fresh`,
  `--admin`, the Connect page and the account pages. Every linked provider
  is looked at, not the first only. An account that cannot give the proof
  is told so, with the command line's commands, and is never sent round in
  a circle (DB-18). **Upgrade note:** `--fresh`, `--admin` and the Connect
  page used to trust any linked provider; now only one that is set. See
  [docs/upgrade.md](./docs/upgrade.md).
- `openseat login` without `--admin` or `--fresh` asks for the password
  again, or accepts a browser session at most five minutes old; an older
  one gets a page to sign out and in again, with the code kept (DB-23).
- An account that `auth.local = "admin_only"` gives no password is not
  shown a password form, and no failed sign-in is counted for it. A forced
  sign-in at an `oidc` provider that returns another account ends with a
  page and proves nothing. The page that shows a new token is sent with
  `Cache-Control: no-store`. A failed list of tokens before a revoke gives
  an error page. A `user_code` in the address of the page for codes is
  ignored; a code kept through sign-out and sign-in travels in a short
  cookie that the approval page sets. `FreshProof` is taken by value.
- Changing the password keeps the session it is made in, ends the other
  sessions and revokes every API token, as the API's change of the password
  did; the page now says so. No migration.
- One test of the library, `an_expired_token_is_refused_as_expired`, takes a
  new session after the hour it waits, since a session an hour old no
  longer makes a token. Older tests that relied on any linked provider
  being trusted now set `fresh_sign_in = true` on it, with their
  assertions kept; tests of the Connect page and of device approval now
  type the password or sign in again where the rules ask for it. The tests are in `tests/dashboard_account.rs`,
  `tests/sign_in.rs` and the unit tests of `openseat-auth`; the new routes
  are in the list of `tests/hub_marking.rs`.
- Not in this change: the second guard of DB-22 (`Sec-Fetch-Site`), the
  page of sessions (D2b), and a browser test of the forms.

### Stage 5, C137: what the review of the C134 fixes found

- An end that stays owed after an unreadable row (C134(1)) is written for
  every terminal state, not only for a success and an interruption: a row
  that failed with its own error or was cancelled gets its event
  (`deployment.failed` or `deployment.cancelled`, with `written_late`) and
  the result in its log from what the row says (C137(1)). The row keeps
  the code of the error, not its message, so the late result says that.
- A start that makes the log file and finds it gone again at the lock
  looks again, as for a file that was there (C137(2)).
- The end that cannot be written because the log went away twice is
  noted as unended, as the other ends that were not written whole
  (C137(3)). The unknown outcome has a test; the wait between rereads can
  be shortened for tests (`set_end_reread_wait`).

### Stage 5, C135: what the review of the C132 fixes found

- A project file is read, on a request and in the plan, to at most 1 MiB
  (1 048 576 bytes). A longer file fails the plan with the code
  `plan.invalid_project_file`, and the text names the file and the limit
  and no path (C135(5)). Before the C132 fixes a project file had no limit.
- The note of a result the log did not take is kept in the node's runtime
  directory, not in the directory of the logs (C135(1)); one that cannot
  be read as a note is removed and the end is written as for none
  (C135(2)); the failed phase and the mark are written with its result
  (C135(3)); it is removed with its log, and a failed write leaves no
  temporary file (C135(4)). The runtime directory does not outlive a
  reboot of the host.
- The tests of the executor's guarded calls make the calls stand still,
  instead of reading the source: `tests/env_stuck.rs` (C135(6)).

### Stage 5, C132: a result the log did not take, and the remaining file calls

- A result the log did not take is written at the next start, for every
  way a deployment ends (C132(1)). The task notes that end beside the
  log (`<id>.owed`) when `result` answers that the file did not take it.
  The writer of owed ends adds that result and no event. A deployment
  that was cut off before its task stored the end is unchanged: the
  next start still writes the phase, the mark and the event.
- The file calls that were still made on a request's thread or in the
  plan of a deployment go through guarded calls (C132(2)). In the
  deployer: whether the bundle's directory is there, and the read of
  the project file, in `create_deployment_full`; the read of the
  project file and the look for a parameter file, in `plan`. In the
  executor: the rename that sets an environment aside to remove it,
  and the listing of environments to put right. The executor's other
  direct file calls stay, and belong to the trees of piece 5.2b2: scratch
  files, `spawn`, run directories, and the listing in `write_owed_ends`.

### Stage 5, C134: what the review of the C130 round found

- A worker whose end lost a conflict, and whose read of the row then
  fails, publishes no end of its own (C134(1)). The read is made again,
  as the write was. A row that stays unreadable is an unknown outcome:
  the worker writes no event and no result, and the end stays owed. The
  case where the worker's own commit landed and only the answer was lost
  is kept: the row read again has the worker's own end.
- A log that goes away between the look at it and the lock on it is not
  appended to without the lock (C134(2)). The look is made again, once,
  and the file that receives the end is the file that is locked.
- A test of a late success whose mark lands and whose event insert fails
  (C134(3)), and the comment on recovery names the event before the
  failed try, as the code does (C134(4)).

### Stage 5, piece 5.2b3: nodes must be alike where it matters

- A member records a fingerprint of each item that must be equal between
  nodes (`crates/openseat-hub/src/likeness.rs`): the signing key and the
  key that seals new secrets, the platform, the data directory's path,
  the content mode and domain and `server.hub_host`,
  `cluster.node_timeout` and `cluster.run_grace`, each backend's name,
  kind and id range, and the kind of the shared file system with its NFS
  major version. A key is hashed with a fixed label
  (`Keys::likeness`); no fingerprint shows a value.
- A joining node is compared with the active member that has been one
  longest, before its shared-directory checks, and again at a rejoin. A
  difference in an item that must be equal keeps it `joining` and ends
  the start, or the rejoin, with `node.mismatch` naming the items. The
  first node has nothing to compare with. A member of an earlier
  release, which recorded none, is not compared.
- The interpreters, the tools and the mount's options are recorded and
  only shown. `GET /api/v1/admin/nodes` lists each node's `differences`
  (`item`, `enforced`), and `openseat admin nodes` prints a line for
  each.
- Not in this piece: `cluster.balancer_cookie` (it comes with the
  setting, in 5.2c3) and the ids of container images, which need a
  question to the backend.
- The key that seals new secrets is compared by its newest id and its
  value, on purpose: `rotate-keys` runs only while every member is
  ended and the keys directory is shared, so a node with another newest
  key missed a rotation or reads another directory.

### Stage 5, C130: what the review of the C125 and C127 rounds found

- The janitor's own heartbeats are timed by the database (C130(1)).
  The row of heartbeats (`OwnBeats`) was timed by the node's clock that
  counts through a suspension. A guest that its hypervisor pauses has a
  clock that stands still, so two guests paused together woke with a
  row that still covered the timeout. Each accepted heartbeat now counts
  at the database's time, which its answer carries
  (`Beaten::Is(_, now)`), and the janitor asks
  `MemberView::beats_on_time(database_now)` with the database's time
  that its pass read. A row that spanned the node timeout and begins
  again is logged at `info` (`OwnBeats::answered`).
- The event of an end sorts where it is written (C130(2)). Its id is of
  the time it is written. The key that keeps it single is the
  deployment and the event's kind: `EventRepo::insert_end_event` stores
  the event unless an event of that kind of the deployment's space
  names the deployment in its detail, and answers whether it stored
  it; `EventRepo::end_event_stored` asks the same. On PostgreSQL the
  deployment's row is locked first (kind O), so of two writers at once
  the second sees the first's event. No migration: the key is read from
  what the tables hold. An event of that kind that an ordinary writer
  or an earlier build stored counts as well. `EventId::of_end` and `EventId::next`
  are removed.
- One writer for the log and the failed try as well (C130(3)).
  `Deployer::write_end` and the two paths that end a row themselves go
  through one function, which reads a log's end and appends to it under
  an exclusive `flock` on the file (`DeployLogs::lock_end`), and reads
  the end again once it holds the lock. A writer that does not get the
  lock within five seconds writes nothing now. The failed try of a
  followed commit is recorded by the writer whose event the store took,
  after the event; a writer cut between the two loses the try. A task
  that drove a deployment and finds it ended by another member writes
  no event and no result of its own; the one writer adds the log's
  result.
- An event dropped that is not the end's does not hold the end back
  (C130(4)): the flush's answer is logged. The copy of the end's event
  goes to the sink by `EventSink::record_stored`, which the store's
  queue ignores, so a full queue counts no drop for it.
- A failed phase is not written a second time (C130(5)): the writer of
  an end skips the phase when the log's last phase record says already
  that it failed.
- Tests (C130(6)): each point has one that fails without its fix. The
  upper bound of the declaration in `tests/cluster_members.rs` is
  ninety seconds. A late success with a refused mark, and with a
  refused result.
- Changed tests: the test of C127(2) said that a dropped event leaves
  the end on its mark; it now says that the end is written.
- Left (C130(7)): no end by the janitor for a deployment the cleaning
  recorded as succeeded late; no index on the deployments' node; two
  flushes at the same moment. Also left: see `HANDOVER.md`.
### Stage 5, piece 5.2d1, round b: a node takes its runs back, and the runs of a node that stays away are lost (C124, C129)

The second round of piece 5.2d1. It first answers the review of round
a (C129): a one-node PostgreSQL Hub that was declared gone and joined
again in its process left its runs `running` for ever.

- **A Hub that rejoins takes its runs back** (C129(1)).
  `take_back_member` is real: each run that is going and names the
  earlier member is moved to the new member, on that condition, and a
  new task watches it as a run found going at a start; it ends with its
  end, mail, retry, output record and publication. A run that cannot
  be moved (its row is over, or names another member) is stopped at
  once and what is left of it is removed; its row is not written. The
  task of the earlier member returns from the end it was writing once
  the process is another member, instead of asking a handle that is
  refused for ever.
- **The store** (C129(2) to (4)): `move_run` moves no run from a member
  that is `joining` or `active`; `take_run` answers `Yes` again for a
  take that was already made by the same member with the same unit, so
  a take whose answer was lost is carried; `update_run_as` changes a
  running run on the condition that its row names the writer, and the
  run's task uses it for a run that waits again and for a new unit.
  `resume_runs` reads the runs before the members.
- **At a start** the runs of earlier rows of the node are taken back
  before the runs are resumed and before the scheduler starts
  (C124(7)); a rejoin takes back those rows too.
- **A refused rejoin** (C92, C116(8), C124(8)): a Hub whose join is
  refused stops every run it carries, removes what is left and writes
  no row. A Hub refused after it had its new member row leaves the runs
  it took back.
- **The janitor loses runs** (C95, C118(6)). A third step of each pass,
  after the cleaning: once the wait of §4 is over for an ended member
  on both clocks, each run that still names it and is `running` is
  ended `lost` (`run.lost`), under the janitor's lease and on the
  condition that the row still names that member. The event `run.lost`
  has `"detail": "may_still_run"` and `node`. No retry is stored,
  whatever `retries` says; the mail of a failed run is written with the
  end. The end is the store's `end_run_as` with the ended member as the
  holder: no new store method was needed, so the plan's `lose_runs_of`
  is not built.
- **Waiting runs of an ended member** (C124(5)): a member leaves as
  `stopped`, and its ended row is removed, although a waiting run still
  names it; a command names only the runs a stopped member left going.
  Any node starts such a run. The waiting run of a deployment or
  rollback whose member is ended and cleaned is ended `cancelled` by
  the janitor: no other node has its version.
- **Each member sweeps and binds what is its own.** Among several
  members `sweep_runs` leaves the directory of a finished run to the
  member its row names; once that member is ended, the node of its name
  removes it with the unit, and any other node removes the directory
  alone. A directory that no row names stays unless the helper's file
  says its unit was started. With one member nothing changes. At a
  start the Hub socket of a run of another living member is not bound.
- **The late output** (C124(4)): a test shows that the tree whose
  record was refused is kept while its run is not over and removed by
  the sweep of the space's outputs afterwards.
- Changed statements of tests: the store's conformance case of leaving
  (a waiting run no longer keeps a member from leaving as `stopped`;
  a running run does), the PostgreSQL test of a command and a member
  that left (the waiting run is not named as left running), and the
  deployer's test of a run that names another member (a living member
  keeps its run; the member is ended before the move).
- Tests: the store's conformance cases (`a_living_member_s_run_is_not_moved`,
  `a_run_is_changed_by_its_holder_only`, the take answered again, the
  waiting run of an ended member) on both databases; the deployer's
  `tests/mail.rs` (a rejoin in the process ends both runs with mail,
  retry, output and publication; the janitor's loss after both waits
  and not before, with no retry, the mail, a run taken back left alone,
  a waiting run left alone, a stranded deployment run ended, the row
  removable) and `tests/cluster_runs.rs` (the earlier task stops
  asking, a lost answer of a take, a refused rejoin, the per-member
  sweep, the swept tree); the Hub's `tests/e2e_postgres.rs` (a run
  under way at a rejoin of a one-member Hub ends with its output); and
  the Hub's `tests/cluster_runs.rs`, lines H2 to H5, which the
  `cluster` job runs: a node cut off for 60 s takes its run back and
  the run ends `succeeded` once, also when it goes on beyond the wait
  (H3); a run of a node frozen beyond the wait is `lost` with
  `may_still_run`, is not started again, and the woken node stops it
  before it is `active` and changes nothing of its record (H2, H4); a
  Hub killed alone and started again after it was declared gone takes
  its run back (H5). These three tests take 2 to 5 minutes each.
- Four tests that go back to the schema of the release before
  (`e2e_postgres.rs`, twice through one helper; `members.rs`;
  `upgrade_safeguards.rs`; the unit test of a restored database in
  `database.rs`) undid migration 21 and not round a's migration 22, and
  failed on it. Each now undoes 22 first. A later migration needs the
  same line in each.
- Not as the plan's lines say: H5's run ends `lost` in the harness,
  whose nodes use the `process` backend, where a run's result is
  written by the Hub that started it; on `systemd` the unit's result is
  read. H4's "its retry starts on another node" waits for the deadline
  of piece 5.2d2: until then a run that may still be going is never
  started again by itself. H2's late output is followed in the
  deployer's tests, as the harness's job stores none. H6 is a comment
  that says what is true now; the case of a schedule whose holder left
  a run going was not added.

### Stage 5, piece 5.2b3, the fix round: what the review of the piece found (C136)

The round answers decision C136 of the specification (the review
`review-52b3.md`) and message 0021 of the board.

- **The test of the likeness is built and run** (C136(1)): the job
  `cluster` builds `tests/cluster_likeness.rs` and runs it, and
  `cargo xtask check-cluster-tests` fails when a test program of the
  cluster is in no job of the workflow.
- **A node is compared with the members that record fingerprints**
  (C136(2)): the reference is the active member that has been one
  longest among those that record fingerprints. A member of a release
  before the piece recorded none: it is not compared, and the log and
  `admin nodes` say so.
- **`openseat check` shows the likeness** (C136(3)): which node's
  values are the cluster's, what each other member differs in, and
  what this host's own configuration differs in. It reads the keys of
  this host and makes none.
- **Three shown items** (C136(4)): the images of the backends that run
  content in images, whether each backend can set a deadline for a
  run, and a fingerprint of the rest of the configuration.
- **The join comes first again** (message 0021): the keys for the
  fingerprint are read after the join, so a start whose keys cannot be
  read joins, ends what the earlier member left, and is refused by the
  start itself. The new store method `record_member_fingerprints`
  writes the fingerprints into the member's row after the join; a node
  whose keys cannot be read records nothing and says so.
- **Low points of the review in the files of the round** (C136(6)):
  `admin nodes` says "stays joining" only of a node that is joining;
  `server.hub_host` is no longer enforced, since section 6 does not
  name it, and is part of the shown configuration; the comment of
  `NodeDifference.item` names `shown.interpreters`; the kind of the
  file system has a fixed text in the fingerprints; `docs/cluster.md`
  says that two nodes that join while no member is active are both
  first. The key that seals secrets is still compared by its newest id
  (C136(7)).
- Tests: the unit tests of `xtask`, of the reference, of `admin
  nodes`, of the shown items, of `check` and of the store's new
  method (a conformance case); `tests/cluster_members.rs` on
  PostgreSQL: a node that differs in an enforced item stays `joining`,
  and a node with an extra R version joins.

### Stage 5, piece 5.2b3, the second fix round: what the review of the first fix round found (C142)

The round answers decision C142 of the specification (the review
`review-52b3-fix.md`) and messages 0034, 0036 and 0039 of the board.

- **A node records its fingerprints through its own handle** (C142(1)):
  on PostgreSQL the handle the store was opened with writes nothing but
  a join once a member is held, so the write was refused and no node
  recorded its fingerprints. `recorded_fingerprints` takes the member's
  hold, and the store's guard-first test calls the method.
- **A write that the store does not take refuses the start** (C142(2)):
  it is asked again each second for as long as a join waits for a
  database that does not answer (five seconds), and then the start is
  refused with `storage.database_unavailable` and the cause. A node
  whose keys cannot be read still records nothing and says so. The
  member's row is ended again before the refusal, as far as the store
  answers.
- **The fingerprint of a value that is not a key is keyed** (C142(3)):
  a keyed hash (HMAC-SHA256) of the item's name and the value under the
  key that seals new secrets (`Keys::likeness_of`), so that a secret
  written inline in the configuration cannot be guessed from the
  members' rows. Two nodes with other keys now differ in every item
  that must be equal; before, they differed in the keys alone.
- **Low points of the review** (C142(4)): the comments of `check` say
  that it is `check` that makes no keys, while a Hub that starts makes
  them where they are absent; `docs/cluster.md` says that the reference
  changes when it ends.
- Tests: unit tests of the keyed fingerprint, of the retry and the
  refusal, and of the likeness with other keys.

### Stage 5, the order of a joining node's checks (C146)

- A joining node runs the checks of its data directory (mount options,
  the member's file, the sockets and the rest of `docs/cluster.md`'s
  table) first, and the likeness of the nodes after them, at a join and
  at a rejoin. A node whose own mount is wrong, or which is on another
  directory than the cluster's, is told that first.
- The stand-in layer for tests (preview builds only) has the word
  `data_dir_as=PATH`: the path from which the fingerprint of `data_dir`
  is made. `tests/cluster_storage.rs` uses it for a copy of the data
  directory, and gives the first node of the attribute-times test the
  same kind of file system as the second.

### Stage 5, piece 5.2c2: changes, what the nodes publish, and a user's own instance (C126, C131, C143)

With round b of 5.2c1 a node asks the database for places. This piece
makes a change of a space reach every node that has instances of it,
lets the nodes tell each other what they run, and keeps a user's own
instance on one node.

- **The store.** Every write that changes what an instance's
  specification is built from raises the space's `wanted` number in its
  own transaction, and writes the space's minimum when the space's own
  settings set one: a version made active, a change of settings, a
  secret set or removed, an attachment or an integration changed, a
  backend assigned, the primary address. A conformance case for each of
  these fails when the number stays. `make_place` makes a row that is
  absent and leaves one that is there as it is, whatever its minimum:
  the deployer reads the number through it and writes no minimum
  (C143, L3). `unbind_user` deletes the row of a user's own instance
  when it names the node, and changes no entry.
- **The deployer.** `converge` replaces `respec`. It builds the
  specification again when the node can start the space's active
  version. A node that lacks what the version needs keeps the instances
  it runs, records the event `node.version_unavailable` once for the
  version, and publishes the version among those it cannot start.
  `converge_once` reads the numbers of the spaces the node has
  instances of in one statement, every `cluster.poll_interval`, and
  converges those that moved; `start_converging` starts that task.
- **The dispatcher.** A start for a user claims its place with that
  user. `Claimed::UserElsewhere` tells that user's waiters with
  `node.session_elsewhere`, starts nothing, and leaves every other user
  alone; in the comparison it is a refusal, and the instance is stopped
  with `space.over_limit`. The row of a user goes when the instance has
  stopped or did not start without its place being given back with the
  user, and only when no other instance of that user is alive on the
  node; a deletion that got no answer is asked for again after 10
  seconds, unless the user has an instance on the node again. A place
  asked for again after a scaling down that was answered is
  `Place::Asked` until the answer comes, so the comparison asks for no
  second place (C143, L4). A claim refused as stale is no refusal for
  want of room: the instance keeps running without a place, and the
  next comparison asks again (C143, L5). An instance stopped for want
  of a specification is not named by `space.over_limit` (C143, L6), and
  the comparison's second block records one event for each version it
  stops instances of (C143, L7).
- **What a node publishes.** `Published` has `spaces`, `can_start` and
  `unavailable`. With every heartbeat a node publishes, for each space
  it has instances of, the instances counted per version and the free
  slots of its ready instances; whether it can still start an instance
  within its host limits; and the versions it cannot start. A published
  value is at most 256 KB: a node with more to say leaves its spaces
  out. Readers ignore a value older than three heartbeats and a member
  that is not `active`.
- **The Hub.** `spare_once` adds the free slots the nodes publish for
  each space the node has instances of; where they sum to less than the
  space's `spare_slots`, the node may add an instance, as for a request
  that waits. The answer of the space in the API has `nodes`, and the
  space's page a section "On the nodes", with what each node publishes
  of the space. `Publisher` adds to a published value before each
  heartbeat, from memory only. `openseat admin nodes` shows, per node,
  the number of instances it published (C126(8)).
- **Tests.** The store's conformance cases of placement on both
  databases: a row made and left alone, a raise that writes the
  minimum, one case for each write that raises the number, and in
  `a_user_s_own_instance` and `the_members_share_one_maximum` the
  deletion of a user's row without a place given back. The dispatcher's
  `tests/placement.rs`: a user's row is bound until the instance ends,
  a user whose row names another node is told so, a rejoin that finds
  the row on another node stops its own instance, an instance stopped
  for the limit leaves no row, a comparison while a reclaim is queued
  asks for no second place, a reclaim refused as stale leaves the
  instance running. The Hub's `tests/cluster_changes.rs`, which the
  `cluster` job of CI builds and runs: a change of version under load
  never passes twice the maximum, a secret changed on one node is in
  new instances on every node within ten seconds, a user's own instance
  is on one node and a second node says where. The Hub's unit test of a
  published value over 256 KB. `cluster_limits.rs`: the comment of the
  rejoin test's last assertion says only what the assertion shows, and
  it asserts that the three places are held (C143, L1, L2). The
  deployer's `tests/converge.rs`: a node that lacks what the version
  needs keeps the instance it runs, records the event once and
  publishes the version among those it cannot start; when the need is
  met the list empties and nothing restarts.
- **Documents.** `docs/cluster.md`: a change, a node that lacks what
  the version needs, a node that is cut off, what each node publishes,
  spare slots, where the instances run, a user's own instance.
  `docs/troubleshooting.md`: `node.session_elsewhere`. The help of
  `--force` of `secrets set` and `secrets unset` says that a node cut
  off keeps the old value in its instances.
- **Not as the plan's lines say.** The plan's table of files does not
  name `openseat-types/src/api/spaces.rs`, `openseat-store`,
  `openseat-cli/src/cmd/space.rs`, `.github/workflows/ci.yml` or
  `tests/cluster_changes.rs`, and `unbind_user` is a store method the
  plan does not name. The count of instances in `admin nodes`, which
  C126(8) leaves to this piece, is in `openseat-hub/src/api/nodes.rs`,
  `openseat-types/src/api/nodes.rs` and `openseat-cli/src/cmd/admin.rs`. An owner changed is treated as an attachment
  changed. The bulk assignments of a backend to spaces that have none
  yet (`assign_unassigned`, `assign_before_first_start`) do not raise
  the number: such a space has no instance. The
  sealing of secrets, connections, grants, sources,
  `insert_version`, `delete_version` and `insert_address` do not raise
  the number. L6 and L7 have no test of their own.

### Dashboard, piece D3a3: reviews

- New table `reviews` (migration 27) on both databases, with its conformance test and copy spec. A
  review is the person's agreement to a change that the dashboard's token
  may not make by itself.
- `POST /api/v1/reviews` (by the dashboard's token) prepares a review of
  settings of the first strength (*Confirm*) and of secrets, as data;
  `GET /api/v1/reviews/{id}` reads it. New error codes `review.expired`
  (410), `review.used` (409), `review.object_changed` (409) and
  `review.too_many` (429).
- The page `/auth/review/<id>` on the Hub's host shows the change in the
  Hub's words. Agreeing makes the changes as the person, by their session,
  through the ordinary handlers, on the revision the review noted, and
  redirects to the dashboard.
- A review is used once, lives five minutes, belongs to its session, ends
  with it (at most five wait), and never makes a session or a token
  "recently signed in". The value of a secret is sealed in the row.
- Every other change keeps `auth.review_required`; no review can be made for
  it (the strong kind and the other words come in D3a4).
- Docs: `docs/reviews.md`; the security review; the upgrade note.
- Tests: `tests/reviews.rs` (12), unit tests of the words and the limits,
  the store's conformance on both databases; the table of the dashboard's
  token lists the two routes.

### Dashboard, piece D3b: the first screens

- The dashboard's own code: TypeScript in `dashboard/src/`, no library, built
  by `dashboard/build.mjs` with `tsc` (one pinned tool, `npm ci
  --ignore-scripts`) into the three files in `crates/openseat-hub/dashboard/`
  that the Hub embeds and serves at `dashboard.host`. The page names the
  Hub through a `<meta>` the Hub fills in.
- The shell: sign-in by the exchange of D3a2 (secret kept for the round
  trip only; the token in memory only), renewal with calls queued while it
  runs, sign-out (forgets the token and goes to the Hub).
- Read-only screens: the list of spaces and a space's page with status
  (instances), versions, deployments (one deployment's log followed) and logs
  (followed, searched in what is loaded). Foreign text is shown as text;
  control characters and characters that turn text round are made visible.
- The build rule for foreign text (DB-20) is a test:
  `tests/dashboard_build_rule.rs`, with tests of its own.
- Chromium test `tests/e2e_dashboard_browser.rs`: the exchange, the screens, a
  title with markup shown as text, renewal, 320 pixels wide, probes of the
  page's policy started from the page. Firefox and WebKit have not run.
- Docs: `docs/dashboard-build.md`.


### Dashboard, D3a2 and D3a3: changed after their review (DB-26, DB-27)

- The sweep no longer deletes the row of a dashboard token while its
  session lives, so a followed stream does not end ten minutes after it
  was opened. A stream opened with an already replaced token ends with that
  token's 30 seconds. A second renewal of one token, within the 30 seconds
  or as the loser of a race, ends every dashboard token of the session and
  records `dashboard.token_reused`. Making a code takes the session's row
  (PostgreSQL), so the limit of ten holds under load.
- A review stores and makes what its page shows: only the settings that
  change, with their new values, as one update on the revision it noted (a
  strong key at its current value is no longer stored). It notes the secret
  names the space had and refuses at Confirm if they differ; two changes of
  one key or secret are refused; a review that stopped part way says how
  many changes were made (`changes_made`, `changes_total`); a review used
  and not finished is `running`; a sealed value is emptied when the review
  runs out; with the dashboard off no review is shown, confirmed or read;
  the page names the space by name, kind and id.
- Store: `empty_expired_reviews`. Tests: `reviews.rs` (22),
  `dashboard_token.rs` (20), the store's conformance on both databases and
  two races on PostgreSQL.

### Stage 5, piece 5.2d2, the fix round: what the review found (C141)

- **A run has a deadline from its start, or is recorded as having none**
  (C141(1)): a run is taken with no deadline recorded. The first one is
  armed right after the unit starts, and only the backend's answer writes
  `has_deadline` (a new store call, `set_run_deadline`, which changes
  nothing else). The extension loop records it too after a successful
  arm, and skips a backend that cannot arm. A Hub that dies before the
  answer, or a helper that does not know the request, leaves a run that is
  not started again, never one that runs twice.
- **The capability is advertised after the helper said it can arm**: the
  `systemd` backend asks the helper once at its start (a request for a
  unit that cannot exist: `not found` means it can arm, an older protocol
  means it cannot), and an older helper met later ends the capability.
- **The helper** refuses a deadline for a unit that is not going; one rule
  (`is_hub_unit`) decides which units are the Hub's; timer names do not
  repeat in one instant.
- **On podman** the deadline file is in the run's directory on the host,
  which the container mounts read-only, so a run cannot write or remove
  it; no directory is made for a run that is gone.
- Docs: `docs/jobs.md` (what stops a run), `docs/cluster.md`,
  `docs/security-review.md` and `packaging/README.md` (the helper's unit
  file is unchanged).
- Tests: the helper's two clocks with a ten-minute difference, a second
  timer replacing the first, the refusals; the backend's capability;
  `podman_fake` for the command and for the file; a conformance case of a
  deadline; the store's call; four tests of the first arming in the runner.
  Tests on a booted host are written and were not run on the machine of
  this round.

### Stage 5, piece 5.2d2, the second fix round (C151)

- **Only an armed timer records a deadline.** `move_run_deadline` now
  answers `Armed` or `NotGoing`. A unit that is not started yet or is
  over (`systemd`), or a run directory that is not there (`podman`), is
  `NotGoing` and records nothing, in the first arming and in every round.
  Before, a round between the take and the start of the unit took that
  answer for an arming, and a Hub that died then left a run that said it
  had a deadline and had no timer, which another node could start again
  beside it.
- **The Podman deadline file is readable by the run** whatever the Hub's
  file mask: the mode is set after the file is made, since the packaged
  unit's mask of 077 cut it to 0600. Each write has a temporary name of
  its own. The shim says once in its log when it cannot read the file.
- **One deadline of a unit is armed at a time** in the helper, and a new
  timer stops only the timers with a lower counter, so that two requests
  at once leave one timer. The helper no longer stops the timer of
  another unit whose name starts with this unit's.
- **A run whose backend can no longer arm** a deadline is recorded as
  having none again (`set_run_deadline` takes the value to write).
- Docs: sentences of `packaging/README.md`, `docs/security-review.md`
  (the timer's program runs outside the helper unit's settings; builds
  are accepted by the helper), `docs/jobs.md` (kill after 10 s on
  `systemd`, 5 s on `podman`; the Hub arms runs only) say what the code
  does. `docs/cluster.md` names the lines of the plan for several nodes on
  a real backend as not tested.

### Stage 5, piece 5.2d2, the third fix round (C153)

- **A Podman run of an earlier release gets no deadline.** Its shim does
  not read the deadline file, so arming it was no proof that it would be
  stopped. The Hub writes a note beside each run's socket directory when
  it makes the run; without the note, `move_run_deadline` answers
  `NotGoing` and nothing is recorded. No call to the engine is made. The
  run is lost as `may_still_run` and not retried if its node goes (see
  `docs/upgrade.md`).
- **The shim reads the deadline file once before it starts the
  command.** A run whose deadline passed while its container was made
  does no work; it says so in its log and ends with the record of a
  deadline. Where the Hub can read that record the run is retried;
  elsewhere it ends as failed with status 143 and is not retried.
- **The helper's arming lock is per unit**, kept only while in use, and
  every command of an arming has a limit of 20 seconds, after which the
  child is killed and the request fails with the earlier timer standing.
- `is_older_timer` takes digits only.
- Docs: what a downgraded helper's old timers do; the Podman run of an
  earlier release.
- Tests: the first arming answered "not going" (`jobs.rs`), the note and
  the shim's start check, two units arming at once, a hung command.

### Stage 5, piece 5.2d3: a space on one node can be taken over (C75, C95, C157)

- **The janitor frees the holder of a member that is gone**, after the wait
  that it keeps for the member's runs, counted on the database's clock and
  on its own (C95). It records `space.holder_freed`. A member that ended
  with nothing running is freed at once. The new store call
  `free_ended_holder` frees a space only for a member that has ended and
  under the janitor's lease; `spaces_held_by` lists what a member holds.
- **An instance of a space whose settings say one node has a moving
  deadline**, as a run has: the helper arms a timer on the instance's unit
  (the helper already took instance units), and a podman instance has a
  `deadline` file in the Hub's socket directory, which its shim reads. The
  node moves it on in the round it makes for runs, also for an instance that
  ran before the space was set to `"one"`, and until it ends once one was
  armed. The trait `Backend` has `move_instance_deadline`.
- **A node that wakes after it was declared gone stops the instances of a
  space that another member holds**, in the step of its rejoin that comes
  before it is `active`, with no drain. The comparison of places cannot do it
  there, as a joining member writes none.
- **Fix round (H1, H2, M1, M2).** A space on one node fails closed where
  nodes share a database: a backend that cannot stop an instance at a
  deadline never starts it and claims no place; an instance whose first
  deadline is not armed is stopped; one found without one is stopped in the
  next round. A podman instance has its deadline file before its container
  is made. A node that rejoins reads the holder of every space it has an
  instance of, stops what it does not hold (also where nobody holds the
  space, or the holder cannot be read), and waits for the stop; if that
  fails it does not become active.
- **Second fix round (M-1 to M-4).** A node that rejoins and finds the
  space without a holder reads the space's own `nodes` setting from the
  database (the new store call `own_nodes_of`) and stops the instances when
  it says `"one"` or cannot be read; its own copy of the spec is used only
  when the database has no answer. Those instances, and an instance that
  was never armed, are stopped with no grace, as a crash does, so the
  wait of 30 seconds is long enough. The round of deadlines stops the
  never-armed instances before it reads the runs, and also when the
  backend refuses the first deadline or has none to give. An instance that
  crashed counts as live until it is retired, in the list of instances to
  stop and in the wait. A failed stop after a failed first arming is
  logged, and the place is kept until a stop is confirmed. A podman
  instance whose start failed leaves no deadline entry behind.
- Tests: the store case, the janitor's, the instance deadlines on the fake
  backend, and the backend lifecycle case. Written and not run where there
  is no host: the instance's timer and the killed Hub on systemd, the
  container's file on podman.

### Stage 5, piece 5.2d2, after the merge (C154)

- **The helper counts the time left after it holds the unit's lock.**
  `arm_deadline` takes the deadline itself and reads the boot clock when
  the lock is held, just before the timer is made, so a request that
  waited does not arm later than the deadline the Hub records. A deadline
  that has passed by then arms a timer for this second, which stops the
  unit at once, as before.
- **The wait for a unit's lock has a limit** of 10 seconds, shorter than
  the Hub's time for a request. A unit has one arming at work and one
  waiting; a third request is refused at once as busy, which the Hub
  treats as an error to try again in its next round.
- The lock map is emptied by a guard, also after a panic. A command that
  was killed leaves no newer timer behind where a stop can reach it, and
  its output is read without a thread that a grandchild could block.
- Docs: a run not started for a deadline that had passed is retried only
  where the Hub can read the shim's record.
- Tests: an arming behind another arms for the original deadline; the
  busy and the limit; the slots after concurrent armings and a panic; the
  probe comes first in `establish`.
- **Last points of the review of C154.** A request that arrives while a
  waiter has not yet taken a free unit is refused as busy, so the older
  request goes first and its timer cannot stop a newer one. One request
  has one budget of 24 seconds from its arrival, for the wait and every
  command; the helper answers an error when it is spent, and with the
  best-effort stop after a failure it has answered before the Hub's 30
  seconds. A timer's second is the sum of the clock and what is left,
  rounded up as one, so it never fires before the deadline. A command
  whose wait failed is killed and reaped.

### Stage 5, piece 5.2c2, fix round (C144, C126, C131, C148 to C152)

- **A change under way is left alone.** The poll of the Hub no longer
  restarts the convergence of a space whose change under way already has
  the stored number, and a stale callback is not sent for it. A candidate
  that needs longer than the poll interval takes over, and the command
  that made the change is answered done, not replaced.
- **The deployer reads the number before the settings** (C126(1)): a
  write between the two reads leaves a specification whose number is
  older than its contents, never the other way.
- **A place stamped anew checks the maximum** (C131(5)), in both
  databases: only what fits moves to the new number; the instances that
  do not fit are stopped as `over_limit`, those in use last. A change
  that restarts nothing on two nodes leaves no more than the maximum.
- **A user's own instance is counted per claim in the store**
  (C131(6)). Migration `0025_bound_count.sql` adds the column `count` to
  `bound_instances`. A claim adds one, a release or shrink takes one
  away, the row goes at zero, and `set_own_entries` puts the rows right.
  The dispatcher's list of releases owed is gone, and with it
  `Placement::unbind` and the store call `unbind_user`; `shrink` takes
  the user, `restamp` takes the maximum and answers `Restamped`.
- **What `lacks()` reads of the shared directory goes through the
  guarded calls**, as does the platform check of the set of
  instances. It looks for the tree the environment serves, named by its
  claim, and not for the bare key: a node that ran a version had said
  that it lacked it, and no node made up the minimum of the space.
- **The status per node of a space is for collaborators and above**
  (the `nodes` field of the space in the API), as the web page shows it.
- A version that is no longer active loses its entry of unavailable
  versions when a space converges.
