//! The Hub's database: SQLite in the data directory, or PostgreSQL as
//! `[database]` says (stage 5, piece 5.1-C2).
//!
//! On PostgreSQL a Hub opens in the order of C44: it connects and checks
//! the server; migrates the schema only when it has no table yet; takes
//! the `hub` lease, waiting up to [`START_WAIT`] for another Hub's to run
//! out; and only then applies further migrations, so that a newer release
//! started beside a running Hub never migrates under it. The lease is
//! renewed every [`RENEW_EVERY`] for [`LEASE_TTL`]; a Hub whose last
//! renewal is older than [`STOP_WORK_AFTER`] stops starting work and
//! reports not ready, and a Hub that serves exits at [`LEASE_TTL`]. On
//! SQLite the lock on the file does the same, and nothing is renewed.
//!
//! Every Hub also checks its data directory: while `database_moved` exists
//! a Hub configured for SQLite refuses to start (C48), and the file
//! `installation_id` must hold the database's installation id; it is
//! written at the first start where it is absent.

use openseat_store::repo::StoreError;
use openseat_store::sqlite::SqliteStore;
use openseat_store::{DatabaseKind, HubHold, HubStore};
use openseat_types::ErrorCode;
use openseat_types::config::{self, HubConfig};
use openseat_types::paths::Layout;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the `hub` lease lasts without a renewal (C44).
pub const LEASE_TTL: Duration = Duration::from_secs(30);
/// How often the lease is renewed.
pub const RENEW_EVERY: Duration = Duration::from_secs(10);
/// After how long without a renewal the Hub stops starting work and
/// reports not ready.
pub const STOP_WORK_AFTER: Duration = Duration::from_secs(20);
/// The longest one renewal may take.
const RENEW_LIMIT: Duration = Duration::from_secs(5);
/// How long before the lease runs out a Hub that serves exits.
const EXIT_MARGIN: Duration = Duration::from_secs(1);
/// How often the stop and the exit are looked for.
const WATCH_EVERY: Duration = Duration::from_millis(500);
/// How long a starting Hub waits for another's lease to run out.
pub const START_WAIT: Duration = Duration::from_secs(35);

/// The marker `db copy` leaves in the data directory of an installation
/// that moved to PostgreSQL (C48).
pub const MOVED_MARKER: &str = "database_moved";
/// The file in the data directory that holds the installation's id.
pub const INSTALLATION_FILE: &str = "installation_id";

/// A database opened for one process, with what makes it this process's.
pub struct Opened {
    pub store: HubStore,
    pub hold: HubHold,
}

impl Opened {
    /// Gives the hold up and closes the store: the end of a command.
    pub async fn finish(self) {
        if let Err(e) = self.hold.release().await {
            tracing::warn!("the database's lease was not given up: {e}");
        }
        self.store.close().await;
    }
}

/// Opens the database for a command that writes beside the Hub
/// (`rotate-keys`, `backend open`, `backend assign`): it refuses at once
/// while a Hub holds the database (`storage.database_in_use`), and holds
/// it itself until [`Opened::finish`] (C44).
pub async fn open_for_command(config: &HubConfig, command: &str) -> Result<Opened, String> {
    let layout = crate::config::layout(config);
    open(config, &layout, &holder(command), Duration::ZERO)
        .await
        .map_err(|e| {
            format!(
                "{e}
`{command}`: run it while the Hub service is stopped."
            )
        })
}

/// A refusal with its code, as every start refusal is written.
fn with_code(message: impl std::fmt::Display, code: ErrorCode) -> String {
    format!("{message} ({})", code.as_str())
}

/// The message of a store that cannot be opened, with the code that fits
/// it. The text of the store's error names no secret (P5).
pub fn store_refusal(e: &StoreError) -> String {
    match e {
        StoreError::Unsupported(why) => with_code(
            format!("the database cannot be used: {why}"),
            ErrorCode::StorageDatabaseUnsupported,
        ),
        StoreError::HeldElsewhere(why) => with_code(
            format!("the database is in use: {why}"),
            ErrorCode::StorageDatabaseInUse,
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

/// Opens the database `config` names, as one process may: on SQLite with
/// the lock on its file, on PostgreSQL in the order of C44 with the `hub`
/// lease, waiting up to `wait` for another holder's to run out. Then
/// checks the data directory (C48). `holder` names this process in the
/// lease.
pub async fn open(
    config: &HubConfig,
    layout: &Layout,
    holder: &str,
    wait: Duration,
) -> Result<Opened, String> {
    let now = crate::state::now_ms();
    let opened = match config.database.kind {
        config::DatabaseKind::Sqlite => {
            refuse_moved(layout.data_dir())?;
            let store = SqliteStore::open(&layout.database(), now)
                .await
                .map_err(|e| {
                    format!("{e}. If a Hub is running on this data directory, stop it first.")
                })?;
            Opened {
                store: HubStore::from(store),
                hold: HubHold::File,
            }
        }
        config::DatabaseKind::Postgres => open_postgres(config, holder, wait, now).await?,
    };
    if let Err(why) = check_installation(&opened.store, layout.data_dir()).await {
        let Opened { store, hold } = opened;
        let _ = hold.release().await;
        store.close().await;
        return Err(why);
    }
    Ok(opened)
}

#[cfg(feature = "postgres")]
async fn open_postgres(
    config: &HubConfig,
    holder: &str,
    wait: Duration,
    now: i64,
) -> Result<Opened, String> {
    use openseat_store::postgres::{Migrations, PgStore};
    let settings =
        crate::environment::pg_settings(&config.database, rustix::process::geteuid().as_raw())?;
    tracing::info!("database: {}", settings.describe());
    let store = PgStore::open_with(&settings, now, Migrations::IfEmpty)
        .await
        .map_err(|e| store_refusal(&e))?;
    let hub_store = HubStore::from(store.clone());
    let hold = match take(&hub_store, holder, wait).await {
        Ok(hold) => hold,
        Err(why) => {
            store.close().await;
            return Err(why);
        }
    };
    // Under the lease: no other Hub uses the schema while it changes.
    if let Err(e) = store.migrate(now).await {
        let _ = hold.release().await;
        store.close().await;
        return Err(store_refusal(&e));
    }
    Ok(Opened {
        store: hub_store,
        hold,
    })
}

#[cfg(not(feature = "postgres"))]
async fn open_postgres(
    _config: &HubConfig,
    _holder: &str,
    _wait: Duration,
    _now: i64,
) -> Result<Opened, String> {
    Err(with_code(
        "database.kind is \"postgres\", and this build of the Hub was made without \
         PostgreSQL (the feature `postgres`)",
        ErrorCode::StorageDatabaseUnsupported,
    ))
}

/// Takes the `hub` lease, trying again each second while another holder
/// has it, for up to `wait`.
#[cfg(feature = "postgres")]
async fn take(store: &HubStore, holder: &str, wait: Duration) -> Result<HubHold, String> {
    let started = Instant::now();
    let ttl = i64::try_from(LEASE_TTL.as_millis()).unwrap_or(i64::MAX);
    let mut said = false;
    loop {
        match store.hold_hub(holder, ttl).await {
            Ok(hold) => return Ok(hold),
            Err(StoreError::HeldElsewhere(why)) if started.elapsed() < wait => {
                if !said {
                    tracing::warn!("{why}; waiting up to {} s for it", wait.as_secs());
                    said = true;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(e @ StoreError::HeldElsewhere(_)) => {
                return Err(format!(
                    "{}. Stop the other Hub, or wait until its lease has run out",
                    store_refusal(&e)
                ));
            }
            Err(e) => return Err(store_refusal(&e)),
        }
    }
}

/// Refuses a data directory that `db copy` moved to PostgreSQL (C48).
pub fn refuse_moved(data_dir: &Path) -> Result<(), String> {
    let marker = data_dir.join(MOVED_MARKER);
    if marker.exists() {
        return Err(with_code(
            format!(
                "{} exists: this installation was moved to PostgreSQL, and the SQLite \
                 database in {} is no longer its database. Use the configuration with \
                 [database] kind = \"postgres\"",
                marker.display(),
                data_dir.display()
            ),
            ErrorCode::StorageDatabaseMoved,
        ));
    }
    Ok(())
}

/// Compares the installation id of the database with the data
/// directory's, and writes the data directory's when it has none (C48).
async fn check_installation(store: &HubStore, data_dir: &Path) -> Result<(), String> {
    let id = store
        .installation_id()
        .await
        .map_err(|e| store_refusal(&e))?;
    let file = data_dir.join(INSTALLATION_FILE);
    match std::fs::read_to_string(&file) {
        Ok(kept) if kept.trim() == id => Ok(()),
        Ok(kept) => Err(with_code(
            format!(
                "the data directory {} belongs to the installation {}, and the database to \
                 the installation {id}: the data directory and the database are of two \
                 installations. Use the data directory of this database",
                data_dir.display(),
                kept.trim()
            ),
            ErrorCode::StorageInstallationMismatch,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::write(&file, format!("{id}\n"))
                .map_err(|e| format!("{} cannot be written: {e}", file.display()))
        }
        Err(e) => Err(format!("{} cannot be read: {e}", file.display())),
    }
}

/// The database's hold of one Hub, renewed in the background: on
/// PostgreSQL the `hub` lease, on SQLite the lock on the file, which
/// needs nothing.
pub struct Holding {
    kind: DatabaseKind,
    hold: tokio::sync::Mutex<Option<HubHold>>,
    started: Instant,
    /// Milliseconds after `started` of the last renewal.
    renewed: AtomicU64,
    /// Another holder took the lease.
    lost: AtomicBool,
    /// Whether the process exits when the lease is lost: a Hub that
    /// serves does, a test does not.
    exit_on_loss: AtomicBool,
    /// Set once work must stop.
    stopping: tokio::sync::watch::Sender<bool>,
    /// The renewer and the watchdog.
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
}

impl Holding {
    /// Holds `hold`, and renews it in the background if it is a lease.
    /// Must be called inside a tokio runtime.
    pub fn start(kind: DatabaseKind, hold: HubHold) -> Arc<Holding> {
        let is_lease = hold.is_lease();
        let holding = Arc::new(Holding {
            kind,
            hold: tokio::sync::Mutex::new(Some(hold)),
            started: Instant::now(),
            renewed: AtomicU64::new(0),
            lost: AtomicBool::new(false),
            exit_on_loss: AtomicBool::new(false),
            stopping: tokio::sync::watch::channel(false).0,
            tasks: Mutex::new(Vec::new()),
        });
        if is_lease {
            let weak = Arc::downgrade(&holding);
            let renewer = tokio::spawn(async move {
                let mut next = RENEW_EVERY;
                loop {
                    tokio::time::sleep(next).await;
                    let Some(holding) = weak.upgrade() else {
                        return;
                    };
                    holding.renew().await;
                    // Once a renewal fails, each second.
                    next = if holding.age() < RENEW_EVERY {
                        RENEW_EVERY
                    } else {
                        Duration::from_secs(1)
                    };
                }
            });
            // Apart from the renewals, which can wait for an answer: the
            // stop at 20 s and the exit at 30 s come on time (C44).
            let weak = Arc::downgrade(&holding);
            let watchdog = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(WATCH_EVERY).await;
                    let Some(holding) = weak.upgrade() else {
                        return;
                    };
                    holding.watch();
                }
            });
            *holding.lock() = vec![renewer.abort_handle(), watchdog.abort_handle()];
        }
        holding
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<tokio::task::AbortHandle>> {
        self.tasks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Which database is held.
    pub fn kind(&self) -> DatabaseKind {
        self.kind
    }

    /// Makes a lost lease end the process (a Hub that serves).
    pub fn exit_on_loss(&self) {
        self.exit_on_loss.store(true, Ordering::SeqCst);
    }

    /// How long since the hold was last taken or renewed.
    pub fn age(&self) -> Duration {
        let renewed = Duration::from_millis(self.renewed.load(Ordering::SeqCst));
        self.started.elapsed().saturating_sub(renewed)
    }

    /// Whether the Hub may go on starting work: it holds the database,
    /// renewed within [`STOP_WORK_AFTER`].
    /// Once it stopped work, a Hub does not start again: it exits.
    pub fn healthy(&self) -> bool {
        !self.lost.load(Ordering::SeqCst)
            && !*self.stopping.borrow()
            && (self.kind == DatabaseKind::Sqlite || self.age() <= STOP_WORK_AFTER)
    }

    /// Ends with `true` once work must stop.
    pub fn stopping(&self) -> tokio::sync::watch::Receiver<bool> {
        self.stopping.subscribe()
    }

    async fn renew(&self) {
        // A Hub that stopped work exits when its last renewal runs out.
        if *self.stopping.borrow() {
            return;
        }
        let mut guard = self.hold.lock().await;
        let Some(hold) = guard.as_mut() else {
            return;
        };
        match tokio::time::timeout(RENEW_LIMIT, hold.renew()).await {
            Ok(Ok(())) => {
                let at = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                self.renewed.store(at, Ordering::SeqCst);
            }
            Ok(Err(StoreError::HeldElsewhere(why))) => {
                tracing::error!(
                    "{}: this Hub stops",
                    with_code(why, ErrorCode::StorageDatabaseInUse)
                );
                self.lost.store(true, Ordering::SeqCst);
            }
            Ok(Err(e)) => tracing::warn!("the database's lease was not renewed: {e}"),
            Err(_) => tracing::warn!(
                "the database's lease was not renewed: no answer within {} s",
                RENEW_LIMIT.as_secs()
            ),
        }
        drop(guard);
        self.watch();
    }

    /// Stops work once the lease was not renewed for 20 s, or was lost,
    /// and ends the process before it can pass to another Hub.
    fn watch(&self) {
        if self.healthy() {
            return;
        }
        if !*self.stopping.borrow() {
            tracing::error!(
                "the database's lease was last renewed {} s ago ({}): this Hub stops starting \
                 work and reports not ready",
                self.age().as_secs(),
                ErrorCode::StorageDatabaseInUse.as_str()
            );
        }
        self.stopping.send_replace(true);
        if self.exit_on_loss.load(Ordering::SeqCst)
            && (self.lost.load(Ordering::SeqCst) || self.age() + EXIT_MARGIN >= LEASE_TTL)
        {
            tracing::error!(
                "the database's lease is lost ({}): this Hub exits",
                ErrorCode::StorageDatabaseInUse.as_str()
            );
            std::process::exit(1);
        }
    }

    /// Gives the hold up, on a clean stop: the next Hub starts at once.
    pub async fn release(&self) {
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
