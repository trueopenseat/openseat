//! The SQLite implementation: one file in the data directory, used by one
//! process.

mod accounts;
mod addresses;
mod backends;
pub mod copy;
mod dashboard;
mod deploys;
mod environments;
mod events;
mod foreign;
mod galaxies;
mod generated;
mod hooks;
mod host_accounts;
mod hub_socket;
mod images;
mod installation;
mod integrations;
mod leases;
mod mail;
mod members;
mod notify;
mod placement;
mod providers;
mod rebuilds;
mod remains;
mod remote;
mod reviews;
mod roles;
mod runs;
mod safeguards;
mod saml;
mod schedules;
mod schema;
mod sessions;
mod spaces;
mod variants;
mod volumes;

pub use events::EventWriter;
#[cfg(feature = "postgres")]
pub(crate) use members::now_ms;
pub use remote::RemoteFacts;
pub use safeguards::SafeguardFacts;
#[cfg(feature = "testing")]
pub(crate) use schema::describe;

use crate::model::Millis;
use crate::repo::{StoreError, StoreResult};
use sqlx::Row;
use sqlx::sqlite::{
    SqliteArguments, SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
    SqliteRow, SqliteSynchronous,
};
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

/// How `check` opens the database at `path` without leaving a file beside
/// it (C132(4)): run by root on a stopped Hub, it must not make the
/// database's side files, which the Hub's user could then not write.
/// Without `-wal` and `-shm` the file is opened immutable (SQLite makes
/// neither); with both it is opened read-only (it reads them and makes
/// nothing). One of the two alone is a database a Hub has open or left
/// half closed: then nothing is read, and the answer says why.
pub fn options_for_check(path: &Path) -> Result<SqliteConnectOptions, String> {
    let side = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        std::path::PathBuf::from(name).exists()
    };
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    match (side("-wal"), side("-shm")) {
        (false, false) => Ok(options.immutable(true)),
        (true, true) => Ok(options),
        _ => Err(format!(
            "{} has one of its side files (-wal, -shm) without the other: a Hub has it open, or \
             one stopped half way; it is read when both or neither are there",
            path.display()
        )),
    }
}
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

/// The migrations, in order. Forward-only: a file is never changed after a
/// release contains it.
const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../../migrations/sqlite/0001_initial.sql")),
    (2, include_str!("../../migrations/sqlite/0002_stage_2a.sql")),
    (3, include_str!("../../migrations/sqlite/0003_jobs.sql")),
    (
        4,
        include_str!("../../migrations/sqlite/0004_addresses.sql"),
    ),
    (
        5,
        include_str!("../../migrations/sqlite/0005_device_prefix.sql"),
    ),
    (
        6,
        include_str!("../../migrations/sqlite/0006_custom_domains.sql"),
    ),
    (
        7,
        include_str!("../../migrations/sqlite/0007_integrations.sql"),
    ),
    (
        8,
        include_str!("../../migrations/sqlite/0008_hub_socket.sql"),
    ),
    (
        9,
        include_str!("../../migrations/sqlite/0009_scheduler.sql"),
    ),
    (10, include_str!("../../migrations/sqlite/0010_mail.sql")),
    (11, include_str!("../../migrations/sqlite/0011_follow.sql")),
    (
        12,
        include_str!("../../migrations/sqlite/0012_foreign_bundles.sql"),
    ),
    (
        13,
        include_str!("../../migrations/sqlite/0013_connect_tokens.sql"),
    ),
    (14, include_str!("../../migrations/sqlite/0014_saml.sql")),
    (15, include_str!("../../migrations/sqlite/0015_params.sql")),
    (
        16,
        include_str!("../../migrations/sqlite/0016_variants.sql"),
    ),
    (
        17,
        include_str!("../../migrations/sqlite/0017_backends.sql"),
    ),
    (18, include_str!("../../migrations/sqlite/0018_podman.sql")),
    (19, include_str!("../../migrations/sqlite/0019_remains.sql")),
    (
        20,
        include_str!("../../migrations/sqlite/0020_installation.sql"),
    ),
    (21, include_str!("../../migrations/sqlite/0021_members.sql")),
    (
        22,
        include_str!("../../migrations/sqlite/0022_run_holder.sql"),
    ),
    (
        23,
        include_str!("../../migrations/sqlite/0023_placement.sql"),
    ),
    (24, include_str!("../../migrations/sqlite/0024_claims.sql")),
    (
        25,
        include_str!("../../migrations/sqlite/0025_bound_count.sql"),
    ),
    (
        26,
        include_str!("../../migrations/sqlite/0026_dashboard_token.sql"),
    ),
    (27, include_str!("../../migrations/sqlite/0027_reviews.sql")),
    (
        28,
        include_str!("../../migrations/sqlite/0028_review_proofs.sql"),
    ),
    (
        29,
        include_str!("../../migrations/sqlite/0029_change_note.sql"),
    ),
    (30, include_str!("../../migrations/sqlite/0030_confirm.sql")),
    (31, include_str!("../../migrations/sqlite/0031_hooks.sql")),
    (
        32,
        include_str!("../../migrations/sqlite/0032_deployment_told.sql"),
    ),
    (33, include_str!("../../migrations/sqlite/0033_drained.sql")),
    (34, include_str!("../../migrations/sqlite/0034_release.sql")),
    (
        35,
        include_str!("../../migrations/sqlite/0035_remote_instances.sql"),
    ),
    (
        36,
        include_str!("../../migrations/sqlite/0036_remote_sweeps.sql"),
    ),
    (
        37,
        include_str!("../../migrations/sqlite/0037_remote_capacity.sql"),
    ),
    (
        38,
        include_str!("../../migrations/sqlite/0038_hub_lock.sql"),
    ),
    (39, include_str!("../../migrations/sqlite/0039_roles.sql")),
    (
        40,
        include_str!("../../migrations/sqlite/0040_galaxies.sql"),
    ),
    (
        41,
        include_str!("../../migrations/sqlite/0041_volume_former_users.sql"),
    ),
    (
        42,
        include_str!("../../migrations/sqlite/0042_generated_values.sql"),
    ),
];

/// A store over one SQLite file.
#[derive(Clone)]
pub struct SqliteStore {
    /// One connection: SQLite has one writer, and one connection makes every
    /// write wait its turn here and not fail as busy in the database.
    writer: SqlitePool,
    readers: SqlitePool,
    /// The lock that keeps a second process off the database, held from
    /// the open until [`SqliteStore::close`], whatever clones of the store
    /// live on: a task that still holds a clone must not keep the next
    /// open out.
    process_lock: Arc<std::sync::Mutex<Option<File>>>,
}

impl SqliteStore {
    /// Both pools, for the test support that changes the schema under an
    /// open store: a statement kept from before would read the old columns.
    #[cfg(feature = "testing")]
    pub(crate) fn pools_for_tests(&self) -> [&SqlitePool; 2] {
        [&self.writer, &self.readers]
    }

    /// The connection of writes, for the test support that makes the
    /// database as a newer release would.
    #[cfg(feature = "testing")]
    pub(crate) fn writer_pool(&self) -> &SqlitePool {
        &self.writer
    }

    /// Opens the database at `path`, creating it if absent, and applies
    /// pending migrations.
    ///
    /// Fails with [`StoreError::Unavailable`] if another process has the
    /// database open, or if the database was written by a newer release.
    pub async fn open(path: &Path, now: Millis) -> StoreResult<SqliteStore> {
        Self::open_adopting(path, now, None).await
    }

    /// As [`SqliteStore::open`]. `adopt` is the installation's id the data
    /// directory holds: when the migration that makes the id runs on a
    /// database that had migrations before, the database takes it instead
    /// of a new one (C56).
    pub async fn open_adopting(
        path: &Path,
        now: Millis,
        adopt: Option<&str>,
    ) -> StoreResult<SqliteStore> {
        Self::open_with_pools(path, now, adopt, SqlitePoolOptions::new).await
    }

    /// As [`SqliteStore::open_adopting`], with the options both pools
    /// start from: a test makes the return of a connection slow.
    async fn open_with_pools(
        path: &Path,
        now: Millis,
        adopt: Option<&str>,
        pool: impl Fn() -> SqlitePoolOptions,
    ) -> StoreResult<SqliteStore> {
        Self::open_with_pools_and_readers(path, now, adopt, pool, |options| options).await
    }

    /// [`SqliteStore::open_with_pools`], with the options of the readers'
    /// connections passed through `readers`: a test makes the readers'
    /// open fail before a connection exists (order 020).
    async fn open_with_pools_and_readers(
        path: &Path,
        now: Millis,
        adopt: Option<&str>,
        pool: impl Fn() -> SqlitePoolOptions,
        readers: impl Fn(SqliteConnectOptions) -> SqliteConnectOptions,
    ) -> StoreResult<SqliteStore> {
        let process_lock = lock_for_this_process(path)?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let writer = pool()
            .max_connections(1)
            .connect_with(options.clone().create_if_missing(true))
            .await
            .map_err(map_error)?;
        if let Err(e) = migrate(&writer, now, adopt).await {
            close_pool(&writer).await;
            return Err(e);
        }
        let readers = match pool()
            .max_connections(8)
            .connect_with(readers(options.read_only(true)))
            .await
        {
            Ok(readers) => readers,
            // The writer is closed here, not left to be closed when it is
            // dropped, after the lock on the database is given up
            // (C67(4)).
            Err(e) => {
                close_pool(&writer).await;
                return Err(map_error(e));
            }
        };
        Ok(SqliteStore {
            writer,
            readers,
            process_lock: Arc::new(std::sync::Mutex::new(Some(process_lock))),
        })
    }

    /// The numbers of the migrations this release applies, in order.
    pub fn migration_numbers() -> Vec<i64> {
        MIGRATIONS.iter().map(|(n, _)| *n).collect()
    }

    /// What `check --upgrade` reads of the database at `path`, read only
    /// and while a Hub runs on it: the migrations it records with the
    /// release of each, and the members that are not ended. A database
    /// that does not exist holds nothing.
    pub async fn read_upgrade_facts(path: &Path) -> StoreResult<crate::releases::DatabaseFacts> {
        use sqlx::Row;
        if !path.is_file() {
            return Ok(crate::releases::DatabaseFacts::default());
        }
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let tables: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM sqlite_master WHERE type = 'table'
                   AND name IN ('schema_migrations', 'nodes')",
            )
            .fetch_all(&pool)
            .await
            .map_err(map_error)?;
            let mut facts = crate::releases::DatabaseFacts::default();
            if tables.iter().any(|t| t == "schema_migrations") {
                let with_release: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM pragma_table_info('schema_migrations')
                     WHERE name = 'release_serial'",
                )
                .fetch_one(&pool)
                .await
                .map_err(map_error)?;
                let query = if with_release > 0 {
                    "SELECT number, release_serial FROM schema_migrations ORDER BY number"
                } else {
                    "SELECT number, 1 FROM schema_migrations ORDER BY number"
                };
                let rows = sqlx::query(query)
                    .fetch_all(&pool)
                    .await
                    .map_err(map_error)?;
                for row in rows {
                    let number: i64 = row.try_get(0).map_err(map_error)?;
                    let serial: i64 = row.try_get(1).map_err(map_error)?;
                    facts
                        .recorded
                        .push((number, u32::try_from(serial).unwrap_or(u32::MAX)));
                }
            }
            if tables.iter().any(|t| t == "nodes") {
                let rows = sqlx::query(
                    "SELECT name, release, release_serial, state FROM nodes
                     WHERE ended_at IS NULL ORDER BY created_at, id",
                )
                .fetch_all(&pool)
                .await
                .map_err(map_error)?;
                for row in rows {
                    let serial: i64 = row.try_get("release_serial").map_err(map_error)?;
                    facts.members.push(crate::releases::MemberFact {
                        name: row.try_get("name").map_err(map_error)?,
                        release: row.try_get("release").map_err(map_error)?,
                        serial: u32::try_from(serial).unwrap_or(u32::MAX),
                        state: row.try_get("state").map_err(map_error)?,
                    });
                }
            }
            Ok(facts)
        }
        .await;
        pool.close().await;
        read
    }

    /// The number of the newest migration this release knows.
    pub fn schema_version() -> i64 {
        MIGRATIONS[MIGRATIONS.len() - 1].0
    }

    /// Writes a consistent copy of the whole database to `dest`, which
    /// must not exist. The copy is one file with no write-ahead log beside
    /// it, taken while the Hub keeps running.
    pub async fn backup_into(&self, dest: &Path) -> StoreResult<()> {
        let Some(dest) = dest.to_str() else {
            return Err(StoreError::Unavailable(
                "the backup path is not valid UTF-8".to_owned(),
            ));
        };
        if Path::new(dest).exists() {
            return Err(StoreError::Unavailable(format!(
                "{dest} exists already; choose a path that does not"
            )));
        }
        // On the writer's connection, so that the copy is taken between
        // two writes and never in the middle of one.
        sqlx::query("VACUUM INTO ?")
            .bind(dest)
            .execute(&self.writer)
            .await
            .map_err(map_error)?;
        Ok(())
    }

    /// Writes a consistent copy of the database at `path` to `dest`, over
    /// a connection of its own. For the operator's backup command: it only
    /// reads the database, so it does not take the lock that keeps a
    /// second Hub away, and works while the Hub runs.
    pub async fn backup_file(path: &Path, dest: &Path) -> StoreResult<()> {
        if !path.is_file() {
            return Err(StoreError::Unavailable(format!(
                "there is no database at {}",
                path.display()
            )));
        }
        let Some(dest_text) = dest.to_str() else {
            return Err(StoreError::Unavailable(
                "the backup path is not valid UTF-8".to_owned(),
            ));
        };
        if dest.exists() {
            return Err(StoreError::Unavailable(format!(
                "{dest_text} exists already; choose a path that does not"
            )));
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .busy_timeout(Duration::from_secs(30));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let done = sqlx::query("VACUUM INTO ?")
            .bind(dest_text)
            .execute(&pool)
            .await
            .map_err(map_error);
        close_pool(&pool).await;
        done.map(|_| ())
    }

    /// Whether the database answers a query now.
    pub async fn ping(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.readers).await.is_ok()
    }

    /// Whether [`SqliteStore::close`] was called: nothing is read or
    /// written through this store any more.
    pub fn is_closed(&self) -> bool {
        self.writer.is_closed()
    }

    /// Closes the connections and gives the lock on the database up, so
    /// that it can be opened again at once. Outstanding clones stop
    /// working. No connection is open once this has answered
    /// ([`close_pool`]): nothing of this store changes the files after.
    pub async fn close(&self) {
        close_pool(&self.writer).await;
        close_pool(&self.readers).await;
        let file = self
            .process_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(file) = file {
            let _ = file.unlock();
        }
    }
}

/// How long [`close_pool`] waits for connections that are in use.
const CLOSE_WAIT: Duration = Duration::from_secs(10);

/// Closes `pool`, and answers only once each of its connections is
/// closed.
///
/// The pool's own `close` could, up to sqlx 0.8, answer while a connection
/// was still open: one that was on its way back to the pool when the pool
/// was closed was put among the idle ones after `close` looked there for
/// the last time; sqlx 0.9 waits for it, but without an end. It was
/// then closed only when the pool is dropped, on a thread of its own, at
/// no known time. For the writer that is too late: the last connection
/// that can write moves the write-ahead log into the database file as it
/// closes, and the lock on the database is given up before. So every
/// connection is taken out and closed here first; one on its way back is
/// waited for.
///
/// That holds for a pool nobody else uses meanwhile. When a connection is
/// still in use once [`CLOSE_WAIT`] has passed, the pool's own `close` is
/// all that is left, with the hole described above for that connection:
/// this is logged (C67(4)).
pub(crate) async fn close_pool(pool: &SqlitePool) {
    let left = close_pool_within(pool, CLOSE_WAIT).await;
    if left > 0 {
        tracing::warn!(
            "the SQLite database {} was closed while {left} of its connections were still in \
             use after {} s: each is closed when its user gives it back, which can be after \
             the lock on the database is given up",
            pool.connect_options().get_filename().display(),
            CLOSE_WAIT.as_secs()
        );
    }
}

/// For a test that opens a pool of its own on a database file and then
/// reads the file, or opens a store on it: the pool is closed as the
/// store's own are, so that no connection of it is closed later, under
/// what the test does next (C67(4)).
#[cfg(any(test, feature = "testing"))]
pub async fn close_test_pool(pool: &SqlitePool) {
    close_pool(pool).await;
}

/// [`close_pool`] with its wait. Answers how many connections were still
/// open when the wait ran out and the pool's own `close` took over.
async fn close_pool_within(pool: &SqlitePool, wait: Duration) -> u32 {
    // Measured on the clock the pause sleeps on.
    let started = tokio::time::Instant::now();
    while pool.size() > 0 && started.elapsed() < wait {
        match pool.try_acquire() {
            Some(conn) => {
                let _ = conn.close().await;
            }
            None => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    }
    let left = pool.size();
    pool.close().await;
    left
}

/// Gives `file`, just opened at `path`, to the owner of the directory it
/// is in, when another user has it (C61(5), C62(4)): files that a command
/// run as root makes in a data directory stay the Hub's own.
pub(crate) fn give_to_directory_owner(file: &std::fs::File, path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let owner = std::fs::metadata(dir)?;
    let made = file.metadata()?;
    if hand_over_needed(
        (made.uid(), made.gid()),
        (owner.uid(), owner.gid()),
        rustix::process::geteuid().is_root(),
    ) {
        std::os::unix::fs::fchown(file, Some(owner.uid()), Some(owner.gid()))?;
    }
    Ok(())
}

/// Whether a file of `made` (user, group) in a directory of `owner` is to
/// be given to that owner by a process that is root or not.
///
/// A directory of root's needs none from a user who is not root: root
/// opens a file whoever's it is, and such a user could give it nothing.
/// What a cluster showed: the Hub's own volume in a pod is root's
/// directory with the pod's group, the Hub is not root, and at every
/// start it warned that the owner of the directory could not open the
/// lock file, which was not so.
fn hand_over_needed(made: (u32, u32), owner: (u32, u32), root: bool) -> bool {
    made != owner && (root || owner.0 != 0)
}

/// Takes the lock that keeps a second process off the database. SQLite's own
/// locks let several processes share a file; the Hub relies on being alone,
/// because state it holds in memory would otherwise go stale.
fn lock_for_this_process(path: &Path) -> StoreResult<File> {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|e| {
            StoreError::Unavailable(format!(
                "cannot open the lock file {}: {e}",
                Path::new(&lock_path).display()
            ))
        })?;
    // Private also when an earlier build made it with another mode: the
    // mode given above applies only to a file that is made (C63(6)).
    let private = file.metadata().and_then(|meta| {
        use std::os::unix::fs::PermissionsExt as _;
        if meta.permissions().mode() & 0o7777 == 0o600 {
            return Ok(());
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
    });
    if let Err(e) = private {
        tracing::warn!(
            "the mode of the lock file {} could not be set to 0600: {e}",
            Path::new(&lock_path).display()
        );
    }
    // A lock file a command run as root makes stays the Hub's to open
    // (C62(4)). A user who is neither root nor the owner keeps its own,
    // and that is logged: the owner cannot open such a file (C63(6)).
    if let Err(e) = give_to_directory_owner(&file, Path::new(&lock_path)) {
        tracing::warn!(
            "the lock file {} could not be given to the owner of its directory: {e}. The owner \
             of the directory cannot open it: remove it, or give it to that owner",
            Path::new(&lock_path).display()
        );
    }
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(StoreError::Unavailable(format!(
            "another process has the database {} open",
            path.display()
        ))),
        Err(TryLockError::Error(e)) => Err(StoreError::Unavailable(format!(
            "cannot lock the database {}: {e}",
            path.display()
        ))),
    }
}

/// The migration that makes the installation's id (C45).
const INSTALLATION_MIGRATION: i64 = 20;

async fn migrate(writer: &SqlitePool, now: Millis, adopt: Option<&str>) -> StoreResult<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            number INTEGER PRIMARY KEY NOT NULL,
            applied_at INTEGER NOT NULL
        ) STRICT",
    )
    .execute(writer)
    .await
    .map_err(map_error)?;
    let applied: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(number), 0) FROM schema_migrations")
        .fetch_one(writer)
        .await
        .map_err(map_error)?;
    let known = SqliteStore::schema_version();
    if applied > known {
        // A database that a newer release migrated is served while that
        // release is at most one ahead (C13); the migrations this binary
        // does not know say which release added each.
        let unknown: Vec<(i64, i64)> =
            sqlx::query_as("SELECT number, release_serial FROM schema_migrations WHERE number > ?")
                .bind(known)
                .fetch_all(writer)
                .await
                .map_err(map_error)?;
        let own = openseat_types::release::serial();
        let unknown: Vec<(i64, u32)> = unknown
            .into_iter()
            .map(|(n, s)| (n, u32::try_from(s).unwrap_or(u32::MAX)))
            .collect();
        if let Some(found) = crate::releases::too_new(&unknown, own) {
            return Err(StoreError::Unavailable(crate::releases::refusal(
                applied, known, found, own,
            )));
        }
    }
    let recorded: Vec<i64> = sqlx::query_scalar("SELECT number FROM schema_migrations")
        .fetch_all(writer)
        .await
        .map_err(map_error)?;
    missing_below(&recorded, applied)?;
    let pending: Vec<&(i64, &str)> = MIGRATIONS.iter().filter(|(n, _)| *n > applied).collect();
    if pending.is_empty() {
        return Ok(());
    }
    // A migration may rebuild a table that others refer to, which SQLite
    // allows only while foreign keys are not enforced. The setting belongs
    // to the connection and cannot change inside a transaction, so one
    // connection is held for all of it.
    let mut conn = writer.acquire().await.map_err(map_error)?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .map_err(map_error)?;
    let mut done = Ok(());
    for (number, sql) in pending {
        // A database that had migrations takes the data directory's id
        // (C56).
        let adopt = adopt.filter(|_| *number == INSTALLATION_MIGRATION && applied > 0);
        done = apply(&mut conn, *number, sql, now, adopt).await;
        if done.is_err() {
            break;
        }
    }
    let enforced = enforce_references(&mut conn).await;
    if enforced.is_err() {
        // A connection that does not enforce references must not go back
        // to the pool.
        drop(conn.detach());
    }
    done?;
    enforced
}

/// Refuses a database that lacks a migration this release knows, numbered
/// below the newest one it has. Migrations are applied in order, so only a
/// development build that lacked the migration can have made it; applying
/// the missing one late could meet a schema it was not written for.
fn missing_below(recorded: &[i64], applied: i64) -> StoreResult<()> {
    match MIGRATIONS
        .iter()
        .map(|(n, _)| *n)
        .find(|n| *n < applied && !recorded.contains(n))
    {
        None => Ok(()),
        Some(missing) => Err(StoreError::Unavailable(format!(
            "the database has migration {applied} but not migration {missing}, which comes \
             before it: it was made by a development build that lacked migration {missing}. \
             Restore a backup made by a release, or start with a new database"
        ))),
    }
}

/// Turns the enforcement of references on for a connection, and reads the
/// setting back: SQLite ignores the statement without an error where it
/// cannot follow it, as inside a transaction.
async fn enforce_references(conn: &mut sqlx::SqliteConnection) -> StoreResult<()> {
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .map_err(map_error)?;
    let on: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&mut *conn)
        .await
        .map_err(map_error)?;
    if on == 1 {
        Ok(())
    } else {
        Err(StoreError::Unavailable(
            "the database connection does not enforce references after the migrations".to_owned(),
        ))
    }
}

/// Applies one migration. The schema change and its record are one
/// transaction: a crash leaves the migration either applied and recorded,
/// or neither. Every reference in the database is checked before the
/// commit, because nothing enforced them meanwhile.
async fn apply(
    conn: &mut sqlx::SqliteConnection,
    number: i64,
    sql: &'static str,
    now: Millis,
    adopt: Option<&str>,
) -> StoreResult<()> {
    use sqlx::Connection;
    let mut tx = conn.begin().await.map_err(map_error)?;
    sqlx::raw_sql(sql)
        .execute(&mut *tx)
        .await
        .map_err(map_error)?;
    if let Some(id) = adopt {
        installation::adopt(&mut tx, id).await?;
    }
    let broken = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&mut *tx)
        .await
        .map_err(map_error)?;
    if let Some(row) = broken.first() {
        let table: String = row.try_get(0).map_err(map_error)?;
        return Err(StoreError::Unavailable(format!(
            "migration {number} would leave {} rows that refer to nothing, the first in \
             `{table}`; nothing was changed",
            broken.len()
        )));
    }
    // The record says which release added the migration, from the one that
    // adds the column on.
    if number >= crate::releases::RECORDED_FROM {
        sqlx::query(
            "INSERT INTO schema_migrations (number, applied_at, release_serial) VALUES (?, ?, ?)",
        )
        .bind(number)
        .bind(now)
        .bind(i64::from(crate::releases::recorded_serial(number)))
        .execute(&mut *tx)
        .await
        .map_err(map_error)?;
    } else {
        sqlx::query("INSERT INTO schema_migrations (number, applied_at) VALUES (?, ?)")
            .bind(number)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
    }
    tx.commit().await.map_err(map_error)
}

/// SQLite's primary result codes for a full disk and a failed write.
const SQLITE_FULL: &str = "13";

fn map_error(e: sqlx::Error) -> StoreError {
    if let sqlx::Error::Database(db) = &e {
        if db.is_unique_violation() {
            return StoreError::NameTaken;
        }
        if db.is_foreign_key_violation() {
            return StoreError::InUse;
        }
        if db.code().as_deref() == Some(SQLITE_FULL) {
            return StoreError::NoSpace;
        }
    }
    // The store's own words and SQLite's code first: an administrator
    // reads only those (C58(3)); SQLite's text goes to the log.
    match &e {
        sqlx::Error::Database(db) => StoreError::Unavailable(format!(
            "SQLite refused a statement (SQLite code {}): {e}",
            db.code().unwrap_or_default()
        )),
        _ => StoreError::Unavailable(format!("SQLite could not be used: {e}")),
    }
}

/// A stored value that does not have the form its column must have. The
/// value is data and is not put in the text (C58(3)), as on PostgreSQL.
fn corrupt(column: &str, _value: &str) -> StoreError {
    StoreError::Unavailable(format!("{} `{column}`", crate::repo::CORRUPT))
}

/// Reads a text column and parses it.
fn parsed<T: FromStr>(row: &SqliteRow, column: &str) -> StoreResult<T> {
    let text: String = row.try_get(column).map_err(map_error)?;
    text.parse().map_err(|_| corrupt(column, &text))
}

/// Reads a nullable text column and parses it.
fn parsed_opt<T: FromStr>(row: &SqliteRow, column: &str) -> StoreResult<Option<T>> {
    let text: Option<String> = row.try_get(column).map_err(map_error)?;
    text.map(|t| t.parse().map_err(|_| corrupt(column, &t)))
        .transpose()
}

fn get<'r, T>(row: &'r SqliteRow, column: &str) -> StoreResult<T>
where
    T: sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>,
{
    row.try_get(column).map_err(map_error)
}

/// The owner recorded in a row of a space (a grant, its notification): the
/// columns `owner_kind` and `owner_id`.
fn recorded_owner(row: &SqliteRow) -> StoreResult<crate::model::Owner> {
    use crate::model::{Owner, note_unknown_owner};
    let kind: String = get(row, "owner_kind")?;
    let id: String = get(row, "owner_id")?;
    let owner = Owner::from_kind(&kind, &id).ok_or_else(|| corrupt("owner_id", &id))?;
    if owner == Owner::Unknown {
        note_unknown_owner(parsed(row, "space_id")?);
    }
    Ok(owner)
}

/// What an insert that changed no row means: the id is already stored. That
/// is success if the stored row is the one being inserted, and a conflict
/// otherwise.
fn repeated_insert<T: PartialEq>(stored: Option<T>, inserted: &T) -> StoreResult<()> {
    match stored {
        Some(row) if row == *inserted => Ok(()),
        _ => Err(StoreError::Conflict),
    }
}

/// A statement whose text is put together at run time: `template` with each
/// name of `parts` replaced by its text. All of it is text of the source,
/// which the types ask for, so no value and no input can be in it; values
/// are bound. The one place of this store that says so to sqlx, beside
/// [`crate::ident`].
fn built(
    template: &'static str,
    parts: &[(&'static str, &'static str)],
) -> sqlx::AssertSqlSafe<String> {
    let mut text = template.to_owned();
    for (name, part) in parts {
        debug_assert!(text.contains(name), "{name} is not in the statement");
        text = text.replace(name, part);
    }
    sqlx::AssertSqlSafe(text)
}

type Query<'q> = sqlx::query::Query<'q, sqlx::Sqlite, SqliteArguments>;

/// Runs a query for at most one row.
async fn fetch_opt<'c, E, T>(
    query: Query<'_>,
    on: E,
    from: fn(&SqliteRow) -> StoreResult<T>,
) -> StoreResult<Option<T>>
where
    E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
{
    query
        .fetch_optional(on)
        .await
        .map_err(map_error)?
        .as_ref()
        .map(from)
        .transpose()
}

/// Runs a query for any number of rows.
async fn fetch_list<'c, E, T>(
    query: Query<'_>,
    on: E,
    from: fn(&SqliteRow) -> StoreResult<T>,
) -> StoreResult<Vec<T>>
where
    E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
{
    query
        .fetch_all(on)
        .await
        .map_err(map_error)?
        .iter()
        .map(from)
        .collect()
}

/// Runs a statement. Returns how many rows it changed.
async fn execute<'c, E>(query: Query<'_>, on: E) -> StoreResult<u64>
where
    E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
{
    Ok(query.execute(on).await.map_err(map_error)?.rows_affected())
}

/// Reads a text column that holds one of a fixed set of words.
fn word<T>(row: &SqliteRow, column: &str, parse: fn(&str) -> Option<T>) -> StoreResult<T> {
    let text: String = get(row, column)?;
    parse(&text).ok_or_else(|| corrupt(column, &text))
}

/// Reads a text column that holds JSON.
fn json<T: serde::de::DeserializeOwned>(row: &SqliteRow, column: &str) -> StoreResult<T> {
    let text: String = get(row, column)?;
    serde_json::from_str(&text).map_err(|_| corrupt(column, &text))
}

/// What a write that matched no row means, for a write that compares
/// revisions.
fn unmatched<T>(stored: Option<T>) -> StoreError {
    match stored {
        Some(_) => StoreError::Conflict,
        None => StoreError::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a cluster showed: in a pod the directory of the database is
    /// root's and the Hub is not root. Nothing is handed over then, and
    /// nothing is warned of; every other difference is handed over as
    /// before (C61(5), C62(4), C63(6)).
    #[test]
    fn a_file_in_roots_directory_is_not_handed_over_by_another_user() {
        // The pod: the file is the Hub's with the volume's group.
        assert!(!hand_over_needed((10001, 99000), (0, 99000), false));
        // The same owner already.
        assert!(!hand_over_needed((1000, 1000), (1000, 1000), false));
        // A command run as root in the Hub's directory.
        assert!(hand_over_needed((0, 0), (1000, 1000), true));
        // Root in its own directory, with another group.
        assert!(hand_over_needed((0, 0), (0, 99000), true));
        // A user who is neither root nor the owner: tried, and its
        // failure is what the caller warns of.
        assert!(hand_over_needed((1001, 1001), (1000, 1000), false));
    }
    use sqlx::Connection;

    /// What SQLite refuses is told apart by its codes: each refusal is
    /// made to happen here, by the SQLite that is built in.
    #[tokio::test]
    async fn what_sqlite_refuses_is_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let options = SqliteConnectOptions::new()
            .filename(dir.path().join("refused.db"))
            .create_if_missing(true)
            .busy_timeout(Duration::ZERO);
        let mut conn = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT UNIQUE);
             CREATE TABLE b (a INTEGER REFERENCES a (id), filler BLOB);
             INSERT INTO a (id, name) VALUES (1, 'one')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        async fn refused(conn: &mut sqlx::SqliteConnection, sql: &'static str) -> StoreError {
            map_error(sqlx::query(sql).execute(conn).await.unwrap_err())
        }
        let why = |e: StoreError| match e {
            StoreError::Unavailable(why) => why,
            other => panic!("{other:?}"),
        };
        for same in [
            "INSERT INTO a (id, name) VALUES (2, 'one')",
            "INSERT INTO a (id, name) VALUES (1, 'two')",
        ] {
            let e = refused(&mut conn, same).await;
            assert!(matches!(e, StoreError::NameTaken), "{e:?}");
        }
        let e = refused(&mut conn, "INSERT INTO b (a) VALUES (9)").await;
        assert!(matches!(e, StoreError::InUse), "{e:?}");

        // Another connection writes: busy.
        let mut other = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut other)
            .await
            .unwrap();
        let busy = why(refused(&mut conn, "INSERT INTO a (id) VALUES (3)").await);
        assert!(busy.contains("(SQLite code 5)"), "{busy}");
        other.close().await.unwrap();

        // No room for more pages, and a connection that only reads.
        sqlx::query("PRAGMA max_page_count = 1")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        let e = refused(
            &mut conn,
            "INSERT INTO b (filler) VALUES (zeroblob(100000))",
        )
        .await;
        assert!(matches!(e, StoreError::NoSpace), "{e:?}");
        let mut reader = sqlx::SqliteConnection::connect_with(&options.read_only(true))
            .await
            .unwrap();
        let only_read = why(refused(&mut reader, "DELETE FROM b").await);
        assert!(only_read.contains("(SQLite code 8)"), "{only_read}");
    }

    #[tokio::test]
    async fn a_connection_that_does_not_enforce_references_is_found_out() {
        let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut conn)
            .await
            .unwrap();
        enforce_references(&mut conn).await.unwrap();

        // Inside a transaction SQLite takes the statement and does
        // nothing. That must not pass for enforcement.
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
        let refused = enforce_references(&mut conn).await.unwrap_err();
        assert!(
            matches!(&refused, StoreError::Unavailable(why) if why.contains("enforce references")),
            "{refused:?}"
        );
    }

    #[test]
    fn the_migrations_are_listed_in_strictly_ascending_order() {
        assert!(MIGRATIONS.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert!(MIGRATIONS[0].0 >= 1);
    }

    /// The text of the collaborator's permissions in migration 39.
    const COLLABORATOR_TEXT: &str = "space.deploy space.deployments.read space.logs.read \
        space.open space.outputs.read space.runs.read space.runs.start space.schedule.edit \
        space.secrets.edit space.settings.edit space.settings.read";

    #[tokio::test]
    async fn the_roles_migration_seeds_the_six_roles_and_changes_no_other_row() {
        use crate::conformance::{group, space, token, user};
        use crate::model::{AccessRule, Principal, SpaceRole};
        use crate::repo::{AccessRepo, GroupRepo, SpaceRepo, TokenRepo, UserRepo};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let store = SqliteStore::open(&path, 1).await.unwrap();
        let carol = user("carol");
        store.insert_user(&carol).await.unwrap();
        let sales = space("sales", &carol);
        store.insert_space(&sales).await.unwrap();
        let rule = AccessRule {
            created_at: 5,
            space_id: sales.id,
            principal: Principal::User(carol.id),
            role: SpaceRole::Viewer,
            galaxy_bound: false,
        };
        store.put_access_rule(&rule).await.unwrap();
        let tok = token(&carol, "hash-1");
        store.insert_token(&tok).await.unwrap();
        let team = group("team");
        store.insert_group(&team).await.unwrap();
        store.close().await;
        drop(store);

        // The database as migration 38 left it: 39 and 40 are taken out.
        let url = format!("sqlite://{}", path.display());
        let mut conn = sqlx::SqliteConnection::connect(&url).await.unwrap();
        for statement in [
            crate::testing_galaxies::UNDO_ON_SQLITE,
            "DROP TABLE roles",
            "DROP TABLE access_revision",
            "ALTER TABLE groups DROP COLUMN server_role",
            "DELETE FROM schema_migrations WHERE number = 39",
        ] {
            sqlx::query(statement).execute(&mut conn).await.unwrap();
        }
        conn.close().await.unwrap();

        let store = SqliteStore::open(&path, 2).await.unwrap();
        // No other row changed.
        assert_eq!(store.user_by_name("carol").await.unwrap(), Some(carol));
        assert_eq!(store.list_access_rules(sales.id).await.unwrap(), [rule]);
        assert_eq!(store.token_by_hash("hash-1").await.unwrap(), Some(tok));

        let mut conn = sqlx::SqliteConnection::connect(&url).await.unwrap();
        type Row = (
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            bool,
            bool,
            i64,
        );
        let roles: Vec<Row> = sqlx::query_as(
            "SELECT kind, key, name, permissions, reach, every_space, locked, seeded, revision
             FROM roles WHERE kind <> 'galaxy' ORDER BY kind, key",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let own = |k: &str,
                   key: &str,
                   perms: &str,
                   reach: Option<&str>,
                   every: Option<&str>,
                   locked|
         -> Row {
            (
                k.to_owned(),
                key.to_owned(),
                key.to_owned(),
                perms.to_owned(),
                reach.map(str::to_owned),
                every.map(str::to_owned),
                locked,
                true,
                1,
            )
        };
        assert_eq!(
            roles,
            [
                own("server", "admin", "*", Some("*"), Some("owner"), true),
                own(
                    "server",
                    "publisher",
                    "server.spaces.create",
                    Some("*"),
                    None,
                    false
                ),
                own("server", "viewer", "", Some("viewer"), None, false),
                own(
                    "space",
                    "collaborator",
                    COLLABORATOR_TEXT,
                    None,
                    None,
                    false
                ),
                own("space", "owner", "*", None, None, true),
                own(
                    "space",
                    "viewer",
                    "space.open space.runs.read",
                    None,
                    None,
                    false
                ),
            ]
        );
        let revision: Vec<(i64, i64)> = sqlx::query_as("SELECT id, value FROM access_revision")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        // One from this migration, and one from the galaxy roles of 40.
        assert_eq!(revision, [(1, 2)]);
        let held: Vec<Option<String>> = sqlx::query_scalar("SELECT server_role FROM groups")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        assert_eq!(held, [None::<String>]);
        // The rows are the ones the code states.
        for r in openseat_types::permissions::SEEDED {
            let kind = match r.kind {
                openseat_types::permissions::RoleKind::Server => "server",
                openseat_types::permissions::RoleKind::Space => "space",
                openseat_types::permissions::RoleKind::Galaxy => "galaxy",
            };
            let text: String =
                sqlx::query_scalar("SELECT permissions FROM roles WHERE kind = ? AND key = ?")
                    .bind(kind)
                    .bind(r.key)
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
            let want = if r.locked {
                "*".to_owned()
            } else {
                r.perms.names().join(" ")
            };
            assert_eq!(text, want, "{kind} {}", r.key);
        }
        conn.close().await.unwrap();
        store.close().await;
    }

    #[tokio::test]
    async fn a_database_without_a_lower_migration_is_refused_and_left_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let store = SqliteStore::open(&path, 1).await.unwrap();
        store.close().await;
        drop(store);
        // As a development build would have left it: the newest migration
        // applied, one before it never.
        let missing = MIGRATIONS[MIGRATIONS.len() - 2].0;
        let mut conn = sqlx::SqliteConnection::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        sqlx::query("DELETE FROM schema_migrations WHERE number = ?")
            .bind(missing)
            .execute(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
        let refused = match SqliteStore::open(&path, 2).await {
            Err(error) => error,
            Ok(_) => panic!("a database without migration {missing} was opened"),
        };
        assert!(
            matches!(&refused, StoreError::Unavailable(why)
                if why.contains(&format!("not migration {missing}"))
                    && why.contains("development build")),
            "{refused:?}"
        );
        // Nothing was applied late.
        let mut conn = sqlx::SqliteConnection::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        let recorded: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations WHERE number = ?")
                .bind(missing)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(recorded, 0);
    }
}

#[cfg(test)]
mod close_tests {
    use super::*;

    /// A store that was closed has no connection left, also when a
    /// connection was on its way back to its pool while the store was
    /// closed: the writer would otherwise be closed later, by nobody's
    /// call, and as the last connection it would then move the write-ahead
    /// log into the database file, under a `db copy` that holds the lock
    /// and has read the files already.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_store_has_no_connection_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        // The return of a connection to its pool takes a while, as on a
        // busy machine.
        let slow = || {
            SqlitePoolOptions::new().after_release(|_, _| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(true)
                })
            })
        };
        let store = SqliteStore::open_with_pools(&path, 1, None, slow)
            .await
            .unwrap();
        // Each pool gets a connection back just before the close. (No
        // statement of its own here: the SQL of this file is pinned.)
        drop(store.writer.acquire().await.unwrap());
        assert!(store.ping().await);
        store.close().await;
        assert_eq!(store.writer.size(), 0, "the writer is still open");
        assert_eq!(store.readers.size(), 0, "a reader is still open");
        // Nothing changes the files once the store is closed and dropped.
        let before = copy::file_hashes(&path).unwrap();
        drop(store);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(copy::file_hashes(&path).unwrap(), before);
    }

    /// C67(4): a close that cannot take every connection out in its time
    /// says how many it left to the pool's own close, which is what the
    /// warning is written from.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_that_falls_back_says_how_many_connections_it_left() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("hub.db"), 1)
            .await
            .unwrap();
        let held = store.readers.acquire().await.unwrap();
        let closing = {
            let readers = store.readers.clone();
            tokio::spawn(
                async move { close_pool_within(&readers, Duration::from_millis(50)).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!closing.is_finished(), "the pool's close waits for it");
        drop(held);
        assert_eq!(closing.await.unwrap(), 1);
        // A pool nobody uses leaves none.
        assert_eq!(close_pool_within(&store.writer, CLOSE_WAIT).await, 0);
        store.close().await;
    }

    /// C67(4): a store whose readers cannot be opened closes its writer
    /// before it answers. Left to be closed when dropped, the writer would
    /// move the write-ahead log into the database file later, after the
    /// lock on the database was given up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_store_that_cannot_open_its_readers_closes_its_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        // The readers' connections cannot be opened: they are asked for a
        // file that is not there, so that none exists to be closed later.
        // A failure after the connection was made (a hook of the pool that
        // refuses it) leaves a connection that the pool drops without
        // waiting; if it closes after the writer, the writer was not the
        // last and the log stays, which says nothing of the writer (order
        // 020).
        let missing = dir.path().join("missing.db");
        let refused = SqliteStore::open_with_pools_and_readers(
            &path,
            1,
            None,
            SqlitePoolOptions::new,
            |options| options.filename(&missing),
        )
        .await;
        assert!(refused.is_err());
        // The last connection that could write is closed: the write-ahead
        // log is gone, and nothing changes the files afterwards.
        let mut wal = path.clone().into_os_string();
        wal.push("-wal");
        assert!(
            !Path::new(&wal).exists(),
            "the writer was not closed: its write-ahead log is there"
        );
        let before = copy::file_hashes(&path).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(copy::file_hashes(&path).unwrap(), before);
    }
}
