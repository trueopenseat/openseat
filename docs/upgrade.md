# Upgrading, backup and restore

## Status

No release has been made, so no upgrade between releases has been done. This
page describes what the code does. `openseat-hub backup` was run against a
running Hub for this guide. A restore from that backup, and an upgrade, were
not carried out.

## What the Hub keeps, and where

| What | Where | In `openseat-hub backup` |
| --- | --- | --- |
| The database: users, spaces, versions, settings, sealed secrets, events | `<data_dir>/hub.db` | yes |
| The keys: one signs tokens and sessions, one seals secrets | `<keys_dir>/` | yes |
| The layout version of the data directory | `<data_dir>/layout_version` | yes |
| Bundles, unpacked, read-only | `<data_dir>/bundles/` | no |
| Each space's writable data directory | `<data_dir>/spaces/<space id>/data/` | no |
| Environments | `<data_dir>/envs/` | no; built again on demand |
| Logs of instances, builds and deployments | `<data_dir>/logs/` | no |

Without the keys, the database's secrets cannot be read and every session
and token is invalid. Keep a backup's `keys/` as secret as the originals.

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
rsync -a /var/lib/openseat/bundles /var/lib/openseat/spaces /var/backups/openseat/2026-12-01/
```

## Restore

1.  Stop the Hub.
2.  Put `hub.db` back as `<data_dir>/hub.db`. Remove `hub.db-wal` and
    `hub.db-shm` beside it if they exist: they belong to the old database.
3.  Put the key files back into `<keys_dir>`.
4.  Put `layout_version` back as `<data_dir>/layout_version`.
5.  Put `bundles/` and `spaces/` back under `<data_dir>`.
6.  Start the Hub.

Environments that are missing are built again when they are needed.

Step 2's removal of the two side files is not printed by the backup command.
It follows from how SQLite works and has not been exercised here.

## Upgrade

1.  Take a backup, as above.
2.  Install the new binaries.
3.  Restart the Hub.

At start the new Hub applies its database migrations. It adopts the instances
that are still running. With the `systemd` backend, instances are units of
their own and are meant to keep serving across a restart of the Hub. With
the testing-only `process` backend, instances are children of the Hub; a
restarted Hub adopts those that outlived it, and nothing guarantees that
they do.

If a deployment was in progress when the Hub stopped, it is marked failed
with `deploy.interrupted`. Deploy again.

## If the upgrade fails

The Hub refuses to start on a data directory written by a newer release: the
message says that `layout_version` is higher than this release knows. To go
back to the old release:

1.  Stop the Hub.
2.  Install the old binaries.
3.  Restore the backup taken before the upgrade, as above.
4.  Start the Hub.

A database that a newer release migrated is not migrated back. That is why
the backup comes first.
