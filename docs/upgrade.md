# Upgrading, backup and restore

## Status

No release has been made, so no upgrade between two releases has been done.
What this page says is what `tests/e2e/upgrade.sh` does and checks. CI runs
it twice:

*   **Between two builds of one source**, as versions 0.1.0 and 0.1.1: it
    installs the first, deploys, takes the backup below, installs the
    second over it, and then goes back: the first package again and the
    backup restored.
*   **From the package of stage 1 to this one.** The old package is built
    from the last commit of stage 1 (`779cd4f`), which has database
    migration 1 only; the new one from this source, which has migrations 1
    to 4. The same journey, and on the upgraded Hub: the migrations 2, 3
    and 4 are applied, the space of before is answered at its address,
    which is now a row of the table `addresses`, a job is deployed, the
    local administrator signs in again with the password of before, and
    the job runs. Then the way back to stage 1 with the backup.

Where it has run (between two builds of one source on 2026-12-01, and
again on 2026-12-03 with the checks of the upgrade from stage 1 added):

*   **In a systemd 255 in private namespaces of a virtual machine**, with
    `/usr`, `/etc` and `/var` private to it. `apt-get` was replaced there by
    a stand-in that unpacks the package and runs its maintainer scripts in
    dpkg's order for an upgrade (the old `prerm upgrade`, the new files
    renamed into place, the old `postrm upgrade`, the new
    `postinst configure <old version>`). So dpkg itself and the package's
    dependencies were not exercised, and `resource_limits` was not required,
    as in the rehearsal of the installation.
*   **Not yet on a normally booted host with `apt-get`.** That is for CI to
    run after `tests/e2e/install.sh`; until it has passed there, a real
    `apt-get install` of one version over another is not shown.

The upgrade from stage 1 passed on 2026-12-03 in the same rehearsal as
above: a systemd in private namespaces, `apt-get` replaced by the stand-in,
`resource_limits` not required. The upgraded Hub adopted the instance of
stage 1 without restarting it, applied migrations 2, 3 and 4 (the fifth came later), and the
space was not answered for 7.2 seconds while the Hub restarted. It has not
yet passed in CI, on a normally booted Ubuntu 24.04 with `apt-get`; until
it has, an upgrade from stage 1 with the real package manager is not
shown.

## What the Hub keeps, and where

| What | Where | In `openseat-hub backup` |
| --- | --- | --- |
| The database: users, spaces, versions, settings, sealed secrets, the sealed values the Hub made for spaces, events | `<data_dir>/hub.db` | yes |
| The keys: one signs tokens and sessions, one seals the secrets and the values the Hub made for spaces | `<keys_dir>/` | yes |
| The layout version of the data directory | `<data_dir>/layout_version` | yes |
| Bundles, unpacked, read-only | `<data_dir>/bundles/` | no |
| Each space's writable data directory | `<data_dir>/spaces/<space id>/data/` | no |
| Environments | `<data_dir>/envs/` | no; built again by a space's next deployment |
| Logs of instances, builds and deployments | `<data_dir>/logs/` | no |

Without the keys, the database's secrets cannot be read and every session
and token is invalid. Keep a backup's `keys/` as secret as the originals.

On PostgreSQL the database is in the server, and `backup` writes the keys,
`layout_version` and the `[database]` table, and prints the `pg_dump`
command for the database. That command writes its dump with mode 0600 and
leaves out the rows of `leases`: see
[postgres.md](./postgres.md#backup-and-restore).

## Backup

```bash
sudo install -d -o openseat -g openseat -m 0700 /var/backups/openseat
```

```bash
sudo -u openseat openseat-hub backup --config /etc/openseat/hub.toml /var/backups/openseat/2026-12-01
```

Run it as the Hub's user, `openseat`, into a directory that user may write.
The directory must be empty or absent. The command works while the Hub runs.
It writes:

*   `hub.db`, a consistent copy of the database;
*   `keys/`, the key files;
*   `layout_version`.

Every file has mode 0600, like the live database and keys, and a directory
the command makes has mode 0700. A directory that existed before keeps its
mode.

It prints what it wrote and what it left out.

Copy the bundles and the spaces' data directories with ordinary file tools.
A bundle never changes once it is unpacked. A space's data directory does
change, so copy it at a quiet time if the application writes to it.

```bash
sudo cp -a /var/lib/openseat/bundles /var/lib/openseat/spaces /var/backups/openseat/2026-12-01/
```

## Restore

1.  Stop the Hub. Instances keep running.
2.  Put `hub.db` back as `<data_dir>/hub.db`, after removing `hub.db-wal`
    and `hub.db-shm` beside it if they exist: they belong to the database
    that is being replaced.
3.  Put the key files back into `<keys_dir>`.
4.  Put `layout_version` back as `<data_dir>/layout_version`.
5.  Put `bundles/` and `spaces/` back under `<data_dir>`.
6.  Start the Hub.

```bash
sudo systemctl stop openseat-hub
sudo rm -f /var/lib/openseat/hub.db-wal /var/lib/openseat/hub.db-shm
sudo cp -a /var/backups/openseat/2026-12-01/hub.db /var/lib/openseat/hub.db
sudo cp -a /var/backups/openseat/2026-12-01/keys/. /etc/openseat/keys/
sudo cp -a /var/backups/openseat/2026-12-01/layout_version /var/lib/openseat/layout_version
sudo rm -rf /var/lib/openseat/bundles /var/lib/openseat/spaces
sudo cp -a /var/backups/openseat/2026-12-01/bundles /var/backups/openseat/2026-12-01/spaces /var/lib/openseat/
sudo systemctl start openseat-hub
```

`cp -a` keeps owners and modes: the files of the backup are the Hub's, and
a space's data directory belongs to the space's own user.

Environments that are missing are built again by a deployment, not by the
start of an instance: a build needs the network, takes minutes, and may give
other packages than the ones reviewed. Until then a space whose environment
is missing is not served: its visitors and its runs get
[`backend.environment_missing`](./troubleshooting.md#backendenvironment_missing).
The Hub's log says once at its start how many spaces that is, and so does
`openseat-hub check` (neither counts the spaces of a `podman` backend, whose
environments the Hub's user cannot see). Where `envs/` was lost, deploy
every space again after the Hub's start with `openseat admin rebuild --all`:
it builds each missing environment, and uses again those that are there.

The Hub that starts on restored data adopts the instances that are still
running and that the restored database knows. An instance that was started
after the backup was taken is not in the database: the Hub lists it as
`draining`, sends it no request, and stops it when its drain time is over.
Tokens and sessions made after the backup are gone; those from before it
work again.

## Upgrade

1.  Take a backup, as above.
2.  Install the new package.

```bash
sudo apt-get install -y ./openseat-hub_0.1.1_amd64.deb
```

The package stops the helper's service and starts its socket again, so
that the next connection starts the new helper (a helper that kept running
would still be the old program), and restarts the Hub if it was running,
the helper first. Where systemd is not running (a container, a chroot) or a
unit is not loaded, nothing of this is done or needed, and it is safe to
repeat. A Hub that was stopped stays stopped: start it with
`sudo systemctl start openseat-hub`.

A cluster that is upgraded one node at a time: drain nodes (`admin nodes
drain`) only after every node runs this release. A node that runs an older
release neither writes `drained_at` nor makes the check that the last
active node is not drained, so a drain made while one runs it can be
forgotten when that node returns, or can leave no member that works.

What happens, and what the test checks:

*   **Instances keep running.** Each is a unit of its own. After the
    upgrade the instance's unit and its network unit have the same main
    process, the same start time and no restart, and the same instance
    answers.
*   **The helper is replaced without stopping a unit.** The helper process
    and the Hub process are new and run the new programs.
*   **The space does not answer while the Hub restarts.** Open connections
    drop, and the Hub does not listen again before it has probed the host,
    as at every start. In the rehearsal a client that asked every 200 ms
    got no answer for 7 seconds, and the same instance answered after that.
*   **The database.** The new Hub applies the migrations it has and the
    database lacks, when it starts. Between two builds of one source there
    are none. From stage 1 there are three: `0002_stage_2a.sql` rebuilds
    the tables of users, groups and identities for sign-in through a
    provider, `0003_jobs.sql` adds runs and outputs, and
    `0004_addresses.sql` (below). The test requires that the database has
    exactly the migrations of the new source after the upgrade, and the
    same `layout_version` as before. A test of the store also applies them
    to a database of the first layout
    (`a_stage_1_database_is_upgraded_in_place`). The old Hub does not
    start on the migrated database, so the way back is the backup.
    The fourth migration, `0004_addresses.sql`, gives every space a row for
    the address made from its name and ties sign-in codes to an address. It
    is applied in place in the same way, and the same test checks that
    every space of before has its address and that a content session of
    before is still good there. A browser that was in the middle of opening a space while the Hub was
    upgraded is refused once and must open the space again.
    The fifth migration, `0005_device_prefix.sql`, adds to each waiting
    sign-in of `openseat login` the wider network it was asked from. A
    sign-in that waits while the Hub is upgraded counts on its own network
    until it expires, ten minutes at most
    (`a_device_code_that_waits_through_the_fifth_migration_gets_its_network_as_its_prefix`).
    The seventh migration, `0007_integrations.sql`, adds the tables of
    integrations, connections and space sources, the source columns of
    deployments, the time a device code was approved, and marks each token
    as made by a sign-in or not. Tokens of before count as not made by a
    sign-in (`a_stage_1_database_is_upgraded_in_place` checks it): setting
    a space's Git source needs an `openseat login` after the upgrade. A
    device sign-in approved before the upgrade and fetched after it gives a
    token that is not made by a sign-in either. The store's tests apply it,
    with the sixth, to a database of stage 2a
    (`a_database_of_stage_2a_takes_custom_domains_after_the_sixth_migration`).
    The eighth migration, `0008_hub_socket.sql`, adds the tables of
    attached integrations, viewers' grants and each space's self-access and
    owner's approval. It only adds tables: no space has an integration
    attached, self-access is off, and nothing is approved for an owner's
    token until the owner attaches one.
    The ninth migration, `0009_scheduler.sql`, adds the table `schedules`
    (each schedule's mark, pause, next firing and last firing that started
    a run) and the column `runs.scheduled_for`. It only adds: no space has
    a schedule until one is deployed or set with `openseat schedule`, and
    runs of before have no firing. The store's tests apply it to a database
    of stage 2b
    (`a_database_of_stage_2b_takes_the_schedules_after_the_ninth_migration`).
    The way back is the backup taken before the upgrade: a Hub of an
    earlier release refuses a schema with the ninth migration, and it
    cannot read the settings of a space that hold a schedule, since it
    does not know `[job] schedule`, `timezone` or `missed`.
    The tenth migration, `0010_mail.sql`, adds the tables `space_mail` (a
    space's mail settings), `mail_outbox` (mail still to be sent) and
    `mail_counts` (mails sent and dropped per clock hour), and the columns
    `users.mail_off` and `users.email_verified`. It only adds: no space
    mails anybody until its owner sets its mail settings, and no user has
    switched mail off. The address of an existing account linked to no
    provider, which an administrator set, counts as verified; that of an
    account linked to a provider does not, since the provider was not
    asked. That matters only with `email.verified_addresses_only = true`:
    such users then get no mail until an administrator sets their address
    again. The
    store's
    tests apply it to a database of milestone 3a.1
    (`a_database_of_milestone_3a1_takes_mail_after_the_tenth_migration`).
    The way back is the backup taken before the upgrade: a Hub of an
    earlier release refuses a schema with the tenth migration. Mail still
    in the outbox at a downgrade is lost.
    The eleventh migration, `0011_follow.sql`, adds to `sources` whether
    the space follows it, the commit last tried with its tries, whether
    that commit is given up, and why following stopped; to `deployments`
    their trigger (`request` for every deployment of before); to `users`
    the time of their last sign-in in person; and to `mail_outbox` the
    commit of a mail about following. It only adds: no space follows its
    source until someone sets it with `--follow`. No sign-in of before is
    known, so following needs its source owner to have signed in once
    since the upgrade, which turning it on does. The store's tests apply
    it to a database of milestone 3a.2
    (`a_database_of_milestone_3a2_follows_nothing_after_the_eleventh_migration`).
    The way back is the backup taken before the upgrade: a Hub of an
    earlier release refuses a schema with the eleventh migration.
    The fourteenth migration, `0014_saml.sql`, adds what sign-in through
    SAML needs: the tables `saml_requests` (the sign-ins that wait for a
    provider's answer) and `saml_assertions` (the ids of the answers
    already used, so none is used twice), and `sessions.not_after`, the
    end a provider set for a session. The column is empty for every
    session of before, so those sessions end as they did. It also adds
    two columns to `device_codes`, `fresh` and `signed_in_at`: whether
    a request of `openseat login` asked for a recent sign-in, and the
    sign-in time its approval proved. A request that waited through
    the upgrade asked for none and has none. Nothing else
    changes until a `[[auth.providers]]` entry has `type = "saml"`. The
    store's tests apply it to a database of stage 3b
    (`a_database_of_stage_3b_keeps_its_sessions_through_the_fourteenth_migration`).
    The way back is the backup taken before the upgrade: a Hub of an
    earlier release refuses a schema with the fourteenth migration. A
    SAML provider knows the Hub by its entity id, which comes from
    `hub_host`; after a change of `hub_host`, register the Hub with the
    provider again (see [Sign-in, SAML](sign-in.md#saml)).
    The fifteenth migration, `0015_params.sql`, adds the parameters of
    jobs: `versions.params` (the declarations, `{}` for every version made
    before it), `runs.params` (the values of a run, empty for every run
    made before it) and `runs.params_given`. It adds columns only, and
    changes nothing a version or a run did before: a space without
    `[params]` keeps its plan and its spec hash. The store's tests apply
    it to a database at the migration before it
    (`a_database_before_the_fifteenth_migration_keeps_its_versions_and_runs`).
    The way back is the backup taken before the upgrade: a Hub of an
    earlier release refuses a schema with the fifteenth migration.
    The sixteenth migration, `0016_variants.sql`, adds the variants of
    documents: `runs.variant`, `outputs.variant` and
    `mail_outbox.variant` (empty, the default rendering, for every row
    made before it), the tables `variant_outputs` and `variants_gone`,
    and a variant in the keys of `schedules` and `space_mail`. Each
    existing schedule and each space's mail settings become the
    default's, unchanged: the same fields, mark and pause, the same lists
    and revision, and the same output served. The store's tests apply it
    to a database at the migration before it, with a published output, a
    schedule and mail settings in place
    (`a_database_before_the_sixteenth_migration_keeps_its_output_schedule_and_mail`).
    The way back is the backup taken before the upgrade: a Hub of an
    earlier release refuses a schema with the sixteenth migration.
    The seventeenth migration, `0017_backends.sql`, adds what several
    backends need: the tables `backends` (each backend the Hub has
    known, with its state), `protection_checks` (what a backend last
    established of its protections), `rebuilds` and `rebuild_spaces`
    (rebuilds of spaces by an administrator), and the columns
    `spaces.backend`, `versions.backend`, `environments.backend` and
    `space_hub.approved_backend`. It only adds tables and empty columns,
    and changes no row. At the first start after it, before anything
    reads a backend, the Hub assigns every space with a deployment, its
    versions and environments, and each approval of a space's owner, to
    the default backend, which is named `default` when there is no
    `[[backends]]` table. The event `backend.assigned` records it once.
    An environment stored later with no backend is given the default at
    the next start; the Hub's log says how many, and an event
    `backend.assigned` with `environments` records it.
    Nothing else changes until a second backend is configured: unit
    names, paths, plans and environment keys stay as they were, and the
    instances and runs that are running go on. The assignment, its
    event and the recording of the backends are one step: a first start
    that fails or is stopped part-way keeps none of it, and the next start
    does it again. When the default backend
    is not of kind `systemd`, the start is refused instead: choose the
    backend with `openseat-hub backend assign <name>` while the Hub is
    stopped, then start it (see [cli.md](./cli.md)). The store's tests
    apply it to a database of stage 3d with spaces, versions,
    environments and an owner's approval
    (`a_database_of_stage_3d_takes_backends_and_changes_nothing_until_assigned`).
    The way back is the backup taken before the upgrade: a Hub of an
    earlier release refuses a schema with the seventeenth migration.
    The nineteenth migration, `0019_remains.sql`, adds the table
    `remains` (what a deletion or a move still has to remove: a space's
    data on a backend, a private environment, the Hub's own files of a
    deleted space, with the logs of its deployments and runs) and the
    columns `rebuild_spaces.held_since` (since when a move holds its
    space) and `rebuild_spaces.from_backend` (the backend a move leaves).
    It only adds a table and two empty columns, and changes no row.
    The way back is the backup taken before the upgrade: a Hub of an
    earlier release refuses a schema with the nineteenth migration.
    The twentieth migration, `0020_installation.sql` (stage 5), adds
    the table `installation` with one row: the installation's id. An
    upgraded database takes the id the data directory keeps in
    `installation_id`, which the first start writes when there is none,
    so a backup restored later still matches its data directory. It
    changes no other row. The way back is the backup taken before the
    upgrade: a Hub of an earlier release refuses a schema with the
    twentieth migration.
    The twenty-first migration, `0021_members.sql` (stage 5), adds the
    tables `nodes`, `node_beats` and `space_placement`. It changes no
    row. On PostgreSQL the first start of the new Hub takes the `hub`
    lease as the earlier release did, waits up to 35 seconds for a Hub
    of the earlier release that still holds it, migrates, gives the
    lease up and joins: it serves at this first start. The way back is
    the backup taken before the upgrade: a Hub of an earlier release
    refuses a schema with the twenty-first migration.
    The twenty-second migration, `0022_run_holder.sql` (stage 5), adds
    the column `has_deadline` to `runs`, which is false for every run
    there is. It changes no other row. The way back is the backup taken
    before the upgrade: a Hub of an earlier release refuses a schema
    with the twenty-second migration.

    The twenty-third migration, `0023_placement.sql` (stage 5), adds
    the tables `placement_entries` and `bound_instances`, which say on
    which node of a cluster an instance of a space runs. It changes no
    row. The tables hold what runs at this moment and nothing to keep:
    `openseat db copy` leaves them out, and deleting a space removes its
    rows. The way back is the backup taken before the upgrade: a Hub of
    an earlier release refuses a schema with the twenty-third migration.

    The dashboard's token (piece D3a2) adds a migration, `0026_dashboard_token.sql`, with the tables
    `dashboard_codes` and `dashboard_tokens`. They hold the one-time codes of
    the dashboard's exchange (a minute) and what binds each dashboard token to
    its sign-in session. It changes no row. `openseat db copy` carries
    them like sessions. The way back is the backup
    taken before the upgrade: a Hub of an earlier release refuses the schema.

    The twenty-fifth migration, `0025_bound_count.sql` (stage 5), adds
    the column `count` to `bound_instances`: how many instances of the
    user's own the node runs. Every existing row gets 1. The way back is
    the backup taken before the upgrade: a Hub of an earlier release
    refuses a schema with the twenty-fifth migration.
*   **The Hub is a member of its database (stage 5).** A configuration
    of the release before needs no change. What is different:
    *   *The member's lock.* A Hub holds a lock on the file `member.lock`
        for its life. The file is in the runtime directory:
        `/run/openseat` for the packaged service, and `run` inside the
        data directory for a Hub without the helper. `[node]
        runtime_dir` names another directory. A directory outside the
        data directory must be on the machine itself and in memory
        (tmpfs), as `/run` is: `openseat-hub check` reports a problem
        for one on a disk or on a network file system. `check` accepts
        the default inside the data directory. On PostgreSQL it adds a
        warning there: nodes that share the data directory would share
        the lock, so only one node can run with it. A second Hub started
        with the same runtime directory is refused at once with
        `node.name_taken`, where the release before answered with the
        database's code.
    *   *The data directory is checked.* On PostgreSQL a Hub checks
        its data directory before it serves (see [The data directory
        of a member](./cluster.md#the-data-directory-of-a-member)). An
        installation with one Hub on a local disk passes without any
        change. An installation whose data directory is on a network
        mount can now be refused with `node.filesystem`, where the
        release before started: a mount with `soft`, `nolock`,
        `local_lock` other than `none` or `ro`; a lock directory inside
        the mounted data directory (set `[node] runtime_dir`); and,
        with the `systemd` backend, a storage on which root is not
        root. Run `openseat-hub check` with the new release before the
        upgrade: it reports each of these under `filesystem:`.
    *   *The node's name.* On SQLite the node is named `local`. On
        PostgreSQL the name is made from the host's name, in lower case
        with `-` for every other character, unless `[node] name` sets
        it. `admin status` shows this name as `node.id`; on PostgreSQL
        it showed `local` before. `openseat admin nodes` lists the
        members.
    *   *Rows in `nodes`.* On PostgreSQL every start adds a row to the
        table `nodes`. A start on the same boot of the host, with the
        same runtime directory, ends the row of the start before at
        once. After a reboot of the host the lock is gone and the start
        cannot prove that the earlier process has ended: it ends that
        row only once its last heartbeat is old, and waits up to 45
        seconds for that. Ended rows stay until the janitor of a later
        piece removes them. On SQLite a start removes ended rows older
        than a day.
    *   *Commands after a Hub that did not stop.* `init-admin`,
        `rotate-keys`, `backend open`, `backend assign` and `db copy`
        are refused with `storage.database_in_use` while a Hub runs, as
        before. After a Hub that was killed, or whose host went away,
        they are now refused for longer: until 5 minutes and 40 seconds
        after its last heartbeat, where the release before waited the
        30 seconds of the lease. The message says how long is left. A
        Hub that is started again on the same host, on the same boot,
        does not wait: it takes over from the earlier process at once.
        A Hub started after a reboot of the host waits up to 45 seconds,
        until the last heartbeat of the earlier process is old. Stop the
        Hub in an orderly way before such a command and there is no
        wait.
    *   *A Hub that cannot join again leaves.* A Hub on PostgreSQL whose
        member was ended while it could not reach the database joins
        again as a new member when the database is back. If that is
        refused (another Hub serves the database, or the database
        refuses the role), or if the new member cannot become active
        within an hour, the Hub stops its instances and exits. The
        release before left its instances running in that case. Start
        the Hub again once the reason is gone.
    *   *A deployment that a stop or a kill cut* is ended at the next
        start as before: `failed` with `deploy.interrupted`, with the
        failed phase and the result in its log and the event
        `deployment.failed`. A start that is refused or killed before
        it wrote this loses nothing: the start after it reads the logs
        and writes what is missing. The result in the log is written
        last. The event is stored once: a start that was cut after
        the event and before the result leaves only the result to be
        written. A start that was cut before the event was stored
        leaves both, and the detail of the event has `written_late`
        then. The event stands in the list of events at the time it
        was written. An event that the queue of events dropped
        meanwhile does not hold the end back.
*   **The configuration (stage 4).** A configuration that stage 3d
    accepted is refused in two cases. Run `openseat-hub check` with the
    new program before the upgrade: it names the key and what to change.
    *   Two `[[backends]]` entries of kind `systemd`. Only one is allowed,
        since one helper serves the host. Keep the entry that has
        `default = true` and remove the other: in stage 3d no space named
        a backend, so every space ran on the default one, and the Hub
        assigns them to its name. If the other entry's `require` or
        `publishers` mattered, move them onto the entry you keep.
*   **Names of backends.** Keep the name of the entry your spaces ran on.
    The first start records it with every space. Renaming it later is
    removing a backend: its spaces become unavailable and its instances
    are no longer served, until the old name is back. To remove a
    backend, stop or delete its spaces first. See
    [configuration.md](./configuration.md#removing-or-renaming-a-backend).
*   **Followed branches.** After a space is moved to another backend, a
    project file in its followed branch that still names the old backend
    in `[backend] name` fails each push with `backend.mismatch`. Change
    or remove that line in the branch.
    *   A backend `name` that is not a lower-case label: upper-case
        letters, a `-` at the start or the end, `--`, or a digit at the
        start. Rename the entry, for example `GPU` to `gpu`. Stage 3d
        stored no backend name, so nothing else changes.
*   **A Hub of one backend (stage 4).** On an installation of one
    backend the Hub of stage 4 does what the Hub of stage 3d did, with
    these differences:
    *   Do not rename the backend's entry. The store records the name on
        every space. After a rename the spaces are on a backend that is
        not configured: their deployments fail with `backend.missing`,
        nothing new starts, and the running instances drain and stop
        when they are idle. Nothing is deleted, and putting the old name
        back puts everything back. Stage 3d stored no name, so a rename
        changed nothing then.
    *   While the backend cannot list its instances at start (the helper
        is not running yet), requests to a space that has no running
        instance get `503` `node.at_capacity`, with a message that says
        the backend has not listed its instances yet. Stage 3d answered
        `space.not_deployed` until the listing worked. Nothing is started
        or stopped meanwhile, and the Hub lists again until it works.
    *   A refused rebuild says which backend lacks the protection, in a
        new field `backend` of its detail. It is refused in the same
        cases as before.
    *   The log of an instance the Hub no longer knows, such as one that
        ended before a restart, is read as before. With two backends or
        more it is not: nothing says which backend wrote it.
    *   A deployment refused because the backend lacks a protection it
        requires fails in the Restore phase, before anything is prepared,
        for every kind of content. Stage 3d failed it in the Start phase.
    *   A start refused by the Hub itself (the backend is stopped, or
        lacks a protection) answers with that refusal's code. It is not
        counted as a crash, and the space does not wait as one that keeps
        crashing.
    *   Rows the upgrade leaves without a backend wait for the Hub to
        record one: their instances and runs are left alone, their
        unused environments are kept, and deleting such a space is
        refused with `instance.lost` until then.
*   **Integrations after the probe (stage 4).** An installation without
    `[[backends]]` keeps its integrations, its owners' tokens and its
    secrets, with one exception. Stage 4 withholds external tokens and
    refuses new secrets, integrations and connections while a backend is
    *unprotected*: its probe finds `distinct_identity` missing or partial,
    or `fs_isolation` missing, for instances or for builds. This follows
    what the probe finds, not `isolation.require`. So a Hub whose
    `require` leaves out `distinct_identity` or `fs_isolation`, on a host
    where the probe finds one of them so, loses its integrations at the
    upgrade: the owner's token is refused with
    `safeguards.backend_unprotected` from the first probe on. A host where
    `fs_isolation` is only partial and `distinct_identity` is present
    keeps them. Run `openseat-hub check` with the new program before the
    upgrade: its `safeguards:` section names each backend that would be
    unprotected. Until the probe has run (the helper is not running yet)
    nothing is withheld, and the Hub starts in every case. Stage 3d
    recorded no probe, so nothing from before the upgrade counts as
    decided; from the first probe on, what a probe decided is kept until
    a probe decides it again, also across a restart while the helper is
    down. Deleting secrets, integrations and connections stays allowed.
    Secrets, integrations and connections stored before the probe found
    the backend unprotected are kept, and secrets are still given to
    instances: content there may have read them. The log, `openseat-hub
    check` and `openseat admin status` name the spaces that hold secrets
    and count the integrations and connections; replace them. A test of the
    upgrade shows both cases on a database of migration 16
    (`an_upgrade_keeps_integrations_unless_the_probe_finds_identity_shared`).
*   **The helper's protocol.** The Hub of stage 2b, milestone 3, speaks
    version 2 of the helper's protocol, which names each unit's Hub socket
    directory. The new helper answers a request of version 1 in version 1,
    so a Hub that is not yet restarted keeps working while the helper is
    replaced; such a request cannot name a Hub socket directory. The new
    Hub refuses an old helper, which is why the package restarts the helper
    first. From stage 4 the helper speaks protocol 4, which adds the three
    operations of a move (`space_data_empty`, `hand_over_space`,
    `take_space`); every older operation is still sent and answered in the
    version that has it, so a Hub and a helper one release apart still
    work, and a Hub with an older helper only does not move spaces (its
    message says to upgrade `openseat-helper`). The package also adds
    `/var/lib/openseat/moving` (`openseat:openseat`, 0700), where a space's
    data waits while it moves between backends. From stage 5 the helper
    speaks protocol 5, which adds the trial as root on the data
    directory (`probe_shared`). Upgrade the helper together with the
    Hub. A new Hub with an older helper works as before; only the trial
    is not made, and the Hub warns at each start that it was not, with
    the words "Upgrade the helper together with the Hub".
*   **`hidepid` (stage 4, C124(12)).** From stage 4 the helper reads every
    process of the host before it starts a unit of a space, as it already
    did before a move, a new space or build, and a removal. On a host whose
    `/proc` is mounted with `hidepid=` and `gid=<group>`, it cannot, and
    after the upgrade every start of a space is refused (the message says
    so) until the set-up's step is applied: before the upgrade, run
    `sudo systemctl edit openseat-helper.service` and add
    `[Service]` and `SupplementaryGroups=<group>`, the group of `gid=`.
    With `hidepid=` and no `gid=`, nothing changes: the helper runs with
    group 0, which may see every process. See
    [platforms.md](platforms.md#differences-found-and-what-the-helper-does).
*   **The Hub socket.** Instances that ran before the upgrade were started
    without a Hub socket directory, and get none while they run: they have
    no `OPENSEAT_HUB_SOCKET`. Redeploy a space, or restart its instances, to
    give them one. Instances started after the upgrade keep their socket
    across later restarts of the Hub.
*   **Secret keys.** `openseat-hub rotate-keys`, with the Hub stopped, adds
    a key and encrypts every stored secret, and every value the Hub made for a
    space, again under it. Keep the older
    keys while a backup made before the rotation may be restored.
*   **The configuration and the keys are untouched**: content, owner, mode
    and time of change of every file under `/etc/openseat`, and owner and
    mode of every directory. The package may add a directory there: from
    stage 1, the upgrade adds `/etc/openseat/content-types` (`root:root`,
    0755, empty) for the operator's content types. The test allows only
    directories that the new package's `tmpfiles.d` entry names, with the
    owner and mode it names. The way back leaves that directory, empty;
    the old Hub does not read it.
*   **The new Hub works with the new helper**: a second version of the
    space is deployed after the upgrade and served by a new instance.
*   **Tokens from before the upgrade keep the scopes they had.** A
    release before jobs had no `run` scope, so a publisher's stored token
    deploys but cannot start a run: `openseat run` is refused with
    `auth.forbidden`. Tell publishers to sign in again with
    `openseat login`; the new token has `read`, `deploy` and `run`. A
    token made for a scheduler needs the scope `run:<space>`, which only
    a token of the new release can have. The test sees the refusal, signs
    the local administrator in again with the password of before, and runs
    a job.

*   **Content types of the operator.** The files of
    `/etc/openseat/content-types` are not touched and are loaded again when
    the new Hub starts. A new release may bring a built-in type with the
    name of one of them. That file is then refused, since an operator's
    definition cannot replace a built-in one, and the spaces of that name
    are deployed with the built-in definition from then on. Instances that
    run, and a rollback to an earlier version, keep the plan the version
    was deployed with. `openseat-hub check` with the new program, and
    `openseat content-types reload` after the upgrade, name the file and
    say that the server has spaces of that type. Read the release notes
    for new built-in types before you upgrade; to keep your own
    definition, give it another name and deploy the content as spaces of
    that type. This was tested as a rule of loading
    (`a_file_with_a_builtin_name_is_told_what_became_of_the_spaces_of_that_name`),
    not with two packages.

The socket of the helper, `openseat-helper.socket`, is restarted by an
upgrade, after the helper's service is stopped; a connection made in that
moment is refused and the Hub asks again. The instances are not touched:
each is a transient unit started through systemd, not a process of the
helper's control group, so stopping the helper's service (`KillMode=
control-group`) ends only the helper's own processes. After the upgrade run
`check` as the Hub's user: `sudo -u openseat openseat-hub check`.

With the testing-only `process` backend, instances are children of the Hub;
a restarted Hub adopts those that outlived it, and nothing guarantees that
they do.

If a deployment was in progress when the Hub stopped, it is marked failed
with `deploy.interrupted`. Deploy again. This holds also for one that a
release before the nodes left in progress (its row names the node
`local`, which has no row of members): the first start of the new Hub
ends it.

**An upgrade of the host's system.** An environment is built for the
platform it was built on: the distribution, its version and the
architecture. After an upgrade of the host's system, a space whose
environment was built for the platform before is in the state
`platform_changed`, and none of its instances is started, until it is
deployed again. The new build is a new tree beside the old one (the tree is
never replaced in its place), so what still runs from the old one is not
disturbed (the other spaces of the environment keep the last tree that a
deployment proved until the new one is proved, and move to it then); the old tree is removed by the clean-up a day later, once nothing uses
it: no entry, no run and no instance on the node of the clean-up that runs from
the environment. The first start of the new Hub puts right, once, what
a build of an earlier release left under the bare key of an environment
(`.building-<key>`, `.replaced-<key>`, `.removing-<key>`, and the tree
beside them): the earlier environment is put back and the half tree is
removed. Nothing under a name with a claim number (`<key>.<number>`) is
touched by a start. It is still best to stop the old Hub in good order and
to let a build finish before the upgrade. An
administrator deploys them all again, with their
settings, with one command:

```bash
openseat admin rebuild --all
```

The spaces are taken one after another; each is a deployment of its
active version by the administrator, with the trigger `rebuild`. A space
whose build fails keeps what it had and is listed as `failed`; the cause
is in its deployment's log. The deployment a rebuild names for a space is
found by the order of the ids the Hub gives, which follow the clock: after
a restart of the Hub with its clock set back, it can name the deployment
of a neighbouring rebuild; this only labels the history and decides
nothing. An environment built again in its place is
kept beside it until the new one is finished, and put back if the build
fails, is cancelled, or is cut off by a stop of the Hub. Meanwhile no
instance or run starts from it on this server: such starts wait for the
build. If the earlier environment cannot be put back, the environment is
held until it is: starts and deployments of it are refused, the Hub tries
again without an end, and `openseat admin status` names it (see
[troubleshooting.md](./troubleshooting.md#restorebuild_note_unknown)). A space that follows a branch goes on
following it. A space with an integration attached as `owner` is skipped
unless `--include-owner-integrations` is given, since its owner must
approve it again afterwards. See `openseat admin rebuild` in
[cli.md](./cli.md#openseat-admin).

People may keep the `openseat` client of stage 1 after the Hub is upgraded.
It works without the new commands: it signs in with a password, deploys,
and shows the status and the logs of a space, and deletes it.
`tests/e2e/stage1-client.sh` builds that client from the last commit of
stage 1 and runs those commands against the Hub of the checkout, with the
`process` backend in `subdomain` mode. The `package` job of CI runs it, and
only that run shows it for a given commit. A client of stage 1 cannot read
a Hub in `host` mode (see [host-mode.md](./host-mode.md)).

Upgrade the `openseat` client together with a Hub of stage 3b. A client
of an earlier release cannot read two answers of it, and stops with "the
server's answer could not be read ... the server and this CLI may be of
different releases":

- A list of spaces, or a space, that has no type yet (one made by a
  Connect client before its first deployment, or with `POST /spaces`
  without a type): its `kind` is the empty text, which the older client
  does not know. One such space makes `openseat list` fail as a whole.
- A deployment from a foreign bundle that has no bundle yet: its
  `bundle_id` is `null` while it converts, and stays `null` when its
  conversion failed; its state `converting` and phase `convert` are new
  too. The older client reads a deployment it did not start itself only
  with `openseat deploy --follow <id>`, which fails on such a deployment.

The Hub's answers keep this form; only a client of this release reads them.

Upgrade the `openseat` client together with a Hub of stage 4 as well. A
client of stage 3d cannot read a deployment or a version that a rebuild
made: its `trigger` is `rebuild`, which that client does not know. Such a
version makes `openseat versions` fail with "the server's answer could
not be read", and so does `openseat deploy --follow <id>` for such a
deployment. A client of stage 4 or later reads a trigger, a state or a
protection it does not know and shows it as `unknown`, or leaves the
protection out.

### Podman runs that are going during the upgrade (stage 5, piece 5.2d2)

A Podman run whose container an earlier release made keeps going through
the upgrade, and the new Hub adopts it. Its shim does not read a deadline
file, so the Hub gives it no moving deadline and records it as having
none. If its node is lost, the run is recorded `lost` with
`may_still_run` and is never started again by itself. Runs started after
the upgrade have the deadline.

### Podman instances that are going during the upgrade (stage 5, piece 5.2d3)

A Podman instance whose container an earlier release made keeps going, and
the new Hub adopts it. It has no deadline file, so a space on one node whose
instance was made before the upgrade has no moving deadline on it until the
instance is replaced (a deployment, a restart). Systemd instances are given
theirs in the first round.

### Migrations are recorded by release (stage 5, piece 5.2e2)

One migration (`0034_release`: `schema_migrations.release_serial`, a column
with a constant default, so no table is rewritten). From it on, a database
is refused only when it holds a migration of a release more than one ahead
of the binary, not when it holds any migration the binary does not know.
Nothing changes for one node. See [A rolling upgrade across one
release](#a-rolling-upgrade-across-one-release-stage-5-piece-52e2).

The release before this one does not know the rule: it refuses a database
at schema 34. So stepping onto this release is an upgrade with every node
stopped, as before, not a rolling one, and going back from schema 34 to
the release before is refused: restore the backup taken before the
upgrade. The rolling upgrade begins with the release after this one.

### A space on one node (stage 5, piece 5.2c3)

One migration (`confirm`: a column of the installation's row that records
the confirmation of a second node). The setting `capacity.nodes` (`"any"`
by default, also under `defaults`) and the key `cluster.balancer_cookie` are
new. With one node nothing changes. Before a second node joins an
installation, the second member waits as `joining` with `node.unconfirmed`
until `openseat admin nodes confirm --yes` is run; set `capacity.nodes =
"one"` first on every space whose data cannot be shared between nodes. A
node that is stopped and one that is older than this release must not run
beside a node of it: nodes are compared and a different release is refused
as before. A node that does not hold a space sends a browser to the holder
with a cookie named by `cluster.balancer_cookie` in the `subdomain` mode;
it is not supported behind AWS Elastic Load Balancing or Traefik, whose cookie the Hub cannot set (see [Sticky sessions and scheduled jobs](./cluster.md#sticky-sessions-and-scheduled-jobs)).
The application's own `Set-Cookie` of that name is removed from its
responses.

Nodes are now also compared in `defaults.capacity.nodes` and in the
operator's content type definitions (the name and a digest of each file).
A cluster of an earlier build of this stage that recorded its members without these items
refuses a node of this build, with `node.mismatch`, until the members that
are running are ended: stop every node of such a cluster, then start them
again on the new build. Definition files must be identical on every node,
and a `content-types reload` is refused where the other nodes have others.

### The dashboard stays as it was (FE-37)

An upgrade does not turn the dashboard on. The package copies its example
configuration only when there is no configuration yet, and a configuration
with no `[dashboard]` table keeps the dashboard off, so an installation that
had none still has none, and signing in lands where it did. To turn it on, make
a DNS record for a name beside the Hub's, make sure the certificate in
`server.tls_cert` names it, and add three lines to `hub.toml`:

```toml
[dashboard]
enabled = true
host = "dashboard.<your hub_host>"
```

`openseat-hub check` warns when the certificate does not name the host. A
Kubernetes release turns it on the same way, through `hub.extraConfig`; the
chart never does it for you, because it writes the configuration again at
every upgrade.

### Roles an administrator makes (roles, AC5)

Nothing changes for an installation that makes no role: the six roles keep
their keys and their sets. Four things are new to know before the upgrade.

- A role made by an administrator has a key that is a UUID. An account, a
  group or a rule names a role by that key. The release before must be one
  that reads a role it does not know as no access: install that release on
  every node first (see "Roles" under
  [A rolling upgrade across one release](#a-rolling-upgrade-across-one-release-stage-5-piece-52e2)).
  On such a node an account with a role made here signs in and opens public
  spaces only, and a rule or a group with one gives nothing. While a node of
  an older release is alive, making or changing a role, deleting one with a
  replacement, and changing the role of a group are refused with
  `role.cluster_mixed`; so no such role exists before the last node is
  upgraded.
- A provider's `default_role` is now the name of a server role and may be
  any but `admin`. The values `viewer` and `publisher` of before mean the
  same. A role named by a `default_role` cannot be deleted or renamed
  until the setting is changed. `openseat-hub check` reports a name that
  matches no role.
- A group may hold a server role. `admin` counts only while
  `auth.groups_may_hold_admin` is `true`; the group keeps the role while it
  is `false`, and `openseat-hub check` says so.
- The account manager's acts (create, change, disable, delete, reset a
  password) now need the permission that opens them and are refused for an
  account that holds more than the actor. An administrator holds every
  permission and every reach, so nothing changes for one.

### Token scopes (roles, AC6)

- Tokens made before keep their words (`read`, `deploy`, `run`, `admin`,
  `deploy:<space>`, `run:<space>`) and their meaning.
- The new entries (a permission, or a role) are refused with
  `role.cluster_mixed` until every node runs this release.
- After going back to the release before, a token with a new entry does not
  work at all. A token with only words works.
- The Hub's code for a scope it cannot read is now `token.scope_invalid`.
- An older command line lists a token's words alone.

### Provider setting `fresh_sign_in` (dashboard D2a)

No migration. One rule for which provider may be asked to sign a person in
again: `fresh_sign_in = true` on an `oidc` or `saml` provider. It is off by
default. Before this release, `openseat login --fresh`, `--admin` and the
page for Posit Connect's tokens trusted every linked `oidc` or `saml`
provider. After it, an account whose providers are not set, and that has
no password and no host account, is told that it cannot grant `--admin` or
`--fresh` in the browser. If your administrators sign in only at a
provider, set `fresh_sign_in = true` on it before you upgrade, after you
have tried that it signs a person in again when asked, or they will have to
use `openseat login --password` with a local password. The page for Posit
Connect's tokens now asks for the password again, or a sign-in again at a
provider that is set, in place of a sign-in at most 15 minutes old. A plain
`openseat login` now asks for the password again, or a browser session at
most five minutes old.

### Reviews (dashboard D3a3)

One migration (the twenty-seventh, `reviews`), applied by the Hub at start. A
review row holds the changes the dashboard prepared, with a secret's value
sealed under the Hub's key. Rows are removed an hour after they end. The
migration is not reversible by the Hub itself; to go back, restore the
backup taken before the upgrade. Nothing else changes for a Hub with the
dashboard off.

### Strong reviews (dashboard D3a4)

One migration (the twenty-eighth, `review_proofs`), applied by the Hub at
start. It holds the sign-ins again that a person made at a provider for one
review, for five minutes; rows go with their review. It adds a table and
changes none. Like the others it is not reversible by the Hub itself:
restore the backup taken before the upgrade to go back.

### The note of a change (DB-31)

One migration (the twenty-ninth, `change_note`), applied by the Hub at
start. It adds the nullable column `changes.note`, the words a change says
besides its error (that the owner's approval was not recorded); no row is
rewritten, and a member of the release before, which does not know the
column, goes on beside it. Not reversible by the Hub itself: restore the
backup taken before the upgrade to go back.

### Hooks and notifications (webhooks W1)

One migration (the thirty-first, `hooks`; number 30 is piece 5.2c3's), applied by the Hub at start. It adds the tables `space_hooks` (the
hooks of a space), `space_notify` (a space's notification) and
`notify_outbox` (notifications still to be sent), the column `runs.hook_id`,
and the columns `sources.poll_requested_at` and `sources.early_polled_at`.
Every new column is nullable or has a constant default, so no row is
rewritten and a member of the release before goes on beside it. The new
tables stay empty until a later release uses them. `openseat-hub
rotate-keys` seals the new tables' secrets again, and a database copy and a
backup carry them. Not reversible by the Hub itself: restore the backup
taken before the upgrade to go back.

### Units that are going, and volumes with a hard quota (galaxies GX3)

Every program of an instance, a run or a build is now refused the calls
that change the project of a file: with them it could leave the hard quota
of a volume. The first program of a unit installs this refusal, so a unit
that an earlier helper started goes on without it. While such a unit of a
space is there, the helper starts nothing of that space with a volume that
has a hard quota; the error names the unit and says to restart the space's
instances. Restart them after the upgrade, before you give the space such a
volume. After a restart the old instance finishes its requests, which can
take about five minutes, and until it is gone such a start is refused. A run
ends by itself. Volumes whose quota is only measured, and
spaces without volumes, are not held back. A unit of another space that an
earlier helper started can still charge its own files to a volume, so
restart the instances of every space of the node before the first volume
with a hard quota is used. When `storage.project_ids` is set, the helper
names the units that are left in a warning at each of its starts:
`sudo journalctl -u openseat-helper.service`.

The program `/usr/lib/openseat/openseat-helper` now has mode 0711: everybody
may run it and only root may read it. The package sets this. If you install
the program by other means, set the same mode: the helper starts no unit
with a volume of a hard quota while others than root may read its program,
and the error says so.

### Galaxies in a cluster

[Galaxies](./galaxies.md) come with this release, which has serial 2. The
upgrade makes no galaxy, and every space stays its owner's. With one node
there is nothing to do. With more than one, follow these rules.

1.  **An installation that may have a first build of serial 1 is not upgraded
    one node at a time.** Such a build fails on a space that a galaxy owns.
    If you cannot be sure that every node knows galaxies, stop all nodes,
    take a backup, upgrade every node, and start them.
2.  **Upgrade every node before you use galaxies.** While a node of the older
    release is in the cluster, no galaxy is made, no space goes into one, and
    no role for galaxies is made or changed. The answer is
    [`galaxy.cluster_mixed`](./troubleshooting.md#galaxycluster_mixed) or
    [`role.cluster_mixed`](./troubleshooting.md#rolecluster_mixed).
3.  **When there is a galaxy, never start a node of the older release again.**
    The Hub does not prevent it. Such a node does not know what a person may
    do in a galaxy, so it can let somebody reset the password of an account,
    or change a group, who may not. It can also give a space or an alias a
    name that is kept for the galaxy. `openseat-hub check` prints a line
    `names: WARNING:` for each such name.
4.  **The way back is the backup** from before the upgrade. Everything made
    since is lost with it, galaxies included.

If a node of the older release runs beside galaxies nevertheless:

*   It answers a galaxy's space with `503`
    [`node.space_elsewhere`](./troubleshooting.md#nodespace_elsewhere). The
    other nodes serve the space.
*   When a space is given to a galaxy, it stops its instances of the space
    and closes their WebSockets, within a few seconds.
*   A run of the space that it finds at its start is left as it is. A drain
    does not wait for it, and the deadline does not stop it.
*   It refuses a change that is made on the Access tab of the dashboard
    (`request.invalid`), because it does not know the field `revision`.

Stop that node, upgrade it, and start it again.

### Look at the linked identities once

Until now, whoever held `server.users.manage` could link an identity of a
sign-in provider to an account without holding what the provider's groups
give. The person was put into those groups at the next sign-in. Now the link
is refused unless whoever makes it could give those roles too (see
[sign-in.md](./sign-in.md#linking-needs-what-the-groups-give)). Links from
before stay.

If your Hub ran before this release, has a provider with a `group_map`, and
somebody other than an administrator held `server.users.manage`, look once at
who linked what. The events are `user.identity_linked`; the `detail` names
the account, the provider and the subject, and `actor_id` is the account that
made the link. On PostgreSQL:

```sql
SELECT created_at, actor_id, detail FROM events
WHERE kind = 'user.identity_linked' ORDER BY created_at;
```

Remove a link that should not be there with `openseat admin users unlink`.
Now that takes the account out of the provider's groups as well. It did not
before, so accounts may be left in a provider's group without an identity
there. This lists them:

```sql
SELECT u.name AS account, g.name AS group_name, g.source AS provider
FROM group_members m
JOIN groups g ON g.id = m.group_id
JOIN users u ON u.id = m.user_id
WHERE g.source <> 'local'
  AND NOT EXISTS (SELECT 1 FROM identities i
                  WHERE i.user_id = m.user_id AND i.provider = g.source)
ORDER BY 1, 2;
```

A provider's group is not changed by hand. Link the account to its identity
and let the person sign in, or delete the group: the next sign-in that needs
it makes it again, but the rules and roles that named it are gone. On SQLite,
run the same queries on a copy of the database.

### Uploaded programs (RS6)

Nothing changes for an installation that does nothing: `rust.allow_binary` is
`false`, and no uploaded program is taken while it is. The new permission
`space.deploy_binary` is in the space role `owner`, which administrators have
in every space, and the token words `deploy` and `deploy:<space>` cover it. The
role `collaborator` does not hold it, and a role that an administrator made is
not changed. To take finished programs:

1.  Upgrade every node first. While a node of an older release is alive,
    a deployment of an uploaded program is refused with
    [`plan.cluster_mixed`](./troubleshooting.md#plancluster_mixed). A role
    that gains `space.deploy_binary`, and a token entry that names it, are
    refused with [`role.cluster_mixed`](./troubleshooting.md#rolecluster_mixed).
2.  Know who may upload the moment the switch is on, without a further step:
    every owner of a space, in that space, and every administrator, in every
    space. So may every token that such an account made before with the word
    `deploy` or `admin`, with `deploy:<space>` in that space, or with an entry
    that names the role `owner`. The roles `owner` and `admin` cannot be
    edited. To narrow this, before you go on:

    *   Give people who are `owner` by an access rule a space role that you
        make, with `space.deploy` and without `space.deploy_binary`, or
        `collaborator`.
    *   Whoever created a space owns it whatever the rules say, and so may
        upload. A role beside it takes nothing away, and a server role that
        may create spaces cannot be given a narrower reach. Only a server role
        without `server.spaces.create`, whose reach is a space role without
        `space.deploy_binary`, holds such an account back.
    *   Replace such tokens with ones that have the entries
        `space.deploy:<space>`, `space.logs.read:<space>` and
        `space.deployments.read:<space>`. This narrows the token, not the
        account.
3.  Then write [`[rust]`](./configuration.md#rust) with `allow_binary = true`.
    In a cluster this needs every node stopped once: see
    [Changing the table `[rust]`](./cluster.md#changing-the-table-rust). An
    older release does not know the table and does not start with it, so take
    it out of the configuration before you go back.
4.  Only for people who are not owners: give them a space role that holds
    `space.deploy` and `space.deploy_binary`.

After an upgrade of the host's system a space that serves an uploaded program
needs a rebuild, as others do. While the switch is off that rebuild is refused,
so the space may stay down until the switch is on again or its source is
deployed. `openseat-hub check` names these spaces.

### Deployments that change a database (Elixir)

A deployment of an `elixir` space with `[runtime] migrate` has a state that
releases before this one do not know: `migrating`.

*   **The CLI.** An older `openseat` cannot read such a deployment. While the
    migration runs, `openseat deploy` and the commands that show deployments
    end with an error about the answer. The deployment goes on. Upgrade the
    CLI together with the Hub.
*   **A cluster.** During a rolling upgrade a member of the older release
    cannot read a deployment that is `migrating`, nor the run of a migration.
    Until the migration is over it starts no run of any space, and it cannot
    list the runs of the migrated space at all. It does not know the content type `elixir` either, so
    it cannot deploy such a space. Do not deploy a space that migrates until
    every member runs the new release.

### The versions of Elixir and Erlang/OTP

A version of an Elixir space keeps both, as the text `1.18.4 (Erlang/OTP
27.3.4)` where only `1.18.4` stood before. No migration is needed, and
versions made before stay as they are: they show no version of Erlang/OTP. A
node of the release before shows the text as it is, in `interpreter_version`.
The API gives them apart, in the new kind `elixir` of a version's `program`; a
client that does not know the kind goes on with `interpreter_version`.

## A rolling upgrade across one release (stage 5, piece 5.2e2)

A cluster is upgraded one node at a time, and across one release only:
the release before and the release after serve together for as long as
the upgrade takes, and no more than that. Every binary carries a **serial
number**, raised by one in each release that the rule counts; each node
records it (`openseat admin nodes` shows the release of each member), and
each migration is recorded in the database with the serial of the release
that added it. Two releases are "one away" when their serials differ by
one.

The guarantee starts with the release after the one that brought it. This
release is the first that records a release with each migration, so the
release before it, which refuses a database at schema 34, cannot be a
neighbour in a rolling upgrade: stop every node, take a backup, and start
the new release. The tests stand in for the release before with a build of
this tree made with a lowered serial (`test-serial`, never a release); they
show what the rules do between two releases that have them, not an
upgrade from a published release.

The rules:

*   A node does not join while a member that is not ended is more than one
    serial away from it, behind or ahead. The Hub ends at the start with
    `node.mismatch`, and no member is made.
*   A node refuses a database only when it holds a migration that a
    release **more than one ahead** of it added. A node of the release
    before that restarts after the first node of the new release has
    migrated finds migrations it does not know, added by the release after
    it, and starts. Those migrations only add (a column that is nullable
    or has a constant default, a table, an index), so the release before
    still works; for one release it reads a column it does not know as
    absent.
*   A row that holds JSON and was written by the new release keeps the
    fields the release before has no name for when that release changes
    the row. What a request, the project file or the configuration says is
    still refused when it has an unknown field; only what is stored and
    written again keeps them. A version whose plan, settings or parameter
    declarations the node does not understand is not run by it.
*   The migrations run while the nodes of the release before serve: each
    statement waits for a short time only and is tried again, none
    rewrites a table, and none keeps `nodes`, `node_beats` or `leases`
    locked longer than a heartbeat.

**Roles.** This release reads a role it does not know, which a newer
release made, as no access. The account still signs in, but it holds no
server permission. An account with an unknown server role opens no space
at all: not its own spaces, not spaces granted to it by a known rule, and
not spaces visible to all users. Only public spaces open, as for a
visitor. A rule with an unknown role gives nothing. Following a Git
source that such an account set up stops for good (`owner_lost_access`),
and only that owner can turn it on again. A rebuild that such an account
started is ended, and its remaining spaces are skipped. Each such role is
logged once, as `role.unknown_key`. The first release that reads an
unknown role this way must be on every node before one that lets
administrators define roles is installed.

Each node reads the roles at start and checks the access revision every two
seconds. A change of a role reaches every node within five seconds. When the
database does not answer, a node uses the roles it read last until
`access.max_stale`.

Migration 39 adds the roles: the table `roles` with the six roles of
today, the table `access_revision`, and the column `groups.server_role`.
It changes no row of `users`, `access_rules` or `tokens`. A member of the
release before, which reads a role it does not know as no access, runs
beside it. To go back further, restore the backup taken before the
upgrade.

Migration 40 adds the schema of galaxies, and is the first of a release
with serial 2: the tables `galaxies`, `galaxy_members`, `galaxy_volumes`,
`volume_mounts` and `space_offers`; the columns `spaces.galaxy_id`,
`access_rules.galaxy_bound`, `grants.owner_kind`, `grants.control_revision`,
`space_notify.owner_kind` and `roles.space_role`; and four galaxy roles.
`spaces.owner_id` may be empty from now on, and each space has exactly one
owner, an account or a galaxy. No row of a space, a rule, a grant or a
notification changes its meaning: each stays an account's. On SQLite the
table `spaces` is written again, so keep free disk space of about the size
of that table for the upgrade.

Migration 41 adds the table `volume_former_users`: the spaces whose mount of
a volume ended while instances of them may still run with it. It changes no
row of another table. `db copy` copies it and gives each row the time of the
copy, so such a volume takes no other writer for an hour after it. No release has migration 40
without migration 41. A build from between the two writes no rows to the
table: when it ends a mount, another node may allow a second writer too
early. Do not run such a build beside this release; stop all of its nodes
first.

Migration 42 adds the table `space_generated_values`: values that the Hub
makes for a space itself, such as the `SECRET_KEY_BASE` of a Phoenix
application, sealed with the keys in `keys_dir`. It changes no row of another
table. The first deployment of a space of the type `elixir` makes its value;
without such a space the table stays empty. `db copy` and a backup carry it,
`rotate-keys` seals its values again, and a value goes with its space. A build
without this migration runs beside this one, but does not know the table. It
can delete a space that has such a value, and the value goes too. Its
`rotate-keys` leaves these values under the older key, and its `db copy`
refuses the database: do these two with this release.

Migration 43 adds the table `cargo_cache_generations`: for each space, how
often its cache of Rust builds was emptied. It stays empty until somebody clears
one. It changes no row of another table. `db copy` and a
backup carry it, and a row goes with its space. A build without this migration
runs beside this one and can delete a space that has a row, but its `db copy`
refuses the database: do that with this release.

The cache itself ([`[cache]`](./configuration.md#cache)) is off unless
`strategy = "curated"` is set. Set it when every node runs this release, and on all
of them: one of the release before refuses the value at start, and the nodes of a
cluster must agree: change it as
[the table `[rust]`](./cluster.md#changing-the-table-rust). In the time between, `openseat cache clear` needs a Hub of
this release, and `openseat deploy --clean-build` is refused by an older one.

Before you turn it on:

*   Upgrade `openseat-helper` together with the Hub, on every node. With an older
    helper a Rust build runs without the cache, and its log says so.
*   Tell the people who sign in through a provider (OIDC or SAML) to run
    `openseat login` once more. The token they have may not say that a person
    signed in. It goes on working, but what their builds compile is not kept, and
    the log of such a deployment says so. A sign-in in the browser needs nothing.
*   Leave room for `cache.max_size` (20 GiB) on the disk of the data directory.

The first Rust deployment after the change compiles everything, also of source
that did not change. Without the cache every environment of before is used
again, of every kind.

A build of serial 1 can run beside this release only if it knows that a
space may have an owner other than an account. The first builds of serial 1
do not. What to do about them, and what the other builds of serial 1 do with
a galaxy's space, is in [Galaxies in a cluster](#galaxies-in-a-cluster).

To upgrade:

1.  Take a backup, and run the new binary's `openseat-hub check --upgrade`
    on one node, with the configuration of the cluster:

    ```bash
    openseat-hub check --upgrade --config /etc/openseat/hub.toml
    ```

    It changes nothing and says, from what the database records:
    whether this binary could join the cluster as it is (the serial of each
    member that is not ended), whether the database holds migrations it
    does not know and whether they are too new, and which migrations a
    start would apply. It exits with a failure when the answer is that the
    binary would not join or would not start.
2.  Drain the first node (`openseat admin nodes drain`, see
    [Draining a node](./cluster.md#draining-a-node)), wait for it to be
    empty (`openseat admin nodes` says what a node that does not get empty
    waits for), install the new release and start it. It applies the migrations
    of its release, under the migration lock, beside the nodes that still
    serve.
3.  Repeat for each node, one at a time. Do not start a release more than
    one ahead of any node that is still running: `check --upgrade` on that
    node's binary says so first, and the Hub would be refused at the start.
4.  A node of the release before that is restarted meanwhile, for any
    reason, starts and serves.

Going on to a second release before every node runs the first is the one
thing not to do: upgrade every node to release N+1 before any to N+2.

## Moving to PostgreSQL

An installation on SQLite moves to PostgreSQL with `openseat-hub db copy`
([postgres.md](./postgres.md#moving-from-sqlite) says what it checks).
The move, step by step:

1.  Prepare the server, the role, the schema and the password file
    ([postgres.md](./postgres.md#preparing-the-server)).
2.  Upgrade to this release and start the Hub once on SQLite, so that its
    database has this release's migrations; `db copy` refuses a database
    at another schema version.
3.  Take a backup, as above.
4.  Write the new configuration: a copy of `hub.toml` with a `[database]`
    table of `kind = "postgres"`. Keep `server.data_dir` and
    `server.keys_dir`: the secrets are sealed by those keys, and the data
    directory holds the bundles and the installation's id.
5.  Stop the Hub, and copy:

    ```bash
    sudo systemctl stop openseat-hub
    sudo -u openseat openseat-hub db copy --config /etc/openseat/hub.toml \
        --to /etc/openseat/hub-postgres.toml
    ```

    It prints the number of tables and rows copied, and writes
    `<data_dir>/database_moved`: `pending` before it commits, `final`
    after. When it says that the answer to its commit was lost, or it was
    stopped before it ended, run the same command again: it reads the
    target and settles the marker.
6.  Put the new configuration in place of the old one, check it, and
    start the Hub:

    ```bash
    sudo mv /etc/openseat/hub.toml /etc/openseat/hub-sqlite.toml
    sudo mv /etc/openseat/hub-postgres.toml /etc/openseat/hub.toml
    sudo -u openseat openseat-hub check --config /etc/openseat/hub.toml
    sudo systemctl start openseat-hub
    ```

Every space is served as before, without a deployment: its versions,
settings, secrets, outputs and runs are in PostgreSQL, and its bundles
and data stay in the data directory. Instances that ran when the Hub
stopped are adopted as at any restart.

From now on the SQLite database is no longer the installation's. While
`database_moved` exists, a Hub, `backup` and `rotate-keys` with the old
configuration refuse with `storage.database_moved`: a Hub started on the
old file would split the installation in two. A pending marker refuses
in the same way, until `db copy` or the Hub on PostgreSQL settles it.

**The way back.** Until the Hub has started on PostgreSQL, go back by
putting the old configuration in place again and removing
`<data_dir>/database_moved`: the SQLite file is as it was. Once the Hub
has written to PostgreSQL, copy the installation back with `db copy`
from the PostgreSQL configuration to the SQLite one, into a new SQLite
file: move the old `hub.db` aside first, with its side files. Nothing
written on PostgreSQL is lost. The copy back marks the PostgreSQL
database as left before it puts the SQLite file in place, so that no Hub,
from any host, starts on it again; a
later move to PostgreSQL goes into a new schema.
[postgres.md](./postgres.md#back-to-sqlite) gives the steps and what the
copy back refuses. Back up
a Hub on PostgreSQL as [postgres.md](./postgres.md#backup-and-restore)
says.

`tests/e2e/upgrade.sh` moves the upgraded installation this way when the
run names a PostgreSQL server, and checks that every space is served.

## Containers

An upgrade to a package with the `podman` kind changes nothing for an
installation without a `podman` backend. The package gains two files,
`/usr/lib/openseat/shim` and `/usr/lib/openseat/seccomp.json`, and no
user, group, directory or mode. The host set-up of that backend is a
separate step that root runs only when it wants the backend
([podman.md](./podman.md)). When a new release changes the set-up, its
version (`/etc/openseat/podman-setup`) changes: print the set-up again and
run it; it keeps what is already right. Version 2 adds the directory of
the volumes of galaxies. A host with version 1 goes on as before without
volumes, and the Hub says so with the command that upgrades it. For volumes,
set `storage.volumes_dir` to a directory outside the Hub's data directory
first, then print and run the set-up again. Apps that run go on, in the
containers they have. An older
release refuses a host with version 2; the way back is in
[podman.md](./podman.md#volumes).

## If the upgrade fails

The Hub refuses to start on a data directory written by a newer release: the
message says that `layout_version` is higher than this release knows. It
also refuses a database with a newer schema. To go back to the old release:

1.  Stop the Hub.
2.  Install the old package. `apt-get` asks for `--allow-downgrades`.
3.  Restore the backup taken before the upgrade, as above.
4.  Start the Hub.

```bash
sudo systemctl stop openseat-hub
sudo apt-get install -y --allow-downgrades ./openseat-hub_0.1.0_amd64.deb
```

Go back only when `podman-runs` in the data directory is empty. It
holds the `podman` kind's note of each run that is going, and of each
run that is over and not removed yet. The note has a field that an
earlier release does not know, and that release refuses a note it
cannot read: such a run is not decided until its time limit has
passed, and its removal and its space's removal fail until the run's
directory under `podman-runs` is removed by hand.

Installing the old package does not start a Hub that was stopped. The test
does these four steps and then requires that the old Hub serves the space
with the version that was active when the backup was taken, that the client
signed in before the backup is still signed in, and that no instance is
served from that the restored database does not know.

A database that a newer release migrated is not migrated back. That is why
the backup comes first. Going back without restoring is supported only to a
release with the same schema number.

**Custom domains (stage 2b).** A Hub of stage 2a, and an `openseat` client
of stage 2a, do not know an address of the kind `domain`. The client fails
to list the addresses of a space that has one; the Hub fails on such a row.
Before going back to stage 2a with a database in which custom domains were
used, in any way other than restoring the backup taken before the upgrade,
set the primary address of each such space back to its name and remove
every custom domain. A client of stage 2b or later reads a kind it does not
know and shows it by its word ([custom-domains.md](./custom-domains.md)).

**Schedules (stage 3a).** A Hub of an earlier release refuses the settings
of a space that hold `[job] schedule`, `timezone` or `missed`, and the
ninth migration is not undone. Go back only by restoring the backup taken
before the upgrade; schedules set since then are lost with it.
