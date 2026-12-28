//! The Hub's database: SQLite in the data directory, or PostgreSQL as
//! `[database]` says (stage 5, pieces 5.1-C2 and its review, C44, C56).
//!
//! On PostgreSQL a Hub opens in the order of C44: it connects and checks
//! the server; migrates the schema only when it has no table yet, after
//! it compared the data directory's installation id with the new schema;
//! takes the `hub` lease, waiting up to [`START_WAIT`] for another Hub's
//! (or a `db copy`'s) to run out; then reads what the database says of
//! its installation and compares it with the data directory's, before
//! anything is migrated; and only then applies further migrations, so
//! that a newer release started beside a running Hub never migrates under
//! it.
//!
//! The lease is renewed from the moment it is taken, every
//! [`RENEW_EVERY`] for [`LEASE_TTL`], also while the Hub migrates and
//! while a command works (C56). The store sends no write once
//! [`STOP_WORK_AFTER`] has passed since the last renewal that succeeded
//! was sent: the Hub then starts no work and answers writes `503`, and its
//! apps and jobs keep running. It keeps asking, and carries on once the
//! lease is renewed, also after it ran out. Only a Hub that finds another
//! holder leaves, at once, with `storage.database_in_use`. On SQLite the
//! lock on the file does the same, and nothing is renewed.
//!
//! Every Hub also checks its data directory: while `database_moved` exists
//! a Hub configured for SQLite refuses to start (C48), and the file
//! `installation_id` must hold the database's installation id. It is
//! written at the first start where it is absent; a database upgraded to
//! the migration that makes the id takes the data directory's (C56).

use openseat_store::model::InstallationPeek;
use openseat_store::repo::StoreError;
use openseat_store::sqlite::SqliteStore;
use openseat_store::{DatabaseKind, HubHold, HubStore, LeaseTiming, lease_clock};
use openseat_types::ErrorCode;
use openseat_types::config::{self, HubConfig};
use openseat_types::paths::Layout;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long the `hub` lease lasts without a renewal (C44).
pub const LEASE_TTL: Duration = Duration::from_secs(30);
/// How often the lease is renewed.
pub const RENEW_EVERY: Duration = Duration::from_secs(10);
/// After how long since the last renewal that succeeded was sent the
/// store sends no write, and the Hub starts no work (C56).
pub const STOP_WORK_AFTER: Duration = Duration::from_secs(20);
/// The longest one renewal waits for its answer; one cut off drops its
/// connection (C56).
pub const RENEW_LIMIT: Duration = Duration::from_secs(5);
/// How often a renewal that failed is tried again.
const RETRY_EVERY: Duration = Duration::from_secs(1);
/// How long a starting Hub waits for another's lease to run out.
pub const START_WAIT: Duration = Duration::from_secs(35);

/// The marker `db copy` leaves in the data directory of an installation
/// that moved to PostgreSQL (C48).
pub const MOVED_MARKER: &str = "database_moved";
/// The file in the data directory that holds the installation's id.
pub const INSTALLATION_FILE: &str = "installation_id";

/// How the Hub holds the `hub` lease (C44, C56).
pub fn lease_timing() -> LeaseTiming {
    LeaseTiming {
        ttl: LEASE_TTL,
        writes_for: STOP_WORK_AFTER,
        answer_within: RENEW_LIMIT,
    }
}

/// A database opened for one process, with the hold that makes it this
/// process's, renewed in the background from the moment it was taken.
pub struct Opened {
    pub store: HubStore,
    pub holding: Arc<Holding>,
}

impl Opened {
    /// Gives the hold up and closes the store: the end of a command.
    pub async fn finish(self) {
        self.holding.release(false).await;
        self.store.close().await;
    }
}

/// Opens the database for a command that needs it alone (`rotate-keys`,
/// `backend open`, `backend assign`): it refuses at once while a Hub
/// holds the database (`storage.database_in_use`), and holds it itself
/// until [`Opened::finish`] (C44). On PostgreSQL every node of the
/// cluster counts: a node whose heartbeat is fresh, and a node that went
/// silent less than the wait of `[cluster]` ago, keep the command out,
/// and the refusal names them or says how long is left (C106).
pub async fn open_for_command(config: &HubConfig, command: &str) -> Result<Opened, String> {
    let layout = crate::config::layout(config);
    open_as(config, &layout, &holder(command), Duration::ZERO, false)
        .await
        .map_err(|e| format!("{e}\n`{command}`: {RUN_ALONE}"))
}

/// What a command that needs the database alone tells its operator when
/// it is refused.
pub const RUN_ALONE: &str = "run it while the Hub service is stopped on every node of this \
     database. A node that was killed or cut off is waited for: `cluster.run_grace` and a \
     margin after its last heartbeat";

/// A refusal with its code, as every start refusal is written.
fn with_code(message: impl std::fmt::Display, code: ErrorCode) -> String {
    format!("{message} ({})", code.as_str())
}

/// The message of a store that cannot be opened, with the code that fits
/// it. The text of the store's error names no secret (P5).
pub fn store_refusal(e: &StoreError) -> String {
    use openseat_store::repo::composed_cause;
    // The whole text, which can hold the driver's, the server's or
    // SQLite's own words, goes to the log; what is printed is the store's
    // composed cause (C58(3), C59(5)).
    tracing::warn!("{e}");
    match e {
        StoreError::Unsupported(why) => with_code(
            format!("the database cannot be used: {}", composed_cause(why)),
            ErrorCode::StorageDatabaseUnsupported,
        ),
        StoreError::HeldElsewhere(why) => with_code(
            format!("the database is in use: {}", composed_cause(why)),
            ErrorCode::StorageDatabaseInUse,
        ),
        StoreError::Unavailable(why) => with_code(
            format!("the database is unavailable: {}", composed_cause(why)),
            ErrorCode::StorageDatabaseUnavailable,
        ),
        other => with_code(other, ErrorCode::StorageDatabaseUnavailable),
    }
}

/// The holder written into the `hub` lease: what it is, its process and
/// its host, so that `check` can say who holds the database.
pub fn holder(what: &str) -> String {
    let host = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    format!("{what} pid {} on {host}", std::process::id())
}

/// The `system_identifier` of the PostgreSQL server `config` names, for the
/// id of the copy of the state that Hubs outside the cluster share (6.4-J).
/// Read before the Hub's lock is taken, on a connection of its own that
/// changes nothing. A role that may not call `pg_control_system()` is
/// refused with the grant it needs: a copy that is told apart by name alone
/// would take a restored database for the same one.
#[cfg(feature = "postgres")]
pub async fn system_identifier(config: &HubConfig) -> Result<String, String> {
    use openseat_store::postgres::{Migrations, PgStore};
    let settings =
        crate::environment::pg_settings(&config.database, rustix::process::geteuid().as_raw())?;
    let store = PgStore::open_with(&settings, crate::state::now_ms(), Migrations::None)
        .await
        .map_err(|e| store_refusal(&e))?;
    let found = store.system_identifier().await;
    store.close().await;
    found.map_err(|e| {
        format!(
            "the PostgreSQL server's system identifier cannot be read ({e}): a Hub outside the \
             cluster tells the copies of its database apart by it, so that a database restored \
             under the same name is not taken for the same one. The Hub's role needs `GRANT \
             EXECUTE ON FUNCTION pg_control_system() TO <the role>` (members of `pg_monitor` \
             have it)"
        )
    })
}

#[cfg(not(feature = "postgres"))]
pub async fn system_identifier(_config: &HubConfig) -> Result<String, String> {
    Err("this build of the Hub was made without PostgreSQL".to_owned())
}

/// Refuses a database that does not record that the installation's Hubs
/// take `hub.lock` (migration 38; stage 6, C94), for a Hub outside the
/// cluster: such a database was made or left by a Hub that takes no lock.
pub async fn refuse_without_hub_lock(store: &HubStore) -> Result<(), String> {
    match store.hub_lock_recorded().await {
        Ok(true) => Ok(()),
        Ok(false) => Err(HUB_LOCK_MISSING.to_owned()),
        Err(e) => Err(format!("{HUB_LOCK_MISSING} ({e})")),
    }
}

/// What a Hub outside the cluster says of a database without the record
/// of `hub.lock`.
pub const HUB_LOCK_MISSING: &str = "the database does not record that the installation's Hubs \
     take hub.lock (migration 38): a Hub outside the cluster does not migrate it and does not \
     start on it. Move the installation between the modes by the documented procedure: every \
     Hub of the installation must be of release 6.4-D or later, and the Hub inside the cluster \
     makes the migration (C94)";

/// Refuses, before anything is migrated, a database that has tables and
/// has not the migration that records `hub.lock` (38), for a Hub outside
/// the cluster (C94): migrating it from outside would have the Hubs of the
/// installation take a lock that the Hub inside the cluster, which is
/// still running, does not know of. A new database is migrated as always.
fn refuse_before_hub_lock(config: &HubConfig, peek: &InstallationPeek) -> Result<(), String> {
    let recorded = peek
        .schema
        .is_some_and(|newest| newest >= openseat_store::releases::HUB_LOCK_MIGRATION);
    if config.kubernetes_outside() && peek.tables && !recorded {
        let at = peek
            .schema
            .map_or("without a record of migrations".to_owned(), |n| {
                format!("at schema {n}")
            });
        return Err(format!("the database is {at}: {HUB_LOCK_MISSING}"));
    }
    Ok(())
}

/// Opens the database `config` names, as one process may: on SQLite with
/// the lock on its file, on PostgreSQL in the order of C44 with the `hub`
/// lease, waiting up to `wait` for another holder's to run out. The data
/// directory is checked before anything is migrated (C48, C56). `holder`
/// names this process in the lease. A starting Hub settles a pending
/// marker of an earlier `db copy` (C61(8)).
pub async fn open(
    config: &HubConfig,
    layout: &Layout,
    holder: &str,
    wait: Duration,
) -> Result<Opened, String> {
    open_as(config, layout, holder, wait, true).await
}

/// [`open`], for a Hub (`settles`) or for a command, which refuses a
/// pending marker rather than settling it (C61(8), C62(3)).
pub(crate) async fn open_as(
    config: &HubConfig,
    layout: &Layout,
    holder: &str,
    wait: Duration,
    settles: bool,
) -> Result<Opened, String> {
    let now = crate::state::now_ms();
    let data_dir = layout.data_dir();
    // A Hub is a member of its database's cluster (stage 5, piece 5.2a2).
    // Before anything else it takes the lock in its runtime directory,
    // which it holds for its life (C93). A command takes none (C112).
    let joining = if settles {
        let name = crate::membership::node_name(config)?;
        let lock = crate::membership::RuntimeLock::take(layout).map_err(|e| e.message())?;
        Some(Joining {
            name,
            lock,
            wait,
            layout: layout.clone(),
        })
    } else {
        None
    };
    let opened = match config.database.kind {
        config::DatabaseKind::Sqlite => {
            // A Hub does not start on a network mount that keeps locks
            // locally, and warns on any other network mount (C76). A
            // command is not refused: `db copy` must be able to leave.
            if settles {
                crate::shared::sqlite_start(&layout.database())?;
                // A Hub pod's file is kept to its pod by the cluster, or
                // the configuration accepts the risk (stage 6, C33 (e));
                // a Hub outside the cluster is no pod (C89).
                crate::shared::sqlite_pod_start(
                    config.kubernetes_outside(),
                    &layout.database(),
                    config.kubernetes.accept_shared_volume_risk,
                )
                .await?;
            }
            refuse_moved(data_dir)?;
            let kept = read_kept(data_dir)?;
            let path = layout.database();
            let peek = SqliteStore::peek_installation(&path)
                .await
                .map_err(|e| store_refusal(&e))?;
            let adopt = compare_installation(kept.as_deref(), &peek, data_dir)?;
            // C94: read before anything is migrated.
            refuse_before_hub_lock(config, &peek)?;
            // The store's composed cause, not SQLite's own words (C61(9)).
            let store = SqliteStore::open_adopting(&path, now, adopt.as_deref())
                .await
                .map_err(|e| {
                    format!(
                        "{}. If a Hub is running on this data directory, stop it first.",
                        store_refusal(&e)
                    )
                })?;
            // Again under the lock: a `db copy` that held it until its
            // marker was written is over now (C59(1)).
            if let Err(why) = refuse_moved(data_dir) {
                store.close().await;
                return Err(why);
            }
            let store = HubStore::from(store);
            match joining {
                // The lock on the file lets one Hub in, and is the proof
                // that every earlier process has ended: the Hub succeeds
                // the row of its name that is not ended.
                Some(joining) => match joining.join(&store, config).await {
                    Ok(membership) => Opened {
                        store: membership.following(),
                        holding: Holding::of_member(membership),
                    },
                    Err(why) => {
                        store.close().await;
                        return Err(why);
                    }
                },
                None => Opened {
                    store,
                    holding: Holding::start(DatabaseKind::Sqlite, HubHold::File),
                },
            }
        }
        config::DatabaseKind::Postgres => {
            open_postgres(config, layout, holder, wait, now, joining).await?
        }
    };
    if let Err(why) = keep_installation(&opened.store, data_dir).await {
        opened.finish().await;
        return Err(why);
    }
    if let Some(membership) = opened.holding.member() {
        // The checks of the shared directory (§3, piece 5.2b1) come
        // first (C146): a node whose own mount is wrong, or which is on
        // another directory than the cluster's, is told that before it
        // is compared with the cluster. A node that fails one stays
        // `joining`, and the start is refused with `node.filesystem`.
        if let Err(refusal) = membership.check_shared().await {
            // The row is not ended: the node stays `joining`.
            membership.stay_joining(&refusal).await;
            opened.finish().await;
            return Err(refusal.text());
        }
        // The likeness of §6 (piece 5.2b3): a node that differs from the
        // cluster in what must be equal stays `joining`, and the start is
        // refused with `node.mismatch`.
        if let Err(refusal) = membership.check_alike().await {
            membership.stay_joining(&refusal).await;
            opened.finish().await;
            return Err(refusal.text());
        }
        // The checks of a start are over: the member is active, once
        // another active member, if there is one, has seen its file.
        if let Err(why) = membership.activate().await {
            opened.finish().await;
            return Err(why);
        }
    }
    Ok(opened)
}

/// What a Hub joins with: its node's name, the lock it holds, and how
/// long it waits for a command or, under the rule "alone", for another
/// member (C90).
struct Joining {
    name: String,
    lock: crate::membership::RuntimeLock,
    wait: Duration,
    layout: Layout,
}

impl Joining {
    async fn join(
        self,
        store: &HubStore,
        config: &HubConfig,
    ) -> Result<Arc<crate::membership::Membership>, String> {
        crate::membership::Membership::join(
            store,
            config,
            crate::membership::Facts {
                name: self.name,
                platform: crate::api::admin::platform_text(),
                lock: self.lock,
                wait: self.wait,
                layout: self.layout,
                // A Hub in a pod records its pod and proves a replaced
                // one gone by the cluster (C33 (b)); a Hub outside the
                // cluster is no pod (C82).
                pods: crate::membership::PodFacts::for_hub(config),
            },
        )
        .await
    }
}

/// The first migration with the tables of members (piece 5.2a1). A
/// schema older than it is one that a Hub of an earlier release may
/// still hold by the `hub` lease.
#[cfg(feature = "postgres")]
const MEMBERS_SINCE: i64 = 21;

#[cfg(feature = "postgres")]
async fn open_postgres(
    config: &HubConfig,
    layout: &Layout,
    holder: &str,
    wait: Duration,
    now: i64,
    joining: Option<Joining>,
) -> Result<Opened, String> {
    use openseat_store::postgres::{Migrations, PgStore};
    // A Hub joins and settles; a command does neither.
    let settles = joining.is_some();
    let settings =
        crate::environment::pg_settings(&config.database, rustix::process::geteuid().as_raw())?;
    tracing::info!("database: {}", settings.describe());
    let mut store = PgStore::open_with(&settings, now, Migrations::None)
        .await
        .map_err(|e| store_refusal(&e))?;
    // The data directory and the database, before anything is migrated.
    // A schema with tables is compared under the lease: during a `db
    // copy` into it the installation's id is the one its migrations made,
    // until the copy commits, and a Hub started meanwhile waits for the
    // copy's lease rather than being refused (C30, C48).
    let data_dir = layout.data_dir();
    let checked = async {
        let kept = read_kept(data_dir)?;
        if kept.is_none() && layout.database().exists() {
            return Err(with_code(
                format!(
                    "the data directory {} holds a SQLite database and no {INSTALLATION_FILE}: \
                     it is the data directory of an installation on SQLite. Move that \
                     installation with `db copy`, or give this database a new data directory",
                    data_dir.display()
                ),
                ErrorCode::StorageInstallationMismatch,
            ));
        }
        let peek = store
            .peek_installation()
            .await
            .map_err(|e| store_refusal(&e))?;
        if peek.tables {
            // A database its installation left, before anything is written
            // to it, the lease included (C61(2)); unless this Hub settles
            // the pending marker of the copy back that marked it, under the
            // lease: it then refuses below, with the marker gone.
            let settling_back = settles
                && matches!(moved(data_dir), Ok(Moved::Pending(to))
                    if to.way == Way::ToSqlite && to.names(&settings));
            if !settling_back {
                refuse_left_for(
                    store.left().await.map_err(|e| store_refusal(&e))?,
                    data_dir,
                    &layout.database(),
                    &config.database,
                )?;
            }
            // Read before the lease is taken, so that a data directory of
            // another installation displaces no holder (C59(4)). During a
            // `db copy` into the schema its id is the one its migrations
            // made until the copy commits, and the data directory has no
            // marker naming it yet: a Hub then waits for the copy's lease,
            // and looks again under its own (C30, C51).
            let compared = compare_installation(kept.as_deref(), &peek, data_dir).and_then(|_| {
                refuse_on_postgres(
                    data_dir,
                    &layout.database(),
                    &config.database,
                    peek.id.as_deref(),
                    settles,
                )
            });
            if let Err(why) = compared {
                let holder = match store.hub_holder().await.ok().flatten() {
                    Some(holder) => Some(holder),
                    // A Hub holds no `hub` lease since piece 5.2a2: it is
                    // a member whose heartbeat is fresh.
                    None => serving_member(&store).await,
                };
                let copying = holder
                    .as_deref()
                    .is_some_and(|holder| holder.starts_with(crate::db_copy::HOLDER));
                if !copying {
                    // A Hub that runs with the marker pending settles it
                    // only at a start: the command says so (C67(2)).
                    if let Some(holder) = holder.filter(|_| !settles)
                        && matches!(moved(data_dir), Ok(Moved::Pending(to))
                            if to.way == Way::ToSqlite && to.names_table(&config.database))
                    {
                        return Err(pending_under_a_hub(data_dir, &layout.database(), &holder));
                    }
                    return Err(why);
                }
            }
            // C94: read before anything is migrated.
            refuse_before_hub_lock(config, &peek)?;
        } else {
            // A new schema is migrated before the lease, which lives in it.
            compare_installation(kept.as_deref(), &peek, data_dir)?;
            refuse_on_postgres(
                data_dir,
                &layout.database(),
                &config.database,
                None,
                settles,
            )?;
            store
                .migrate(now, None)
                .await
                .map_err(|e| store_refusal(&e))?;
        }
        Ok(kept)
    }
    .await;
    let kept = match checked {
        Ok(kept) => kept,
        Err(why) => {
            store.close().await;
            return Err(why);
        }
    };
    let mut hub_store = HubStore::from(store.clone());
    // What is done once this process may write: the installation is
    // compared before anything is migrated, and a copy that stopped
    // half-way is settled. `work` is the handle that writes: the store's
    // own under the `hub` lease, the member's for a Hub that joined.
    let settle_and_migrate = async |work: &PgStore| -> Result<(), String> {
        let peek = work
            .peek_installation()
            .await
            .map_err(|e| store_refusal(&e))?;
        // A copy into this schema that stopped between its commit and its
        // final marker is settled here (C59(1)); so is a copy back from
        // it to SQLite that stopped before it removed its marker (C51),
        // under the lock at the SQLite database's place too: never while
        // that copy still runs (C61(1)). A copy holds the `hub` lease,
        // which no Hub joins beside and no command takes beside a member.
        // Only a Hub settles; a command refuses (C61(8)).
        let mut left_pending = false;
        if settles
            && let Ok(Moved::Pending(to)) = moved(data_dir)
            && to.names(&settings)
        {
            match to.way {
                Way::ToPostgres => {
                    settle_pending(data_dir, &to, peek.id.as_deref())?;
                }
                Way::ToSqlite => {
                    let place = layout.database();
                    let sqlite = SqliteStore::lock_target(&place).map_err(|e| match e {
                        openseat_store::copy::CopyError::InUse(_) => with_code(
                            format!(
                                "{} says that a `db copy` back to SQLite was under way, and a \
                                 process still holds the lock at {}: the copy still runs. Start \
                                 the Hub again once it has ended",
                                data_dir.join(MOVED_MARKER).display(),
                                place.display()
                            ),
                            ErrorCode::StorageDatabaseInUse,
                        ),
                        other => copy_refusal(other),
                    })?;
                    let settled = settle_back(data_dir, &to, &sqlite, work, &config.database).await;
                    sqlite.release();
                    // The marker of a copy that did not commit, left
                    // pending with what is beside the place (C65(1)).
                    left_pending = matches!(settled?, Moved::Pending(_));
                }
            }
        }
        // The mark again: a copy back may have written it, or the
        // settling above (C61(2)).
        refuse_left_for(
            work.left().await.map_err(|e| store_refusal(&e))?,
            data_dir,
            &layout.database(),
            &config.database,
        )?;
        refuse_on_postgres(
            data_dir,
            &layout.database(),
            &config.database,
            peek.id.as_deref(),
            left_pending,
        )?;
        let adopt = compare_installation(kept.as_deref(), &peek, data_dir)?;
        work.migrate(now, adopt.as_deref())
            .await
            .map_err(|e| store_refusal(&e))
    };
    let Some(joining) = joining else {
        // A command: the `hub` lease, as in 5.1 (C81).
        let hold = match take_alone(&hub_store, holder, wait, &config.cluster).await {
            Ok(hold) => hold,
            Err(why) => {
                store.close().await;
                return Err(why);
            }
        };
        // Renewed from now on, also while the schema is migrated (C56).
        let holding = Holding::start(DatabaseKind::Postgres, hold);
        if let Err(why) = settle_and_migrate(&store).await {
            holding.release(false).await;
            store.close().await;
            return Err(why);
        }
        return Ok(Opened {
            store: hub_store,
            holding,
        });
    };
    // A schema from before the members: a Hub of the release before may
    // still serve by the `hub` lease, and nothing is migrated under it.
    // This Hub takes that lease as the Hub of 5.1 did, migrates under it
    // and gives it up; from then on the schema has the members, and a Hub
    // of the earlier release refuses it.
    let version = match store.schema_version_in_database().await {
        Ok(version) => version,
        Err(e) => {
            store.close().await;
            return Err(store_refusal(&e));
        }
    };
    let before_members = version.is_some_and(|version| version < MEMBERS_SINCE);
    if before_members {
        let hold = match take(&hub_store, holder, joining.wait).await {
            Ok(hold) => hold,
            Err(why) => {
                store.close().await;
                return Err(why);
            }
        };
        let holding = Holding::start(DatabaseKind::Postgres, hold);
        let migrated = settle_and_migrate(&store).await;
        holding.release(false).await;
        // The release shut this store for good: it sends no write any
        // more, a join included. The Hub joins through a store opened
        // anew, as its next start would (C120(1)).
        store.close().await;
        migrated?;
        store = PgStore::open_with(&settings, now, Migrations::None)
            .await
            .map_err(|e| store_refusal(&e))?;
        hub_store = HubStore::from(store.clone());
    }
    // The Hub joins (C81): from here on it writes as its member, whose
    // heartbeat runs also while the schema is migrated.
    let membership = match joining.join(&hub_store, config).await {
        Ok(membership) => membership,
        Err(why) => {
            store.close().await;
            return Err(why);
        }
    };
    let holding = Holding::of_member(Arc::clone(&membership));
    if !before_members {
        let work = membership.store().borrow().postgres();
        let migrated = match work {
            Some(work) => settle_and_migrate(&work).await,
            None => Err(with_code(
                "the member's handle is not one of the PostgreSQL store",
                ErrorCode::StorageDatabaseUnavailable,
            )),
        };
        if let Err(why) = migrated {
            holding.release(true).await;
            store.close().await;
            return Err(why);
        }
    }
    Ok(Opened {
        store: membership.following(),
        holding,
    })
}

/// The message of a copy's error outside a copy.
#[cfg(feature = "postgres")]
fn copy_refusal(e: openseat_store::copy::CopyError) -> String {
    use openseat_store::copy::CopyError;
    match e {
        CopyError::InUse(why) => with_code(why, ErrorCode::StorageDatabaseInUse),
        CopyError::Refused(why) => with_code(why, ErrorCode::StorageDatabaseUnavailable),
        CopyError::Store(e) => store_refusal(&e),
        CopyError::Unknown(why) | CopyError::NoSafeRename(why) => {
            with_code(why, ErrorCode::StorageDatabaseUnavailable)
        }
    }
}

#[cfg(not(feature = "postgres"))]
async fn open_postgres(
    _config: &HubConfig,
    _layout: &Layout,
    _holder: &str,
    _wait: Duration,
    _now: i64,
    _joining: Option<Joining>,
) -> Result<Opened, String> {
    Err(with_code(
        "database.kind is \"postgres\", and this build of the Hub was made without \
         PostgreSQL (the feature `postgres`)",
        ErrorCode::StorageDatabaseUnsupported,
    ))
}

/// How long every taker of the lease asks again while the take cannot
/// be answered: longer than the 2 s after which the server ends a stalled
/// writer (C58(1), C59(8)).
pub const STALLED_WAIT: Duration = Duration::from_secs(5);

/// Takes the `hub` lease, trying again each second for up to `wait` while
/// another holder has it, and for up to `wait` or [`STALLED_WAIT`],
/// whichever is longer, while the take cannot be answered: the lease gate
/// held by a stalled writer, which the server ends within 2 s, or the
/// database away for a moment (C58(1), C59(8)). A refusal that asking
/// again does not change (the role's sign-in, TLS) is said at once. A
/// command and `db copy` take it with [`take_alone`].
#[cfg(feature = "postgres")]
pub(crate) async fn take(
    store: &HubStore,
    holder: &str,
    wait: Duration,
) -> Result<HubHold, String> {
    take_by(store, holder, wait, None).await
}

/// Takes the `hub` lease for a command that needs the database alone,
/// as [`take`] does. The members of the cluster are judged by the
/// command's own `[cluster]` times (C106, C118(11)): a node whose
/// heartbeat is younger than `cluster.node_timeout` keeps the command
/// out, and so does a node that went silent less than the wait of
/// `cluster.run_grace` ago. A node that left while runs of it went on
/// does not; the command names those runs on its standard error (C111).
#[cfg(feature = "postgres")]
pub(crate) async fn take_alone(
    store: &HubStore,
    holder: &str,
    wait: Duration,
    cluster: &config::ClusterConfig,
) -> Result<HubHold, String> {
    let among = (
        cluster.node_timeout.as_std(),
        crate::membership::wait_of(cluster.run_grace.as_std()),
    );
    take_by(store, holder, wait, Some(among)).await
}

/// [`take`], and with `among` (the node timeout and the wait of a silent
/// node) [`take_alone`].
#[cfg(feature = "postgres")]
async fn take_by(
    store: &HubStore,
    holder: &str,
    wait: Duration,
    among: Option<(Duration, Duration)>,
) -> Result<HubHold, String> {
    let started = std::time::Instant::now();
    let mut said = false;
    loop {
        let taken = match among {
            Some((node_timeout, members_wait)) => {
                store
                    .hold_hub_among(holder, lease_timing(), node_timeout, members_wait)
                    .await
            }
            None => store.hold_hub(holder, lease_timing()).await,
        };
        let e = match taken {
            Ok(hold) => {
                say_left_running(&hold);
                return Ok(hold);
            }
            Err(e) => e,
        };
        let again = match &e {
            StoreError::HeldElsewhere(_) => started.elapsed() < wait,
            StoreError::Unavailable(_) if !e.is_lasting() => {
                started.elapsed() < wait.max(STALLED_WAIT)
            }
            _ => false,
        };
        match e {
            StoreError::HeldElsewhere(why) | StoreError::Unavailable(why) if again => {
                if !said {
                    tracing::warn!("{why}; waiting up to {} s for it", wait.as_secs());
                    said = true;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            // The store's own words, whole: they name the nodes and the
            // time that is left (C106).
            StoreError::HeldElsewhere(why) if among.is_some() => {
                return Err(format!(
                    "{}. Stop the Hubs it names, or wait for the time it says",
                    with_code(
                        format!("the database is in use: {why}"),
                        ErrorCode::StorageDatabaseInUse
                    )
                ));
            }
            e @ StoreError::HeldElsewhere(_) => {
                return Err(format!(
                    "{}. Stop the other Hub, or wait until its lease has run out",
                    store_refusal(&e)
                ));
            }
            e => return Err(store_refusal(&e)),
        }
    }
}

/// Says on the standard error which runs of the nodes that left while
/// they went on a command leaves running (C111).
#[cfg(feature = "postgres")]
fn say_left_running(hold: &HubHold) {
    for left in hold.left_running() {
        let runs: Vec<String> = left.runs.iter().map(|run| format!("`{run}`")).collect();
        let runs = if runs.is_empty() {
            "its instances".to_owned()
        } else {
            format!("its run(s) {}", runs.join(", "))
        };
        eprintln!(
            "note: the node `{}` was stopped while {runs} went on; this command leaves them \
             running",
            left.member.name
        );
    }
}

/// Which way a `db copy` named in a `database_moved` marker went.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Way {
    /// From SQLite to the PostgreSQL database the marker names (5.1-D1).
    #[default]
    ToPostgres,
    /// From the PostgreSQL database the marker names back to the SQLite
    /// database of the data directory (5.1-D2, C51). Only ever pending:
    /// the copy back removes the marker once its database is in place.
    ToSqlite,
}

/// Where a `database_moved` marker says the installation went: the
/// installation's id and the PostgreSQL database `db copy` named, its
/// target, or for a copy back its source (C48, C51, C59(1)).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MovedTo {
    pub installation: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub schema: String,
    pub way: Way,
    /// For a copy back: the SHA-256 of the SQLite database it made, so
    /// that a file at the place is taken as its result only when it is
    /// that file (C61(8)).
    pub file_sha256: String,
    /// For a copy back: the random id of the copy, 32 hex digits, which
    /// its mark in the PostgreSQL database carries too (C64(1)). Two
    /// copies are told apart by it also when their files are equal. Empty
    /// in a marker of a build that wrote none: such a marker is settled by
    /// no mark.
    pub copy_id: String,
}

impl MovedTo {
    /// Whether `settings` name the database this marker names.
    #[cfg(feature = "postgres")]
    pub fn names(&self, settings: &openseat_store::postgres::PgSettings) -> bool {
        self.host == settings.host
            && self.port == settings.port
            && self.database == settings.name
            && self.schema == settings.schema
    }

    /// Whether the `[database]` table `database` names the database this
    /// marker names: how a pending marker is matched, by the command that
    /// wrote it or a Hub with the same configuration.
    pub fn names_table(&self, database: &config::DatabaseConfig) -> bool {
        self.host == database.host.clone().unwrap_or_default()
            && self.port == database.port
            && self.database == database.name
            && self.schema == database.schema
    }

    /// Whether a final marker is right for a database that holds the
    /// installation `id` (C61(3)): its installation is that one. The
    /// address it names is for the operator's reading; a marker of the
    /// first builds names no installation, and is right for any database.
    pub fn names_installation(&self, id: Option<&str>) -> bool {
        self.installation.is_empty() || id == Some(self.installation.as_str())
    }

    /// The database the marker names, in full, for a refusal.
    pub fn described(&self) -> String {
        let port = if self.port == 0 {
            "no port".to_owned()
        } else {
            format!("port {}", self.port)
        };
        let installation = if self.installation.is_empty() {
            "no installation named".to_owned()
        } else {
            format!("the installation {}", self.installation)
        };
        format!(
            "the schema {} of the database {} on {} ({port}; {installation})",
            self.schema, self.database, self.host
        )
    }

    /// The marker's text, in `state` ("pending" or "final").
    pub fn marker(&self, state: &str, schema_version: i64) -> String {
        let quoted = |value: &str| toml::Value::String(value.to_owned()).to_string();
        let (said, to) = match self.way {
            Way::ToPostgres => (
                "this installation moved, or is moving, to the PostgreSQL database below",
                "postgres",
            ),
            Way::ToSqlite => (
                "this installation is moving back from the PostgreSQL database below to the \
                 SQLite database of this directory",
                "sqlite",
            ),
        };
        let file = match self.way {
            Way::ToPostgres => String::new(),
            Way::ToSqlite => format!(
                "sqlite_sha256 = {}\ncopy_id = {}\n",
                quoted(&self.file_sha256),
                quoted(&self.copy_id)
            ),
        };
        format!(
            "# Written by `openseat-hub db copy`: {said}.\n\
             # \"pending\": written before the copy committed; \"final\": after it committed.\n\
             state = {}\nto = {}\nmoved_at = {}\nschema_version = {schema_version}\n\
             installation = {}\nhost = {}\nport = {}\ndatabase = {}\nschema = {}\n{file}",
            quoted(state),
            quoted(to),
            quoted(
                &openseat_types::api::Timestamp::from_millis(crate::state::now_ms()).to_string()
            ),
            quoted(&self.installation),
            quoted(&self.host),
            self.port,
            quoted(&self.database),
            quoted(&self.schema),
        )
    }
}

/// What the data directory's `database_moved` says (C48, C59(1)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Moved {
    /// There is none.
    No,
    /// Written by `db copy` before its commit: the copy may have
    /// committed. Settled by reading the target.
    Pending(MovedTo),
    /// The copy committed: the installation is on PostgreSQL.
    Final(MovedTo),
}

/// Reads the marker strictly (C59(7)): one that cannot be looked at or
/// read, anything but a plain file in its place (a dangling link, a
/// directory), and a text this release does not understand are refused
/// with the reason, as a marker is.
pub fn moved(data_dir: &Path) -> Result<Moved, String> {
    let marker = data_dir.join(MOVED_MARKER);
    match std::fs::symlink_metadata(&marker) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Moved::No),
        Err(e) => return Err(format!("{} cannot be looked at: {e}", marker.display())),
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(format!(
                "{} is not a plain file (a link or a directory is in its place)",
                marker.display()
            ));
        }
        Ok(_) => {}
    }
    let text = std::fs::read_to_string(&marker)
        .map_err(|e| format!("{} cannot be read: {e}", marker.display()))?;
    let table: toml::Table = text
        .parse()
        .map_err(|_| format!("{} is not a marker this release reads", marker.display()))?;
    let text_of = |key: &str| {
        table
            .get(key)
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let to = MovedTo {
        installation: text_of("installation"),
        host: text_of("host"),
        port: table
            .get("port")
            .and_then(toml::Value::as_integer)
            .and_then(|port| u16::try_from(port).ok())
            .unwrap_or(0),
        database: text_of("database"),
        schema: text_of("schema"),
        way: Way::ToPostgres,
        file_sha256: text_of("sqlite_sha256"),
        copy_id: text_of("copy_id"),
    };
    let unread = || format!("{} is not a marker this release reads", marker.display());
    // A marker without `to` names a copy to PostgreSQL, as the first
    // markers did.
    let way = match table.get("to").map(|to| to.as_str()) {
        None | Some(Some("postgres")) => Way::ToPostgres,
        Some(Some("sqlite")) => Way::ToSqlite,
        _ => return Err(unread()),
    };
    let to = MovedTo { way, ..to };
    match (table.get("state").map(|state| state.as_str()), way) {
        // A marker without a state is final, as the first markers were.
        (None | Some(Some("final")), Way::ToPostgres) => Ok(Moved::Final(to)),
        (Some(Some("pending")), Way::ToPostgres) if !to.installation.is_empty() => {
            Ok(Moved::Pending(to))
        }
        // A copy back's names the file it made.
        (Some(Some("pending")), Way::ToSqlite)
            if !to.installation.is_empty() && !to.file_sha256.is_empty() =>
        {
            Ok(Moved::Pending(to))
        }
        _ => Err(unread()),
    }
}

/// Refuses a data directory that `db copy` moved to PostgreSQL (C48), or
/// may have moved (C59(1)), or whose marker cannot be read (C59(7)).
pub fn refuse_moved(data_dir: &Path) -> Result<(), String> {
    let marker = data_dir.join(MOVED_MARKER);
    let refusal = |why: String| with_code(why, ErrorCode::StorageDatabaseMoved);
    match moved(data_dir) {
        Ok(Moved::No) => Ok(()),
        Ok(Moved::Final(_)) => Err(refusal(format!(
            "{} exists: this installation was moved to PostgreSQL, and the SQLite database in \
             {} is no longer its database. Use the configuration with [database] kind = \
             \"postgres\"",
            marker.display(),
            data_dir.display()
        ))),
        Ok(Moved::Pending(to)) if to.way == Way::ToSqlite => Err(refusal(format!(
            "{} says that a `db copy` back from {} to this SQLite database was under way and \
             may have committed. Run the same `db copy` again, which settles it, or start the \
             Hub with the PostgreSQL configuration, which settles it too",
            marker.display(),
            to.described()
        ))),
        Ok(Moved::Pending(to)) => Err(refusal(format!(
            "{} says that a `db copy` to the schema {} of the database {} on {} was under way \
             and may have committed: this installation may have moved to PostgreSQL. Run the \
             same `db copy` again, which reads the target and settles it, or start the Hub \
             with the PostgreSQL configuration",
            marker.display(),
            to.schema,
            to.database,
            to.host
        ))),
        Err(why) => Err(refusal(format!(
            "{why}. It is read as a marker that this installation moved to PostgreSQL. Look at \
             it; remove it only when no `db copy` moved this installation"
        ))),
    }
}

/// Settles a pending marker by what the target holds, read under its
/// lease (C59(1)): when it holds the installation's rows the marker is
/// made final; otherwise the copy did not commit, and the marker goes.
/// What the marker says now.
pub fn settle_pending(
    data_dir: &Path,
    to: &MovedTo,
    target_installation: Option<&str>,
) -> Result<Moved, String> {
    let marker = data_dir.join(MOVED_MARKER);
    if target_installation == Some(to.installation.as_str()) {
        let version = SqliteStore::schema_version();
        write_private(&marker, &to.marker("final", version))?;
        tracing::warn!(
            "{} was pending, and the target holds this installation: the earlier copy \
             committed, and the marker is final",
            marker.display()
        );
        Ok(Moved::Final(to.clone()))
    } else {
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} cannot be removed: {e}", marker.display())),
        }
        sync_dir(data_dir);
        tracing::warn!(
            "{} was pending, and the target does not hold this installation: the earlier \
             copy did not commit, and the marker is removed",
            marker.display()
        );
        Ok(Moved::No)
    }
}

/// What the mark a copy back writes into the PostgreSQL database says
/// (C61(2)): which installation went, to the SQLite database of which data
/// directory on which host, and when.
pub fn left_said(installation: &str, data_dir: &Path) -> String {
    let host = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    format!(
        "the installation {installation} was copied back to the SQLite database of the data \
         directory {} on {host} at {}",
        data_dir.display(),
        openseat_types::api::Timestamp::from_millis(crate::state::now_ms())
    )
}

/// Refuses a PostgreSQL database that its installation left (C61(2)),
/// whatever host or data directory asks: `mark` is what
/// [`openseat_store::postgres::PgStore::left`] read.
#[cfg(feature = "postgres")]
pub fn refuse_left(mark: Option<openseat_store::postgres::LeftMark>) -> Result<(), String> {
    match mark {
        None => Ok(()),
        Some(mark) => Err(with_code(
            format!(
                "the PostgreSQL database says that its installation left it: {}. It is no \
                 longer the installation's database. Use the configuration of the SQLite \
                 database; to move the installation to PostgreSQL again, copy it with `db copy` \
                 into a new schema",
                mark.described()
            ),
            ErrorCode::StorageDatabaseMoved,
        )),
    }
}

/// As [`refuse_left`], for a caller that does not settle, in the data
/// directory `data_dir` (C63(5)): a command, `check`, and a Hub once it
/// has settled. When the data directory holds a pending marker of a copy
/// back from this database, the refusal says what that marker means: the
/// mark is that copy's, and `db copy` or a starting Hub settles it; or the
/// mark is another copy's, and this data directory is stale (C63(2)).
#[cfg(feature = "postgres")]
pub fn refuse_left_for(
    mark: Option<openseat_store::postgres::LeftMark>,
    data_dir: &Path,
    sqlite: &Path,
    database: &config::DatabaseConfig,
) -> Result<(), String> {
    let Some(mark) = mark else {
        return Ok(());
    };
    match moved(data_dir) {
        Ok(Moved::Pending(to)) if to.way == Way::ToSqlite && to.names_table(database) => {
            let marker = data_dir.join(MOVED_MARKER);
            if mark.names(&to.copy_id, &to.file_sha256) {
                Err(with_code(
                    format!(
                        "the PostgreSQL database says that its installation left it: {}. {} \
                         says that the `db copy` back that wrote this mark was under way and \
                         has not been settled in this data directory: its SQLite database may \
                         not be in place yet. Run the same `db copy` again, or start the Hub \
                         with this configuration: either settles it",
                        mark.described(),
                        marker.display()
                    ),
                    ErrorCode::StorageDatabaseMoved,
                ))
            } else {
                Err(left_by_another_copy(data_dir, &beside_place(sqlite), &mark))
            }
        }
        _ => refuse_left(Some(mark)),
    }
}

/// Where a copy back makes its file before it is put at `place`.
fn beside_place(place: &Path) -> std::path::PathBuf {
    let mut name = place.as_os_str().to_owned();
    name.push(".copying");
    std::path::PathBuf::from(name)
}

/// The refusal of a pending marker of a copy back whose source is marked
/// by another copy, or by a mark that names no copy (C63(2), C64(1)): the
/// installation went to another SQLite database, and what this data
/// directory holds of its own copy is stale. No way out by a dump is
/// offered: the PostgreSQL database is no longer the installation's. The
/// message says how the data directory is cleared for use again (C64(2)).
#[cfg(feature = "postgres")]
pub(crate) fn left_by_another_copy(
    data_dir: &Path,
    beside: &Path,
    mark: &openseat_store::postgres::LeftMark,
) -> String {
    let marker = data_dir.join(MOVED_MARKER);
    // A mark of a build that wrote no copy's id may be this copy's own:
    // the mark's own words tell (review of C63, finding 4).
    let no_id = if mark.copy.is_none() {
        " A build before the copy's id wrote this mark. If its words name this data directory \
         on this host, it may be the mark of the copy that wrote this marker: finish that copy \
         back with the build that began it."
    } else {
        ""
    };
    with_code(
        format!(
            "{} says that a `db copy` back to SQLite was under way here, and the PostgreSQL \
             database is marked as left, but not by that copy: another copy left this \
             database. The mark says: {}.{no_id} This data directory does not hold the \
             installation's database, and the file {} that its own copy made is stale: it lacks \
             what was written to the PostgreSQL database after it was made. Nothing was put in \
             place and nothing was removed. Use the SQLite database that the mark names, with \
             its own data directory and configuration; do not start a Hub from this data \
             directory as it is. To clear this data directory for use again, first see that \
             the installation's database is where the mark says, then remove {} and {} here; \
             before a Hub on SQLite starts here, put that installation's hub.db in place, with \
             no Hub running on it elsewhere",
            marker.display(),
            mark.described(),
            beside.display(),
            marker.display(),
            beside.display()
        ),
        ErrorCode::StorageDatabaseMoved,
    )
}

/// Settles a pending marker of a copy back (C51, C59(1), C61(1), C62(2),
/// C63(2)), under the source's lease and the lock at the SQLite database's
/// place, which the caller holds: so never while the copy that wrote the
/// marker runs. The copy marks its source before it renames its file into
/// place (C62(1)), and the mark names the copy by the digest of its file,
/// as the marker does (C63(1)). So the mark says whether this copy got
/// that far:
///
/// *   the source marked by another copy (another id or another digest,
///     C64(1)), or by a mark that names none, or the marker without an id:
///     refused, whatever is at the place. Another data directory holds the
///     installation's database, and this one's file is stale. Nothing is
///     renamed and nothing is removed ([`left_by_another_copy`]);
/// *   a database at the place that is not the file the copy made (its
///     SHA-256 is not the marker's) is refused (C61(8));
/// *   the copy's file at the place, and the source marked by this copy:
///     the copy back committed. A second name of the database beside its
///     place, which a rename by a hard link can leave (C63(4)), goes
///     first, only when it is the copy's file by its digest; then the
///     marker (C64(4));
/// *   the copy's file at the place and no mark: refused, since the source
///     may have been written after the copy read it;
/// *   no database at the place and the source marked by this copy: the
///     rename is finished from the copy's file beside the place; without
///     that file, or with another, refused with the way out
///     ([`marked_without_file`]). The mark is never taken back;
/// *   no database at the place and no mark: the copy back did not commit,
///     and the marker says again that the installation is on the
///     PostgreSQL database it names. When what is beside the place cannot
///     be read or removed, it and the marker are left, this is logged, and
///     the answer is the pending marker: the caller goes on, on
///     PostgreSQL (C65(1)).
///
/// What the marker says now.
#[cfg(feature = "postgres")]
pub async fn settle_back(
    data_dir: &Path,
    to: &MovedTo,
    sqlite: &openseat_store::sqlite::copy::SqliteTarget,
    source: &openseat_store::postgres::PgStore,
    database: &config::DatabaseConfig,
) -> Result<Moved, String> {
    use openseat_store::sqlite::copy::Beside;
    let marker = data_dir.join(MOVED_MARKER);
    let place = sqlite.path();
    let mark = source.left().await.map_err(|e| store_refusal(&e))?;
    if let Some(other) = mark
        .as_ref()
        .filter(|mark| !mark.names(&to.copy_id, &to.file_sha256))
    {
        return Err(left_by_another_copy(data_dir, &sqlite.beside(), other));
    }
    // What the copy left beside the place goes before the marker does, and
    // only when it is the copy's file, by its digest (C64(4)): a process
    // killed between the two finds the marker again.
    let other_kept = |left: openseat_store::sqlite::copy::Leftover| {
        if left == openseat_store::sqlite::copy::Leftover::OtherKept {
            tracing::warn!(
                "{} is not the file the copy back made, and is left as it is",
                sqlite.beside().display()
            );
        }
    };
    let committed =
        || -> Result<Moved, String> {
            // A second name of the database in place, left by a rename made
            // with a hard link (C63(4)). Here a name that cannot be removed
            // stops the settling: it is a name of the live database. A side
            // file is not: one that cannot be removed is left and named, and
            // the settling goes on (C67(1)).
            let left = sqlite.remove_copy_beside_leaving(&to.file_sha256).map_err(|e| {
            with_code(
                format!(
                    "the copy back's SQLite database is in place, and the copy's file beside \
                     the place could not be removed: {}. {} stays pending. Remove what keeps \
                     {} from being removed, then run the same `db copy` again, or start the \
                     Hub with the PostgreSQL configuration: either settles it",
                    copy_cause(e),
                    marker.display(),
                    sqlite.beside().display()
                ),
                ErrorCode::StorageDatabaseUnavailable,
            )
        })?;
            let (left, sides) = left;
            other_kept(left);
            for side in &sides {
                tracing::warn!("{}", side_file_left(side));
            }
            match std::fs::remove_file(&marker) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{} cannot be removed: {e}", marker.display())),
            }
            sync_dir(data_dir);
            tracing::warn!(
                "{} was pending, and the PostgreSQL database is marked as left by its copy back, \
             with that copy's SQLite database in place: it committed, and the marker is removed",
                marker.display()
            );
            Ok(Moved::No)
        };
    match (std::fs::symlink_metadata(place), &mark) {
        (Err(e), Some(mark)) if e.kind() == std::io::ErrorKind::NotFound => {
            match sqlite.put_in_place_from_beside(&to.file_sha256) {
                Ok(Beside::Placed) => committed(),
                Ok(Beside::Missing | Beside::Other) => {
                    Err(marked_without_file(data_dir, sqlite, database, mark))
                }
                Err(openseat_store::copy::CopyError::NoSafeRename(why)) => {
                    Err(no_safe_rename(data_dir, sqlite, database, mark, &why))
                }
                Err(e) => Err(copy_refusal(e)),
            }
        }
        (Err(e), None) if e.kind() == std::io::ErrorKind::NotFound => {
            let on_postgres = MovedTo {
                way: Way::ToPostgres,
                file_sha256: String::new(),
                copy_id: String::new(),
                ..to.clone()
            };
            // The file of the copy that did not commit, before the marker
            // says something else (C64(4)). When it cannot be read or
            // removed, it and the marker are left, and the caller goes
            // on (C65(1)): the installation is whole on PostgreSQL, and
            // the file is one of a copy that did not commit.
            match sqlite.remove_copy_beside(&to.file_sha256) {
                Ok(left) => other_kept(left),
                Err(e) => {
                    tracing::warn!("{}", left_beside(&marker, &sqlite.beside(), &copy_cause(e)));
                    return Ok(Moved::Pending(to.clone()));
                }
            }
            write_private(
                &marker,
                &on_postgres.marker("final", SqliteStore::schema_version()),
            )?;
            tracing::warn!(
                "{} was pending, and there is no SQLite database and no mark in the PostgreSQL \
                 database: the earlier copy back did not put its database in place, and the \
                 marker says again that the installation is on PostgreSQL",
                marker.display()
            );
            Ok(Moved::Final(on_postgres))
        }
        (Err(e), _) => Err(format!("{} cannot be looked at: {e}", place.display())),
        (Ok(_), mark) => {
            let sha = openseat_store::sqlite::copy::file_sha256(place)
                .map_err(|e| format!("{} cannot be read: {e}", place.display()))?;
            if sha != to.file_sha256 {
                return Err(with_code(
                    format!(
                        "{} says that a `db copy` back to SQLite was under way, and the SQLite \
                         database {} is not the one that copy made. Look at both: move the \
                         SQLite database aside, and run the copy back again",
                        marker.display(),
                        place.display()
                    ),
                    ErrorCode::StorageDatabaseMoved,
                ));
            }
            if mark.is_none() {
                return Err(with_code(
                    format!(
                        "{} says that a `db copy` back to SQLite was under way, and the SQLite \
                         database {} is the one that copy made, but the PostgreSQL database is \
                         not marked as left: a copy back marks it before its database is put in \
                         place, so the PostgreSQL database may have been written to since. \
                         Move the SQLite database aside, and run the copy back again: it copies \
                         what the PostgreSQL database holds now",
                        marker.display(),
                        place.display()
                    ),
                    ErrorCode::StorageDatabaseMoved,
                ));
            }
            committed()
        }
    }
}

/// The way out for a copy back whose source carries this copy's mark and
/// whose file cannot be put in place (C62(2), C63(3)), in two steps: dump
/// and restore. The PostgreSQL database holds the installation as the copy
/// read it, and nothing was written to it since its mark: a dump of it,
/// which leaves out the rows of `leases` and with them the mark, restored
/// into its schema, is copied back again.
#[cfg(feature = "postgres")]
pub(crate) fn dump_and_restore(
    sqlite: &openseat_store::sqlite::copy::SqliteTarget,
    database: &config::DatabaseConfig,
) -> String {
    format!(
        "1. Dump. Take a dump of the PostgreSQL database with\n  {}\nand check it before \
         anything is dropped: `pg_restore -l ./{}` must list the tables and their data.\n\
         2. Restore. With no Hub running, drop the schema {}, make it again empty and owned by \
         the role {}, and restore the dump into it: steps 1 and 2 of \"Backup and restore\" in \
         docs/postgres.md. Do not start the Hub. The dump has no mark, so the restored \
         database is not marked.\n\
         Then run the same `db copy` again. It removes any file at {} before it copies: move a \
         file you want to keep away from there first",
        crate::backup::pg_dump_command(database, Path::new(".")),
        crate::backup::DUMP_FILE,
        database.schema,
        database.user,
        sqlite.beside().display()
    )
}

/// The refusal of a pending copy back whose source carries this copy's
/// mark and whose file is neither in place nor beside it (C62(2), C63(3)).
#[cfg(feature = "postgres")]
fn marked_without_file(
    data_dir: &Path,
    sqlite: &openseat_store::sqlite::copy::SqliteTarget,
    database: &config::DatabaseConfig,
    mark: &openseat_store::postgres::LeftMark,
) -> String {
    with_code(
        format!(
            "{} says that a `db copy` back to SQLite was under way, and the PostgreSQL database \
             is marked as left by that copy, but neither {} nor the copy's file {} is there (or \
             the file there is not the one the copy made). The mark says: {}. The PostgreSQL \
             database still holds the installation as the copy read it: make the copy again \
             from it, in two steps.\n{}",
            data_dir.join(MOVED_MARKER).display(),
            sqlite.path().display(),
            sqlite.beside().display(),
            mark.described(),
            dump_and_restore(sqlite, database)
        ),
        ErrorCode::StorageDatabaseMoved,
    )
}

/// The store's own words for a file that could not be read or removed.
#[cfg(feature = "postgres")]
fn copy_cause(e: openseat_store::copy::CopyError) -> String {
    match e {
        openseat_store::copy::CopyError::Store(e) => e.to_string(),
        other => other.to_string(),
    }
}

/// A member that is not ended and whose heartbeat is fresh, as a message
/// names it: a Hub that runs on the database. `None` as well when the
/// database has no members yet or cannot be read.
#[cfg(feature = "postgres")]
async fn serving_member(store: &openseat_store::postgres::PgStore) -> Option<String> {
    use openseat_store::repo::MemberRepo;
    let now = store.database_now().await.ok()?;
    store
        .members()
        .await
        .ok()?
        .into_iter()
        .find(|(member, beat)| {
            !member.state.is_ended()
                && beat
                    .as_ref()
                    .is_some_and(|beat| now.saturating_sub(beat.beat_at) < 30_000)
        })
        .map(|(member, _)| {
            format!(
                "the node `{}`, member {}, pid {}",
                member.name,
                member.id.as_str(),
                member.host.pid
            )
        })
}

/// The refusal of a command while a Hub runs on the PostgreSQL database
/// with the marker of a copy back pending (C65(1), C67(2)). The Hub
/// started because the copy did not commit, and left the marker because
/// of what is beside the place. It settles the marker only at a start, so
/// removing the file is not enough: the Hub must be restarted.
#[cfg(feature = "postgres")]
fn pending_under_a_hub(data_dir: &Path, sqlite: &Path, holder: &str) -> String {
    let beside = beside_place(sqlite);
    with_code(
        format!(
            "{} says that a `db copy` back from this database to SQLite was under way, and a \
             Hub runs on this database with that marker pending ({holder}). That copy did not \
             commit; the Hub left the marker because it could not read or remove what the \
             copy left at {}, and its log says why. The Hub settles the marker only when it \
             starts. Remove {} and its side files (-journal, -wal, -shm), or what keeps them \
             from being removed, and then restart the Hub: removing them is not enough while \
             the Hub runs",
            data_dir.join(MOVED_MARKER).display(),
            beside.display(),
            beside.display()
        ),
        ErrorCode::StorageDatabaseMoved,
    )
}

/// What is logged for a side file beside the place that a copy back
/// which committed could not remove (C67(1)).
#[cfg(feature = "postgres")]
pub(crate) fn side_file_left(side: &openseat_store::sqlite::copy::SideFileLeft) -> String {
    format!(
        "the copy back's SQLite database is in place. A side file an earlier copy left \
         beside it could not be removed: {}. It is left: it is no part of the database in \
         place, and nothing reads it. Remove {} when you can",
        side.why,
        side.path.display()
    )
}

/// What a Hub on PostgreSQL says at each start while the marker of a copy
/// back that did not commit stays pending because of what is beside the
/// place (C65(1)).
#[cfg(feature = "postgres")]
fn left_beside(marker: &Path, beside: &Path, why: &str) -> String {
    format!(
        "{} says that a `db copy` back to SQLite was under way. The PostgreSQL database is \
         not marked as left and no SQLite database is in place: that copy did not commit, and \
         the installation is on PostgreSQL. What the copy left at {} could not be read or \
         removed: {why}. It is left, and the marker stays pending: the Hub goes on. Remove {} \
         and its side files (-journal, -wal, -shm), or what keeps them from being removed; \
         the next start then settles the marker",
        marker.display(),
        beside.display(),
        beside.display()
    )
}

/// The refusal of a pending copy back whose source carries this copy's
/// mark and whose file is beside its place, where it cannot be put there
/// without the risk of replacing a file (C63(4), C64(3), (5)). `why` is
/// the store's text: the system's error and what it can mean.
#[cfg(feature = "postgres")]
pub(crate) fn no_safe_rename(
    data_dir: &Path,
    sqlite: &openseat_store::sqlite::copy::SqliteTarget,
    database: &config::DatabaseConfig,
    mark: &openseat_store::postgres::LeftMark,
    why: &str,
) -> String {
    with_code(
        format!(
            "{} says that a `db copy` back to SQLite was under way, and the PostgreSQL database \
             is marked as left by that copy, but its SQLite database cannot be put in place: \
             {why}. The mark says: {}. Every settling here fails the same way until that \
             changes. If the host refuses the link, settle as the owner of the file, or as \
             root; if the file is marked immutable or append-only, clear that mark first \
             (`chattr -i -a`). If the file system makes no such rename, move the data \
             directory, with {} and {MOVED_MARKER} in it, to a file system that does (any \
             local Linux file system does): keep no second copy of the directory, and make server.data_dir in both \
             configurations name the new place, or mount the new file system at the old one. \
             Then run the same `db copy` again, or start the Hub with the PostgreSQL \
             configuration: either puts the file in place. If the file is lost on the way, \
             the PostgreSQL database still holds the installation as the copy read it: make \
             the copy again from it, with the data directory on such a file system, in two \
             steps.\n{}",
            data_dir.join(MOVED_MARKER).display(),
            mark.described(),
            sqlite.beside().display(),
            dump_and_restore(sqlite, database)
        ),
        ErrorCode::StorageDatabaseMoved,
    )
}

/// Refuses to use a PostgreSQL database for this data directory when the
/// directory says the installation's database is another one (C51,
/// C59(1), C60(5), C61(3)): a final marker that names another
/// installation than `installation`, the one the database holds; a
/// pending marker that names another database, or this one when the
/// caller does not settle it (`pending_passes`); a marker that cannot be
/// read (C59(7)); the SQLite database of the data directory without a
/// marker. The database's own mark is read by [`refuse_left`]. `sqlite`
/// is the place of the SQLite database (`Layout::database`), which is not
/// in the data directory when `server.state_dir` is set.
pub fn refuse_on_postgres(
    data_dir: &Path,
    sqlite: &Path,
    database: &config::DatabaseConfig,
    installation: Option<&str>,
    pending_passes: bool,
) -> Result<(), String> {
    let marker = data_dir.join(MOVED_MARKER);
    let refusal = |why: String| Err(with_code(why, ErrorCode::StorageDatabaseMoved));
    let this = || {
        format!(
            "the schema {} of the database {} on {} (port {}), which holds {}",
            database.schema,
            database.name,
            database.host.as_deref().unwrap_or_default(),
            database.port,
            installation.map_or("no installation".to_owned(), |id| format!(
                "the installation {id}"
            ))
        )
    };
    match moved(data_dir) {
        Err(why) => refusal(format!(
            "{why}. It is read as a marker that this installation's database is another one. \
             Look at it; remove it only when no `db copy` moved this installation"
        )),
        Ok(Moved::Pending(to)) if !to.names_table(database) => refusal(format!(
            "{} says that a `db copy` with {} was under way, not with {}. Run that `db copy` \
             again, which settles it",
            marker.display(),
            to.described(),
            this()
        )),
        Ok(Moved::Pending(_)) if pending_passes => Ok(()),
        Ok(Moved::Pending(to)) if to.way == Way::ToSqlite => {
            // What a Hub that started left with the marker (C65(1)).
            let beside = beside_place(sqlite);
            let left = std::iter::once(beside.clone())
                .chain(["-journal", "-wal", "-shm"].iter().map(|suffix| {
                    let mut name = beside.as_os_str().to_owned();
                    name.push(suffix);
                    std::path::PathBuf::from(name)
                }))
                .any(|path| std::fs::symlink_metadata(path).is_ok());
            let beside_said = if left {
                format!(
                    ". A Hub that finds that the copy did not commit starts on PostgreSQL and \
                     leaves this marker for as long as it cannot read or remove what is at {}: \
                     when a start left the marker, its log says why; remove that file and its \
                     side files (-journal, -wal, -shm), or what keeps them from being removed",
                    beside.display()
                )
            } else {
                String::new()
            };
            refusal(format!(
                "{} says that a `db copy` back from this database to SQLite was under way and \
                 may have committed. Run the same `db copy` again, or start the Hub with this \
                 configuration: either settles it{beside_said}",
                marker.display()
            ))
        }
        Ok(Moved::Pending(_)) => refusal(format!(
            "{} says that a `db copy` into this database was under way and may have committed. \
             Run the same `db copy` again, or start the Hub with this configuration: either \
             settles it",
            marker.display()
        )),
        Ok(Moved::Final(to)) if !to.names_installation(installation) => refusal(format!(
            "{} says that this installation moved to {}; this configuration names {}. Use the \
             configuration of the installation's database",
            marker.display(),
            to.described(),
            this()
        )),
        Ok(Moved::Final(_)) => Ok(()),
        Ok(Moved::No) if std::fs::symlink_metadata(sqlite).is_ok() => refusal(format!(
            "the data directory {} holds the SQLite database {} and no {MOVED_MARKER} that \
             says the installation moved to PostgreSQL: the installation is on SQLite, or was \
             copied back to it. Use the configuration with [database] kind = \"sqlite\", or \
             move the installation to this database with `db copy`",
            data_dir.display(),
            sqlite.display()
        )),
        Ok(Moved::No) => Ok(()),
    }
}

/// What a PostgreSQL database and the data directory say before anything
/// is written to it (C60(5), C61(2), C61(3)): the database's mark, then
/// the data directory's marker read against the installation the database
/// holds. What the database says of its installation.
#[cfg(feature = "postgres")]
pub async fn refuse_postgres_database(
    store: &openseat_store::postgres::PgStore,
    data_dir: &Path,
    sqlite: &Path,
    database: &config::DatabaseConfig,
    pending_passes: bool,
) -> Result<InstallationPeek, String> {
    let peek = store
        .peek_installation()
        .await
        .map_err(|e| store_refusal(&e))?;
    if peek.tables {
        refuse_left_for(
            store.left().await.map_err(|e| store_refusal(&e))?,
            data_dir,
            sqlite,
            database,
        )?;
    }
    refuse_on_postgres(
        data_dir,
        sqlite,
        database,
        peek.id.as_deref(),
        pending_passes,
    )?;
    Ok(peek)
}

/// Makes a change to the directory's entries durable.
pub(crate) fn sync_dir(dir: &Path) {
    if let Ok(dir) = std::fs::File::open(dir) {
        let _ = dir.sync_all();
    }
}

/// The installation's id the data directory holds, if any. An empty file
/// is refused: a crash while it was written could have left one, before
/// it was written by a rename.
pub(crate) fn read_kept(data_dir: &Path) -> Result<Option<String>, String> {
    let file = data_dir.join(INSTALLATION_FILE);
    match std::fs::read_to_string(&file) {
        Ok(text) if text.trim().is_empty() => Err(with_code(
            format!(
                "{} is empty. Remove it: the Hub writes the database's installation id into it \
                 at its next start",
                file.display()
            ),
            ErrorCode::StorageInstallationMismatch,
        )),
        Ok(text) => Ok(Some(text.trim().to_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} cannot be read: {e}", file.display())),
    }
}

fn mismatch(data_dir: &Path, kept: &str, id: &str) -> String {
    with_code(
        format!(
            "the data directory {} belongs to the installation {kept}, and the database to the \
             installation {id}: the data directory and the database are of two installations. \
             Use the data directory of this database",
            data_dir.display()
        ),
        ErrorCode::StorageInstallationMismatch,
    )
}

/// Compares the data directory's installation id with what the database
/// says before anything is migrated (C48, C56). Refuses two ids that
/// differ, and a data directory with an id beside a new database. Answers
/// the id a database that had tables and has no id yet takes: one of the
/// previous release, or a backup of it restored.
fn compare_installation(
    kept: Option<&str>,
    peek: &InstallationPeek,
    data_dir: &Path,
) -> Result<Option<String>, String> {
    match (kept, peek.id.as_deref()) {
        (Some(kept), Some(id)) if kept != id => Err(mismatch(data_dir, kept, id)),
        (Some(kept), None) if !peek.tables => Err(with_code(
            format!(
                "the data directory {} belongs to the installation {kept}, and the database is \
                 new: the data directory and the database are of two installations. Use the \
                 database of this data directory, or a new data directory",
                data_dir.display()
            ),
            ErrorCode::StorageInstallationMismatch,
        )),
        (Some(kept), None) => Ok(Some(kept.to_owned())),
        _ => Ok(None),
    }
}

/// Checks the database's installation id against the data directory's
/// once more, and writes it when the data directory has none (C48).
async fn keep_installation(store: &HubStore, data_dir: &Path) -> Result<(), String> {
    let id = store
        .installation_id()
        .await
        .map_err(|e| store_refusal(&e))?;
    match read_kept(data_dir)? {
        Some(kept) if kept == id => Ok(()),
        Some(kept) => Err(mismatch(data_dir, &kept, &id)),
        None => write_private(&data_dir.join(INSTALLATION_FILE), &format!("{id}\n")),
    }
}

/// Gives a file just made in a data directory to the directory's owner,
/// where this process may: a marker that `db copy` writes as root stays
/// readable by the Hub's own user (C61(5)). Best effort: a user who is not
/// root keeps its own files, which it made in a directory it may write.
fn give_to_directory_owner(made: &std::fs::File, file: &Path) {
    use std::os::unix::fs::MetadataExt;
    let Some(dir) = file.parent() else { return };
    let (Ok(owner), Ok(mine)) = (std::fs::metadata(dir), made.metadata()) else {
        return;
    };
    if (owner.uid(), owner.gid()) != (mine.uid(), mine.gid())
        && let Err(e) = std::os::unix::fs::fchown(made, Some(owner.uid()), Some(owner.gid()))
    {
        tracing::debug!(
            "{} is left to its maker; it cannot be given to the owner of {}: {e}",
            file.display(),
            dir.display()
        );
    }
}

/// Writes `text` into `file` for its owner alone, whole or not at all: a
/// file beside it, synced, then renamed over it (C56).
pub(crate) fn write_private(file: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let failed = |e: std::io::Error| format!("{} cannot be written: {e}", file.display());
    let mut beside = file.as_os_str().to_owned();
    beside.push(".new");
    let beside = std::path::PathBuf::from(beside);
    match std::fs::remove_file(&beside) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(failed(e)),
    }
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&beside)
        .map_err(failed)?;
    give_to_directory_owner(&out, file);
    out.write_all(text.as_bytes()).map_err(failed)?;
    out.sync_all().map_err(failed)?;
    drop(out);
    std::fs::rename(&beside, file).map_err(failed)?;
    if let Some(dir) = file.parent()
        && let Ok(dir) = std::fs::File::open(dir)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn ms(at: Duration) -> u64 {
    u64::try_from(at.as_millis()).unwrap_or(u64::MAX)
}

/// The database's hold of one process, renewed in the background from the
/// moment it was taken: on PostgreSQL the `hub` lease, on SQLite the lock
/// on the file, which needs nothing (C56).
pub struct Holding {
    kind: DatabaseKind,
    hold: tokio::sync::Mutex<Option<HubHold>>,
    /// When the last renewal that succeeded was sent, in ms on
    /// [`lease_clock`].
    renewed_at: AtomicU64,
    /// Set once another holder has the lease: the Hub leaves.
    lost: tokio::sync::watch::Sender<bool>,
    /// Whether the last renewal failed: said once, not every second.
    failing: std::sync::atomic::AtomicBool,
    /// The renewer.
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    /// A serving Hub holds no lease: it is a member, and every question
    /// is answered from its membership (C81).
    member: Option<Arc<crate::membership::Membership>>,
}

impl Holding {
    /// Holds `hold`, and renews it in the background if it is a lease.
    /// Must be called inside a tokio runtime.
    pub fn start(kind: DatabaseKind, hold: HubHold) -> Arc<Holding> {
        let is_lease = hold.is_lease();
        let renewed_at = hold.renewed_at().unwrap_or_else(lease_clock);
        let holding = Arc::new(Holding {
            kind,
            hold: tokio::sync::Mutex::new(Some(hold)),
            renewed_at: AtomicU64::new(ms(renewed_at)),
            lost: tokio::sync::watch::channel(false).0,
            failing: std::sync::atomic::AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
            member: None,
        });
        if is_lease {
            let weak = Arc::downgrade(&holding);
            let renewer = tokio::spawn(async move {
                let mut failed = false;
                loop {
                    let wait = {
                        let Some(holding) = weak.upgrade() else {
                            return;
                        };
                        if failed {
                            RETRY_EVERY
                        } else {
                            RENEW_EVERY.saturating_sub(holding.age())
                        }
                    };
                    tokio::time::sleep(wait).await;
                    let Some(holding) = weak.upgrade() else {
                        return;
                    };
                    failed = !holding.renew().await;
                    if holding.is_lost() {
                        return;
                    }
                }
            });
            *holding.lock() = vec![renewer.abort_handle()];
        }
        holding
    }

    /// The hold of a serving Hub: its membership (C81).
    pub fn of_member(member: Arc<crate::membership::Membership>) -> Arc<Holding> {
        Arc::new(Holding {
            kind: member.kind(),
            hold: tokio::sync::Mutex::new(None),
            renewed_at: AtomicU64::new(0),
            lost: tokio::sync::watch::channel(false).0,
            failing: std::sync::atomic::AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
            member: Some(member),
        })
    }

    /// The membership, for a serving Hub; `None` for a command.
    pub fn member(&self) -> Option<&Arc<crate::membership::Membership>> {
        self.member.as_ref()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<tokio::task::AbortHandle>> {
        self.tasks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Which database is held.
    pub fn kind(&self) -> DatabaseKind {
        self.kind
    }

    /// Whether `/ready` may answer `200`: a serving Hub is an active
    /// member, or rejoins and was one (C92); a command holds its lease.
    pub fn serves(&self) -> bool {
        match &self.member {
            Some(member) => member.serves(),
            None => !self.is_lost(),
        }
    }

    /// Whether `/serving` may answer `200`: as [`Holding::serves`], and
    /// also a member that drains (piece 5.2e1, C80).
    pub fn serving(&self) -> bool {
        match &self.member {
            Some(member) => member.serving(),
            None => !self.is_lost(),
        }
    }

    /// Why the Hub left, once [`Holding::is_lost`].
    pub fn left_text(&self) -> String {
        match &self.member {
            Some(member) => member.left_text(),
            None => format!(
                "the Hub left: another holds the database's lease now ({})",
                ErrorCode::StorageDatabaseInUse.as_str()
            ),
        }
    }

    /// Ends the member at an orderly stop of a serving Hub (C111):
    /// `running` says whether instances or runs go on. A command's lease
    /// is given up.
    pub async fn leave(&self, running: bool) {
        match &self.member {
            Some(member) => member.leave(running).await,
            None => self.release(running).await,
        }
    }

    /// How long since the last renewal that succeeded was sent; zero on
    /// SQLite.
    pub fn age(&self) -> Duration {
        if let Some(member) = &self.member {
            return member.age();
        }
        if self.kind == DatabaseKind::Sqlite {
            return Duration::ZERO;
        }
        let renewed = Duration::from_millis(self.renewed_at.load(Ordering::SeqCst));
        lease_clock().saturating_sub(renewed)
    }

    /// Whether the Hub may start work and write: it holds the database,
    /// renewed within [`STOP_WORK_AFTER`]. The store itself refuses
    /// writes past then (C56).
    pub fn can_work(&self) -> bool {
        if let Some(member) = &self.member {
            return member.can_work();
        }
        !self.is_lost() && self.age() <= STOP_WORK_AFTER
    }

    /// Whether this process still holds what it holds: as
    /// [`crate::membership::Membership::is_current`] for a member, and
    /// otherwise its lease is not lost and was renewed within
    /// [`STOP_WORK_AFTER`] (piece 6.1-G).
    pub fn is_current(&self) -> bool {
        if let Some(member) = &self.member {
            return member.is_current();
        }
        !self.is_lost() && self.age() <= STOP_WORK_AFTER
    }

    /// Whether the Hub may end what it runs: as [`Holding::can_work`], and
    /// also while the member drains (stage 5, piece 5.2e1).
    pub fn can_wind_down(&self) -> bool {
        if let Some(member) = &self.member {
            return member.can_wind_down();
        }
        self.can_work()
    }

    /// Whether another holder has the lease; for a serving Hub, whether
    /// it is no member and will not be one again. A member that was
    /// declared gone rejoins, and is not lost meanwhile (C92).
    pub fn is_lost(&self) -> bool {
        if let Some(member) = &self.member {
            return member.is_lost();
        }
        *self.lost.borrow()
    }

    /// Ends with `true` once [`Holding::is_lost`].
    pub fn lost(&self) -> tokio::sync::watch::Receiver<bool> {
        match &self.member {
            Some(member) => member.lost(),
            None => self.lost.subscribe(),
        }
    }

    /// One renewal. Whether it succeeded.
    async fn renew(&self) -> bool {
        let mut guard = self.hold.lock().await;
        let Some(hold) = guard.as_mut() else {
            return true;
        };
        let was_late = self.age() > STOP_WORK_AFTER;
        match hold.renew().await {
            Ok(()) => {
                self.failing.store(false, Ordering::SeqCst);
                if let Some(at) = hold.renewed_at() {
                    self.renewed_at.store(ms(at), Ordering::SeqCst);
                }
                if was_late {
                    tracing::info!(
                        "the database's lease is renewed again: this Hub starts work and writes \
                         again"
                    );
                }
                true
            }
            Err(StoreError::HeldElsewhere(why)) => {
                tracing::error!(
                    "{}: this Hub leaves, and leaves its runs and instances as they are",
                    with_code(why, ErrorCode::StorageDatabaseInUse)
                );
                self.lost.send_replace(true);
                false
            }
            Err(e) => {
                let age = self.age();
                let first = !self.failing.swap(true, Ordering::SeqCst);
                if !was_late && age > STOP_WORK_AFTER {
                    tracing::error!(
                        "the database's lease was last renewed {} s ago: this Hub starts no \
                         work and answers writes 503 until it is renewed; its apps and jobs \
                         keep running ({e})",
                        age.as_secs()
                    );
                } else if first {
                    tracing::warn!(
                        "the database's lease was not renewed: {e}; tried again each second"
                    );
                }
                false
            }
        }
    }

    /// Stops renewing, and does not give the hold up: what a process that
    /// stalls or is killed does (tests).
    #[cfg(all(test, feature = "postgres"))]
    pub(crate) fn stop_renewing(&self) {
        for task in self.lock().drain(..) {
            task.abort();
        }
    }

    /// Gives the hold up, on a clean stop: the next Hub starts at once.
    /// `running` says of a member whether something of its node may go on: a
    /// start that is refused after it joined has adopted nothing, and does
    /// not know. A command's lease has no node.
    pub async fn release(&self, running: bool) {
        if let Some(member) = &self.member {
            member.leave(running).await;
            return;
        }
        for task in self.lock().drain(..) {
            task.abort();
        }
        if let Some(hold) = self.hold.lock().await.take()
            && let Err(e) = hold.release().await
        {
            tracing::warn!("the database's lease was not given up: {e}");
        }
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        for task in self.lock().drain(..) {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn config(dir: &Path) -> HubConfig {
        HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
            dir.display()
        ))
        .unwrap()
    }

    async fn opened(config: &HubConfig) -> Result<Opened, String> {
        let layout = crate::config::layout(config);
        crate::startup::ensure_layout(&layout).unwrap();
        open(config, &layout, &holder("test"), Duration::ZERO).await
    }

    fn kept(config: &HubConfig) -> PathBuf {
        crate::config::layout(config)
            .data_dir()
            .join(INSTALLATION_FILE)
    }

    use std::path::PathBuf;

    /// What a database file holds of migration 38: the record, and the
    /// lock's table.
    async fn has_migration_38(config: &HubConfig) -> (i64, i64) {
        let database = crate::config::layout(config).database();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&database)
                    .read_only(true),
            )
            .await
            .unwrap();
        let recorded: i64 =
            sqlx::query_scalar("SELECT count(*) FROM schema_migrations WHERE number = 38")
                .fetch_one(&pool)
                .await
                .unwrap();
        let table: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'hub_lock'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        openseat_store::sqlite::close_test_pool(&pool).await;
        (recorded, table)
    }

    /// C94: a Hub outside the cluster that finds a database below
    /// migration 38 refuses it before it migrates anything, and says to
    /// move by the documented procedure; the database stays as it was. A
    /// Hub that is not outside migrates it as before.
    #[tokio::test]
    async fn a_hub_outside_refuses_a_database_below_migration_38_before_it_migrates() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path());
        opened(&config).await.unwrap().finish().await;
        let database = crate::config::layout(&config).database();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database))
            .await
            .unwrap();
        for undo in [
            openseat_store::testing_galaxies::UNDO_ON_SQLITE,
            "DROP TABLE roles",
            "DROP TABLE access_revision",
            "ALTER TABLE groups DROP COLUMN server_role",
            "DELETE FROM schema_migrations WHERE number = 39",
            "DROP TABLE hub_lock",
            "DELETE FROM schema_migrations WHERE number = 38",
        ] {
            sqlx::query(undo).execute(&pool).await.unwrap();
        }
        openseat_store::sqlite::close_test_pool(&pool).await;
        assert_eq!(has_migration_38(&config).await, (0, 0));

        let entry = config.backends.first_mut().unwrap();
        entry.kind = openseat_types::config::BackendKind::Kubernetes;
        entry.api_server = Some("https://127.0.0.1:1".to_owned());
        assert!(config.kubernetes_outside());
        let refused = opened(&config).await.err().expect("refused");
        assert!(refused.contains("at schema 37"), "{refused}");
        assert!(refused.contains("documented procedure"), "{refused}");
        assert_eq!(
            has_migration_38(&config).await,
            (0, 0),
            "nothing was migrated"
        );
        // Again: still refused, still untouched.
        assert!(opened(&config).await.is_err());
        assert_eq!(has_migration_38(&config).await, (0, 0));

        // Not outside: migrated as before.
        let entry = config.backends.first_mut().unwrap();
        entry.kind = openseat_types::config::BackendKind::Process;
        entry.api_server = None;
        opened(&config).await.unwrap().finish().await;
        assert_eq!(has_migration_38(&config).await, (1, 1));
        // And a Hub outside takes a database that has it.
        let entry = config.backends.first_mut().unwrap();
        entry.kind = openseat_types::config::BackendKind::Kubernetes;
        entry.api_server = Some("https://127.0.0.1:1".to_owned());
        opened(&config).await.unwrap().finish().await;
    }

    /// With `server.state_dir` the SQLite database is not in the data
    /// directory: a PostgreSQL configuration is refused for the file in
    /// its own place, wherever that is.
    #[test]
    fn a_sqlite_database_in_the_state_directory_refuses_postgres() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let layout = Layout::new(&data, dir.path().join("run")).with_state_dir(&state);
        let database = config(dir.path()).database;
        assert!(refuse_on_postgres(&data, &layout.database(), &database, None, false).is_ok());
        std::fs::write(layout.database(), b"").unwrap();
        let why =
            refuse_on_postgres(&data, &layout.database(), &database, None, false).unwrap_err();
        assert!(
            why.contains(&layout.database().display().to_string()),
            "{why}"
        );
        // The file of the data directory itself is not what is looked at.
        assert!(!data.join("hub.db").exists());
    }

    #[test]
    fn two_ids_differ_and_a_new_database_beside_an_id_are_refused() {
        let dir = Path::new("/data");
        let peek = |tables, id: Option<&str>| InstallationPeek {
            tables,
            id: id.map(str::to_owned),
            schema: None,
        };
        assert!(compare_installation(Some("a"), &peek(true, Some("b")), dir).is_err());
        assert!(compare_installation(Some("a"), &peek(false, None), dir).is_err());
        assert_eq!(
            compare_installation(Some("a"), &peek(true, None), dir),
            Ok(Some("a".to_owned()))
        );
        assert_eq!(
            compare_installation(Some("a"), &peek(true, Some("a")), dir),
            Ok(None)
        );
        assert_eq!(compare_installation(None, &peek(true, None), dir), Ok(None));
        assert_eq!(
            compare_installation(None, &peek(false, None), dir),
            Ok(None)
        );
    }

    /// C61(5): a marker written by root in a data directory of another
    /// user is that user's, so that the Hub can read it; a user who is not
    /// root keeps its own (best effort). The test of the first needs root.
    #[test]
    fn a_marker_is_given_to_the_owner_of_the_data_directory() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let root = rustix::process::geteuid().is_root();
        if root {
            std::os::unix::fs::chown(dir.path(), Some(65534), Some(65534)).unwrap();
        }
        let marker = dir.path().join(MOVED_MARKER);
        write_private(&marker, "state = \"final\"\n").unwrap();
        let meta = std::fs::metadata(&marker).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        let owner = std::fs::metadata(dir.path()).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (owner.uid(), owner.gid()));
        if !root {
            eprintln!("skipped in part: the hand-over to another owner needs root");
        }
    }

    /// L-3: written whole by a rename, for its owner alone; an empty file
    /// is refused with what to do.
    #[test]
    fn the_id_file_is_written_whole_for_its_owner_and_an_empty_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(INSTALLATION_FILE);
        write_private(&file, "abc\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "abc\n");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!dir.path().join("installation_id.new").exists());
        assert_eq!(read_kept(dir.path()), Ok(Some("abc".to_owned())));
        std::fs::write(&file, "\n").unwrap();
        let refused = read_kept(dir.path()).unwrap_err();
        assert!(refused.contains("is empty"), "{refused}");
        assert!(
            refused.contains("storage.installation_mismatch"),
            "{refused}"
        );
    }

    /// M-2, C56(6): a database of the release before the installation id
    /// (an upgrade, or a backup of it restored) takes the id its data
    /// directory holds; another id is refused before anything is migrated.
    #[tokio::test]
    async fn a_restored_database_of_the_previous_release_takes_the_data_directory_s_id() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let first = opened(&config).await.unwrap();
        let id = first.store.installation_id().await.unwrap();
        first.finish().await;
        assert_eq!(
            std::fs::read_to_string(kept(&config)).unwrap(),
            format!("{id}\n")
        );
        // The database as the previous release left it.
        let database = crate::config::layout(&config).database();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database))
            .await
            .unwrap();
        for undo in [
            openseat_store::testing_galaxies::UNDO_ON_SQLITE,
            "DROP TABLE roles",
            "DROP TABLE access_revision",
            "ALTER TABLE groups DROP COLUMN server_role",
            "DELETE FROM schema_migrations WHERE number = 39",
            "DROP TABLE hub_lock",
            "DELETE FROM schema_migrations WHERE number = 38",
            "DROP INDEX remote_instances_member",
            "DROP TABLE remote_room",
            "DROP TABLE remote_capacity",
            "DELETE FROM schema_migrations WHERE number = 37",
            "DROP TABLE remote_sweeps",
            "DELETE FROM schema_migrations WHERE number = 36",
            "DROP TABLE member_pods",
            "DROP INDEX remote_instances_ended",
            "DROP INDEX remote_instances_holder",
            "DROP TABLE remote_instances",
            "DELETE FROM schema_migrations WHERE number = 35",
            "ALTER TABLE schema_migrations DROP COLUMN release_serial",
            "DELETE FROM schema_migrations WHERE number = 34",
            "ALTER TABLE nodes DROP COLUMN drained_at",
            "DELETE FROM schema_migrations WHERE number = 33",
            "ALTER TABLE deployments DROP COLUMN notify_written",
            "DELETE FROM schema_migrations WHERE number = 32",
            "DROP TABLE notify_outbox",
            "DROP TABLE space_notify",
            "ALTER TABLE sources DROP COLUMN early_polled_at",
            "ALTER TABLE sources DROP COLUMN poll_requested_at",
            "ALTER TABLE runs DROP COLUMN hook_id",
            "DROP TABLE space_hooks",
            "DELETE FROM schema_migrations WHERE number = 31",
            "ALTER TABLE installation DROP COLUMN confirmed_by",
            "ALTER TABLE installation DROP COLUMN confirmed_at",
            "DELETE FROM schema_migrations WHERE number = 30",
            "ALTER TABLE changes DROP COLUMN note",
            "DELETE FROM schema_migrations WHERE number = 29",
            "DROP TABLE review_proofs",
            "DELETE FROM schema_migrations WHERE number = 28",
            "DROP TABLE reviews",
            "DELETE FROM schema_migrations WHERE number = 27",
            "DROP TABLE dashboard_tokens",
            "DROP TABLE dashboard_codes",
            "DELETE FROM schema_migrations WHERE number = 26",
            "DELETE FROM schema_migrations WHERE number = 25",
            "DROP TABLE cache_claims",
            "DROP TABLE old_trees",
            "DROP TABLE environment_builds",
            "DROP TABLE environment_claims",
            "DELETE FROM schema_migrations WHERE number = 24",
            "DROP TABLE bound_instances",
            "DROP TABLE placement_entries",
            "DELETE FROM schema_migrations WHERE number = 23",
            "ALTER TABLE runs DROP COLUMN has_deadline",
            "DELETE FROM schema_migrations WHERE number = 22",
            "DROP TABLE space_placement",
            "DROP TABLE node_beats",
            "DROP TABLE nodes",
            "DELETE FROM schema_migrations WHERE number = 21",
            "DROP TABLE installation",
            "DELETE FROM schema_migrations WHERE number = 20",
        ] {
            sqlx::query(undo).execute(&pool).await.unwrap();
        }
        openseat_store::sqlite::close_test_pool(&pool).await;
        let again = opened(&config).await.unwrap();
        assert_eq!(again.store.installation_id().await.unwrap(), id);
        again.finish().await;
        // Another installation's id is refused, and nothing is migrated.
        std::fs::write(kept(&config), "another\n").unwrap();
        let refused = opened(&config).await.err().unwrap();
        assert!(
            refused.contains("storage.installation_mismatch"),
            "{refused}"
        );
        // A data directory with an id beside a new database is refused,
        // and no database is made.
        std::fs::write(kept(&config), format!("{id}\n")).unwrap();
        std::fs::remove_file(&database).unwrap();
        let refused = opened(&config).await.err().unwrap();
        assert!(refused.contains("the database is new"), "{refused}");
        assert!(!database.exists(), "a database was made before the check");
    }

    /// M-6, stage 5 C57(7): a command that writes, and works longer than
    /// the 20 s the store writes for after a renewal, keeps writing: its
    /// lease is renewed from the take while it works.
    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_writing_command_that_outlasts_twenty_seconds_keeps_writing() {
        use openseat_store::repo::LeaseRepo;
        let Some(server) = openseat_store::testing_postgres::server_or_skip(
            "a_writing_command_that_outlasts_twenty_seconds_keeps_writing",
        ) else {
            return;
        };
        let db = server.fresh().await;
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n{1}",
            dir.path().display(),
            db.database_table(&dir.path().join("pg-password")),
        );
        let config = HubConfig::parse(&text).unwrap();
        crate::startup::ensure_layout_for(&crate::config::layout(&config), false).unwrap();
        let opened = open_for_command(&config, "a-test-command").await.unwrap();
        let started = std::time::Instant::now();
        // Past the 20 s a renewal lets the store write for: the lease was
        // renewed meanwhile, which the age shows at some moment after
        // them (C58(5): no assertion at one fixed instant).
        tokio::time::sleep(STOP_WORK_AFTER + Duration::from_secs(1)).await;
        let mut renewed = false;
        while started.elapsed() < STOP_WORK_AFTER + Duration::from_secs(15) {
            if opened.holding.age() < STOP_WORK_AFTER {
                renewed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            renewed,
            "the lease was not renewed after {:?}",
            started.elapsed()
        );
        // A write after them succeeds; it is tried again for up to 10 s,
        // as a command's own write would be after a renewal that failed.
        let mut last = None;
        while started.elapsed() < STOP_WORK_AFTER + Duration::from_secs(25) {
            match opened
                .store
                .acquire_lease("probe", "test", 60_000, crate::state::now_ms())
                .await
            {
                Ok(_) => {
                    last = None;
                    break;
                }
                Err(e) => last = Some(e),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(last.is_none(), "no write after 20 s: {last:?}");
        assert!(started.elapsed() > STOP_WORK_AFTER);
        opened.finish().await;
    }

    /// [6.4-J] The server's system identifier is read on a connection of
    /// its own, before anything is opened: digits, the same at every call.
    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_servers_system_identifier_is_read_before_anything_is_opened() {
        let Some(server) = openseat_store::testing_postgres::server_or_skip(
            "the_servers_system_identifier_is_read_before_anything_is_opened",
        ) else {
            return;
        };
        let db = server.fresh().await;
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n{1}",
            dir.path().display(),
            db.database_table(&dir.path().join("pg-password")),
        );
        let config = HubConfig::parse(&text).unwrap();
        let first = system_identifier(&config).await.unwrap();
        assert!(
            !first.is_empty() && first.chars().all(|c| c.is_ascii_digit()),
            "{first}"
        );
        assert_eq!(system_identifier(&config).await.unwrap(), first);
    }
}
