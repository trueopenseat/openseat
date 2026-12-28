//! `openseat-hub db copy --config <file> --to <file>` (stage 5, piece
//! 5.1-D1; C30, C48, C50, C59): moves an installation from the SQLite
//! database of the first configuration into the PostgreSQL database of the
//! second, while the Hub is stopped.
//!
//! 1.  The SQLite file is taken with the lock a Hub holds on it: a Hub
//!     running on it refuses the copy (`storage.database_in_use`), and no
//!     Hub starts on it meanwhile. It is read in one read transaction, and
//!     its main file and write-ahead log are hashed.
//! 2.  The PostgreSQL schema is migrated when it has no table, and its
//!     `hub` lease is taken with the holder `db-copy`, without waiting: a
//!     Hub that holds it refuses the copy, and a Hub started on the target
//!     during the copy waits for it. The lease is renewed in the
//!     background, as a Hub renews it, until the copy ends.
//! 3.  A marker left `pending` by an earlier copy is settled first, by
//!     what the target holds (C59(1)). A source or target at another
//!     schema version than this release's, and a target with rows, are
//!     refused before anything is written.
//! 4.  Every table of [`openseat_store::copy::TABLES`] is copied by column
//!     name in one PostgreSQL transaction, and read back from both sides;
//!     the SQLite files are hashed again, and must be as they were.
//! 5.  `<data_dir>/database_moved` is written `pending`, then the copy
//!     commits, only while the lease is held (C57), and the marker is made
//!     `final`. The lock on the SQLite file and the lease are given up only
//!     then (C59(1)): a Hub, `backup` and `rotate-keys` with the old
//!     configuration refuse (`storage.database_moved`) from before the
//!     commit on. A commit whose answer was lost leaves the marker pending
//!     and says so (C59(2)); running the command again settles it.
//!
//! The copy back (piece 5.1-D2, C51): `--config` names PostgreSQL and
//! `--to` SQLite, with the same data directory. It copies the same list,
//! with the same digest, into a new SQLite file:
//!
//! 1.  The place of the SQLite database is taken with the lock a Hub
//!     holds on it, and the source's `hub` lease with the holder
//!     `db-copy`: no Hub starts on either meanwhile. A marker left pending
//!     by an earlier copy is settled first.
//! 2.  The source's installation must be the data directory's, and its
//!     schema at this release's version; nothing may be at the SQLite
//!     database's place (the old file and its side files moved aside).
//! 3.  The source is read in one `REPEATABLE READ` transaction; the new
//!     database is made beside its place by this release's migrations and
//!     filled in one transaction, read back, compared and committed there.
//! 4.  `database_moved` is written `pending` (the way back), the new
//!     database is renamed into its place, and the marker is removed. The
//!     lease and the lock are given up only then (C59(1)). From then on a
//!     Hub with the PostgreSQL configuration refuses: the data directory
//!     holds the installation's SQLite database and no marker names the
//!     PostgreSQL one ([`database::refuse_on_postgres`]).

#[cfg(feature = "postgres")]
use crate::database::{self, Holding, Moved, MovedTo, Way};
use openseat_types::ErrorCode;
use openseat_types::config::{DatabaseKind, HubConfig};

/// What the lease names as the copy's holder (C30).
pub const HOLDER: &str = "db-copy";

/// A refusal with its code.
fn with_code(message: impl std::fmt::Display, code: ErrorCode) -> String {
    format!("{message} ({})", code.as_str())
}

/// Copies the database `from` names into the one `to` names. Returns what
/// to print.
pub async fn run(from: &HubConfig, to: &HubConfig) -> Result<String, String> {
    let back = match (from.database.kind, to.database.kind) {
        (DatabaseKind::Sqlite, DatabaseKind::Postgres) => false,
        (DatabaseKind::Postgres, DatabaseKind::Sqlite) => true,
        _ => {
            return Err(with_code(
                "`db copy` copies between SQLite and PostgreSQL: give `--config` the \
                 configuration of the database the installation is on now, and `--to` one with \
                 the other [database] kind (\"sqlite\", or no [database] table, and \
                 \"postgres\")",
                ErrorCode::StorageDatabaseUnsupported,
            ));
        }
    };
    #[cfg(feature = "postgres")]
    {
        if back {
            to_sqlite(from, to, &Seams::default()).await
        } else {
            to_postgres(from, to, &Seams::default()).await
        }
    }
    #[cfg(not(feature = "postgres"))]
    {
        let _ = back;
        Err(with_code(
            "a configuration names PostgreSQL, and this build of the Hub was made without \
             PostgreSQL (the feature `postgres`)",
            ErrorCode::StorageDatabaseUnsupported,
        ))
    }
}

/// Where the tests of this module step into a copy; empty otherwise.
#[cfg(feature = "postgres")]
#[derive(Default)]
struct Seams {
    /// Run once every table is copied, before the commit.
    #[cfg(test)]
    after_import: Option<tests::Hook>,
    /// The commit's answer is lost: the copy commits (or, with
    /// `lost_and_rolled_back`, rolls back), and is told neither.
    #[cfg(test)]
    commit_answer_lost: bool,
    #[cfg(test)]
    lost_and_rolled_back: bool,
    /// The process stops right after the commit, before the final marker.
    #[cfg(test)]
    stop_after_commit: bool,
    /// The copy back: run once its pending marker is written, before it
    /// looks at its lease again.
    #[cfg(test)]
    after_marker: Option<tests::Hook>,
    /// The copy back: run after it looked at its lease the last time,
    /// before it writes the mark (C62(1)).
    #[cfg(test)]
    before_mark: Option<tests::Hook>,
    /// The copy back: run once the mark is written, before the rename.
    #[cfg(test)]
    before_rename: Option<tests::Hook>,
    /// The copy back stops there as a killed process does: the lease and
    /// the lock are not given up; they are kept in `crashed` until the
    /// test drops them, as the end of the process would.
    #[cfg(test)]
    crash_at: Option<tests::CrashAt>,
    /// The copy back: its lease is renewed no more from just before the
    /// mark on, as in a process that stalled: only the server's own check
    /// of the lease can then refuse the mark (C63(7)).
    #[cfg(test)]
    renewal_held_before_mark: bool,
    /// The copy back: the mark is written, and the copy is told that it
    /// failed, as when the answer of its commit is lost (C63(7)).
    #[cfg(test)]
    mark_answer_lost: bool,
    /// The copy back: the SQLite database's place is on a file system
    /// without a rename that replaces nothing (C63(4)).
    #[cfg(test)]
    no_safe_rename: bool,
    /// The copy back: its file is in place by a hard link, and the file's
    /// other name beside the place is not removed (C64(5)).
    #[cfg(test)]
    old_name_left: bool,
    #[cfg(test)]
    crashed: std::sync::Mutex<Option<tests::Crashed>>,
}

/// What a copy did.
#[cfg(feature = "postgres")]
enum Done {
    Copied {
        rows: u64,
        tables: usize,
    },
    /// A pending marker of an earlier copy was settled as committed:
    /// nothing was copied again.
    Settled,
}

#[cfg(feature = "postgres")]
async fn to_postgres(from: &HubConfig, to: &HubConfig, seams: &Seams) -> Result<String, String> {
    use openseat_store::copy::CopyError;
    use openseat_store::postgres::{Migrations, PgStore};
    use openseat_store::sqlite::SqliteStore;
    use openseat_store::{DatabaseKind as Kind, HubStore};

    let layout = crate::config::layout(from);
    let data_dir = layout.data_dir();
    let pending = |data_dir: &std::path::Path| match database::moved(data_dir) {
        Ok(Moved::Pending(to)) if to.way == Way::ToPostgres => Ok(Some(to)),
        Ok(Moved::No) => Ok(None),
        _ => database::refuse_moved(data_dir).map(|()| None),
    };
    pending(data_dir)?;
    let path = layout.database();
    let refusal = |e: CopyError| match e {
        CopyError::InUse(why) => with_code(why, ErrorCode::StorageDatabaseInUse),
        CopyError::Refused(why) => format!("the copy was refused: {why}"),
        CopyError::Store(e) => database::store_refusal(&e),
        CopyError::Unknown(why) | CopyError::NoSafeRename(why) => {
            with_code(why, ErrorCode::StorageDatabaseUnavailable)
        }
    };

    // 1. The source, under the lock a Hub holds on it.
    let mut export = SqliteStore::export(&path).await.map_err(refusal)?;
    // The marker again, under the lock (C59(1)).
    let earlier = match pending(data_dir) {
        Ok(earlier) => earlier,
        Err(why) => {
            let _ = export.finish().await;
            return Err(why);
        }
    };
    let release = SqliteStore::schema_version();
    if export.schema_version() != release {
        let found = export.schema_version();
        let _ = export.finish().await;
        return Err(format!(
            "the copy was refused: the SQLite database {} is at schema version {found}, and this \
             release's is {release}. Start this release's Hub on it once, so that it is \
             migrated, stop it, then copy",
            path.display()
        ));
    }

    // 2. The target, its schema made when it has none, under its lease.
    let settings =
        crate::environment::pg_settings(&to.database, rustix::process::geteuid().as_raw());
    let settings = match settings {
        Ok(settings) => settings,
        Err(why) => {
            let _ = export.finish().await;
            return Err(why);
        }
    };
    let now = crate::state::now_ms();
    let target = match PgStore::open_with(&settings, now, Migrations::IfEmpty).await {
        Ok(target) => target,
        Err(e) => {
            let _ = export.finish().await;
            return Err(database::store_refusal(&e));
        }
    };
    let hub_store = HubStore::from(target.clone());
    // No wait for another holder; a stalled writer is waited for (C59(8)).
    let hold = match database::take_alone(
        &hub_store,
        &database::holder(HOLDER),
        std::time::Duration::ZERO,
        &to.cluster,
    )
    .await
    {
        Ok(hold) => hold,
        Err(why) => {
            let _ = export.finish().await;
            target.close().await;
            return Err(format!(
                "{why}. The copy goes into a database no Hub uses: stop the Hub on every node of it"
            ));
        }
    };
    let holding = Holding::start(Kind::Postgres, hold);
    let moved_to = MovedTo {
        installation: export.installation_id().to_owned(),
        host: settings.host.clone(),
        port: settings.port,
        database: settings.name.clone(),
        schema: settings.schema.clone(),
        way: Way::ToPostgres,
        file_sha256: String::new(),
        copy_id: String::new(),
    };
    let done = under_lease(
        &target,
        &mut export,
        &holding,
        data_dir,
        &moved_to,
        earlier,
        seams,
    )
    .await;
    // The lock and the lease are given up once the marker is final, or
    // once nothing was committed (C59(1)).
    holding.release(false).await;
    target.close().await;
    if !export.finish().await.unwrap_or(false) {
        tracing::warn!("the SQLite files differ from those read when the copy began");
    }
    let marker = data_dir.join(database::MOVED_MARKER);
    let keys = keys_said(from, to);
    match done? {
        Done::Copied { rows, tables } => Ok(format!(
            "Copied {tables} tables, {rows} rows, from {} to {}; every table's count and digest \
             are equal on both sides, and the SQLite files are unchanged.\n\
             Wrote {}: a Hub with the old configuration now refuses to start.{keys}\n\
             Start the Hub with the new configuration.\n",
            path.display(),
            settings.describe(),
            marker.display()
        )),
        Done::Settled => Ok(format!(
            "An earlier copy of this installation into {} committed: the target holds it. \
             Nothing was copied again.\n\
             Made {} final: a Hub with the old configuration refuses to start.{keys}\n\
             Start the Hub with the new configuration.\n",
            settings.describe(),
            marker.display()
        )),
    }
}

/// Steps 3 to 5, under the target's lease and the source's lock.
#[cfg(feature = "postgres")]
async fn under_lease(
    target: &openseat_store::postgres::PgStore,
    export: &mut openseat_store::sqlite::copy::SqliteExport,
    holding: &Holding,
    data_dir: &std::path::Path,
    moved_to: &MovedTo,
    earlier: Option<MovedTo>,
    seams: &Seams,
) -> Result<Done, String> {
    use openseat_store::copy::{self, CopyError};
    use openseat_store::postgres::PgStore;
    let marker = data_dir.join(database::MOVED_MARKER);
    let before_commit = |e: CopyError| match e {
        CopyError::InUse(why) => with_code(why, ErrorCode::StorageDatabaseInUse),
        CopyError::Refused(why) => format!("the copy was refused: {why}"),
        CopyError::Store(e) => {
            format!("{}; nothing was committed", database::store_refusal(&e))
        }
        CopyError::Unknown(why) | CopyError::NoSafeRename(why) => {
            with_code(why, ErrorCode::StorageDatabaseUnavailable)
        }
    };

    // 3. An earlier copy's pending marker, settled by the target.
    if let Some(earlier) = earlier {
        let peek = target
            .peek_installation()
            .await
            .map_err(|e| database::store_refusal(&e))?;
        let names_this = earlier.host == moved_to.host
            && earlier.port == moved_to.port
            && earlier.database == moved_to.database
            && earlier.schema == moved_to.schema;
        if !names_this {
            return Err(with_code(
                format!(
                    "{} says that an earlier copy into the schema {} of the database {} on {} \
                     may have committed. Run `db copy` again with that target, which settles \
                     it, before copying anywhere else",
                    marker.display(),
                    earlier.schema,
                    earlier.database,
                    earlier.host
                ),
                ErrorCode::StorageDatabaseMoved,
            ));
        }
        if database::settle_pending(data_dir, &earlier, peek.id.as_deref())? != Moved::No {
            return Ok(Done::Settled);
        }
    }

    let version = target
        .schema_version_in_database()
        .await
        .map_err(|e| database::store_refusal(&e))?;
    if version != Some(PgStore::SCHEMA_VERSION) {
        return Err(format!(
            "the copy was refused: the PostgreSQL schema is at schema version {}, and this \
             release's is {}. Copy into a new schema, or into this one once a Hub of this \
             release migrated it",
            version.unwrap_or(0),
            PgStore::SCHEMA_VERSION
        ));
    }

    // 4. Every table, in one transaction.
    let mut import = target.begin_import().await.map_err(before_commit)?;
    let copied = match copy::copy(&mut *export, &mut import).await {
        Ok(copied) => copied,
        Err(e) => {
            import.rollback().await;
            return Err(before_commit(e));
        }
    };
    #[cfg(test)]
    if let Some(hook) = &seams.after_import {
        hook().await;
    }
    #[cfg(not(test))]
    let _ = seams;
    if !holding.can_work() {
        import.rollback().await;
        return Err(with_code(
            "the copy's lease on the target was not renewed in time; nothing was committed. \
             Copy again",
            ErrorCode::StorageDatabaseUnavailable,
        ));
    }
    match export.unchanged() {
        Ok(true) => {}
        Ok(false) => {
            import.rollback().await;
            return Err(
                "the SQLite files changed while they were copied, though the copy held the lock \
                 a Hub takes; nothing was committed. Find what wrote to the file, and copy again"
                    .to_owned(),
            );
        }
        Err(e) => {
            import.rollback().await;
            return Err(before_commit(e));
        }
    }

    // 5. The marker pending, the commit, the marker final (C59(1)).
    let version = openseat_store::sqlite::SqliteStore::schema_version();
    if let Err(why) = database::write_private(&marker, &moved_to.marker("pending", version)) {
        import.rollback().await;
        return Err(format!(
            "the marker could not be written before the commit: {why}; nothing was committed"
        ));
    }
    let committed = commit(import, seams).await;
    match committed {
        Ok(()) => {}
        Err(CopyError::Unknown(why)) => {
            return Err(with_code(
                format!(
                    "{why}. {} stays pending: a Hub with the old configuration refuses to start \
                     until it is settled. Run the same `db copy` again: it reads the target, and \
                     makes the marker final if the copy committed, or copies again if it did \
                     not",
                    marker.display()
                ),
                ErrorCode::StorageDatabaseUnavailable,
            ));
        }
        Err(e) => {
            // The server refused the commit: nothing was committed.
            let removed = std::fs::remove_file(&marker);
            database::sync_dir(data_dir);
            let said = before_commit(e);
            return Err(match removed {
                Ok(()) => said,
                Err(r) => format!(
                    "{said}. {} could not be removed ({r}): remove it, since nothing was \
                     committed",
                    marker.display()
                ),
            });
        }
    }
    #[cfg(test)]
    if seams.stop_after_commit {
        return Err("stopped after the commit (a test)".to_owned());
    }
    database::write_private(&marker, &moved_to.marker("final", version)).map_err(|why| {
        format!(
            "the copy is committed, and {} could not be made final: {why}. It stays pending, \
             and a Hub with the old configuration refuses to start. Run the same `db copy` \
             again to make it final",
            marker.display()
        )
    })?;
    let rows = copied.tables.iter().map(|(_, digest)| digest.rows).sum();
    Ok(Done::Copied {
        rows,
        tables: copied.tables.len(),
    })
}

/// The commit, or what the tests make of it.
#[cfg(feature = "postgres")]
async fn commit(
    import: openseat_store::postgres::copy::PgImport,
    seams: &Seams,
) -> Result<(), openseat_store::copy::CopyError> {
    #[cfg(test)]
    if seams.commit_answer_lost {
        if seams.lost_and_rolled_back {
            import.rollback().await;
        } else {
            import.commit().await?;
        }
        return Err(openseat_store::copy::CopyError::Unknown(
            "the answer to the copy's commit was lost (a test): the copy may have committed, or \
             not"
            .to_owned(),
        ));
    }
    #[cfg(not(test))]
    let _ = seams;
    import.commit().await
}

/// The keys' sentence of a copy's message: what to do when the two
/// configurations name two keys directories.
#[cfg(feature = "postgres")]
fn keys_said(from: &HubConfig, to: &HubConfig) -> String {
    if from.server.keys_dir == to.server.keys_dir {
        String::new()
    } else {
        format!(
            "\nThe secrets are sealed by the keys in {}: put the same keys in {} before the Hub \
             starts with the new configuration.",
            from.server.keys_dir.display(),
            to.server.keys_dir.display()
        )
    }
}

/// The same directory, also when named in two ways.
#[cfg(feature = "postgres")]
fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    let real = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    a == b || real(a) == real(b)
}

/// What a copy back did.
#[cfg(feature = "postgres")]
enum Back {
    Copied {
        rows: u64,
        tables: usize,
    },
    /// A pending marker of an earlier copy back was settled as committed:
    /// nothing was copied again.
    Settled,
}

/// The copy back (C51): from the PostgreSQL database of `from` into a new
/// SQLite file at the place `to` names, in the same data directory.
#[cfg(feature = "postgres")]
async fn to_sqlite(from: &HubConfig, to: &HubConfig, seams: &Seams) -> Result<String, String> {
    use openseat_store::HubStore;
    use openseat_store::copy::CopyError;
    use openseat_store::postgres::{Migrations, PgStore};
    use openseat_store::sqlite::SqliteStore;

    let layout = crate::config::layout(to);
    let data_dir = layout.data_dir();
    let source_layout = crate::config::layout(from);
    if !same_dir(source_layout.data_dir(), data_dir) {
        return Err(format!(
            "the copy was refused: the two configurations name two data directories ({} and \
             {}). The SQLite database goes into the data directory the Hub on PostgreSQL used, \
             which holds the bundles and outputs its database refers to: give both \
             configurations the same server.data_dir",
            source_layout.data_dir().display(),
            data_dir.display()
        ));
    }
    let settings =
        crate::environment::pg_settings(&from.database, rustix::process::geteuid().as_raw())?;
    // The marker is read under the lock and the lease, against the
    // installation the database holds.
    let path = layout.database();
    let refusal = |e: CopyError| match e {
        CopyError::InUse(why) => with_code(why, ErrorCode::StorageDatabaseInUse),
        CopyError::Refused(why) => format!("the copy was refused: {why}"),
        CopyError::Store(e) => format!("{}; nothing was committed", database::store_refusal(&e)),
        CopyError::Unknown(why) | CopyError::NoSafeRename(why) => {
            with_code(why, ErrorCode::StorageDatabaseUnavailable)
        }
    };

    // 1. The SQLite database's place, under the lock a Hub takes.
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut target = SqliteStore::lock_target(&path).map_err(refusal)?;
    #[cfg(test)]
    if seams.no_safe_rename {
        target.without_safe_rename();
    }
    // The source, under its lease, taken without waiting for a Hub.
    let now = crate::state::now_ms();
    let source = match PgStore::open_with(&settings, now, Migrations::None).await {
        Ok(source) => source,
        Err(e) => {
            target.release();
            return Err(database::store_refusal(&e));
        }
    };
    let hub_store = HubStore::from(source.clone());
    let hold = match database::take_alone(
        &hub_store,
        &database::holder(HOLDER),
        std::time::Duration::ZERO,
        &from.cluster,
    )
    .await
    {
        Ok(hold) => hold,
        Err(why) => {
            source.close().await;
            target.release();
            return Err(format!(
                "{why}. The copy back reads a database no Hub uses: stop the Hub on every node of it"
            ));
        }
    };
    let holding = Holding::start(openseat_store::DatabaseKind::Postgres, hold);
    let done = back_under_lease(
        &source,
        &target,
        &holding,
        data_dir,
        &settings,
        &from.database,
        seams,
    )
    .await;
    #[cfg(test)]
    if matches!(&done, Err(why) if why == tests::CRASHED) {
        holding.stop_renewing();
        // A killed process's connections are closed with it (C65(4)).
        source.close().await;
        *seams.crashed.lock().unwrap() = Some(tests::Crashed {
            _lock: target,
            _holding: holding,
        });
        return Err(tests::CRASHED.to_owned());
    }
    // Given up once the marker is gone, or once nothing was put in place
    // (C59(1)).
    holding.release(false).await;
    source.close().await;
    target.release();
    let keys = keys_said(from, to);
    let marker = data_dir.join(database::MOVED_MARKER);
    match done? {
        Back::Copied { rows, tables } => Ok(format!(
            "Copied {tables} tables, {rows} rows, from {} to the new SQLite database {}; every \
             table's count and digest are equal on both sides.\n\
             The PostgreSQL database is marked as left, and {} is gone: a Hub, `backup` and \
             `rotate-keys` with the PostgreSQL configuration refuse it from now on, from any \
             data directory.{keys}\n\
             Start the Hub with the new configuration.\n",
            settings.describe(),
            path.display(),
            marker.display()
        )),
        Back::Settled => Ok(format!(
            "An earlier copy back of this installation from {} committed: {} holds it. Nothing \
             was copied again.\n\
             The PostgreSQL database is marked as left, and {} is removed: a Hub with the \
             PostgreSQL configuration refuses to start.{keys}\n\
             Start the Hub with the new configuration.\n",
            settings.describe(),
            path.display(),
            marker.display()
        )),
    }
}

/// A refusal of the PostgreSQL configuration, said for a copy back: when
/// it is that the data directory holds a SQLite database and no marker,
/// the copy back's own words (move the old database aside).
#[cfg(feature = "postgres")]
fn said_for_copy_back(
    data_dir: &std::path::Path,
    path: &std::path::Path,
    why: String,
) -> Result<(), String> {
    match database::moved(data_dir) {
        Ok(Moved::No) if path.exists() => Err(format!(
            "the copy was refused: {} exists. A copy back makes a new SQLite database: move the \
             old one aside (with its side files -wal and -shm), then copy",
            path.display()
        )),
        _ => Err(why),
    }
}

/// Steps 1 to 4 of the copy back, under the source's lease and the
/// target's lock.
#[cfg(feature = "postgres")]
async fn back_under_lease(
    source: &openseat_store::postgres::PgStore,
    target: &openseat_store::sqlite::copy::SqliteTarget,
    holding: &Holding,
    data_dir: &std::path::Path,
    settings: &openseat_store::postgres::PgSettings,
    database_table: &openseat_types::config::DatabaseConfig,
    seams: &Seams,
) -> Result<Back, String> {
    use openseat_store::copy::{self, CopyError};
    use openseat_store::postgres::PgStore;
    let marker = data_dir.join(database::MOVED_MARKER);
    let before_commit = |e: CopyError| match e {
        CopyError::InUse(why) => with_code(why, ErrorCode::StorageDatabaseInUse),
        CopyError::Refused(why) => format!("the copy was refused: {why}"),
        CopyError::Store(e) => {
            format!("{}; nothing was committed", database::store_refusal(&e))
        }
        CopyError::Unknown(why) | CopyError::NoSafeRename(why) => {
            with_code(why, ErrorCode::StorageDatabaseUnavailable)
        }
    };
    let peek = source
        .peek_installation()
        .await
        .map_err(|e| database::store_refusal(&e))?;
    let Some(installation) = peek.id.clone() else {
        return Err(
            "the copy was refused: the PostgreSQL schema holds no installation; there is \
             nothing to copy back"
                .to_owned(),
        );
    };

    // An earlier copy's pending marker, settled under the lock and the
    // lease (C59(1), C61(1)).
    let mut left_pending = false;
    if let Ok(Moved::Pending(earlier)) = database::moved(data_dir)
        && earlier.names(settings)
    {
        match earlier.way {
            Way::ToPostgres => {
                database::settle_pending(data_dir, &earlier, peek.id.as_deref())?;
            }
            Way::ToSqlite => {
                match database::settle_back(data_dir, &earlier, target, source, database_table)
                    .await?
                {
                    Moved::No => return Ok(Back::Settled),
                    // The marker of a copy that did not commit, left with
                    // what is beside the place (C65(1)): the new copy
                    // removes that first, or says why it cannot.
                    Moved::Pending(_) => left_pending = true,
                    Moved::Final(_) => {}
                }
            }
        }
    }
    // Settled, the database must not have been left, and the marker must
    // be right for it, or there must be none (C61(2), C61(3)).
    database::refuse_left(
        source
            .left()
            .await
            .map_err(|e| database::store_refusal(&e))?,
    )?;
    database::refuse_on_postgres(
        data_dir,
        target.path(),
        database_table,
        Some(&installation),
        left_pending,
    )
    .or_else(|why| said_for_copy_back(data_dir, target.path(), why))?;

    // 2. The installation, read strictly (C61(6)), the schema's version, a
    // free place.
    if let Some(kept) = database::read_kept(data_dir)?.filter(|kept| *kept != installation) {
        return Err(with_code(
            format!(
                "the data directory {} belongs to the installation {kept}, and the PostgreSQL \
                 database to the installation {installation}: copy back the database of this \
                 data directory",
                data_dir.display()
            ),
            ErrorCode::StorageInstallationMismatch,
        ));
    }
    let version = source
        .schema_version_in_database()
        .await
        .map_err(|e| database::store_refusal(&e))?;
    if version != Some(PgStore::SCHEMA_VERSION) {
        return Err(format!(
            "the copy was refused: the PostgreSQL schema is at schema version {}, and this \
             release's is {}. Start this release's Hub on it once, so that it is migrated, stop \
             it, then copy back",
            version.unwrap_or(0),
            PgStore::SCHEMA_VERSION
        ));
    }
    let in_the_way = target.in_the_way();
    if !in_the_way.is_empty() {
        let names: Vec<String> = in_the_way.iter().map(|p| p.display().to_string()).collect();
        return Err(format!(
            "the copy was refused: {} exists. A copy back makes a new SQLite database: move the \
             old one aside, with its side files, then copy",
            names.join(", ")
        ));
    }

    // 3. Every table, read in one snapshot, written in one transaction.
    let mut export = source.begin_export().await.map_err(&before_commit)?;
    let now = crate::state::now_ms();
    let mut import = match target.begin_import(now).await {
        Ok(import) => import,
        Err(e) => {
            export.finish().await;
            return Err(before_commit(e));
        }
    };
    let copied = copy::copy(&mut export, &mut import).await;
    export.finish().await;
    let copied = match copied {
        Ok(copied) => copied,
        Err(e) => {
            import.abandon().await;
            return Err(before_commit(e));
        }
    };
    #[cfg(test)]
    if let Some(hook) = &seams.after_import {
        hook().await;
    }
    if let Err(e) = import.commit().await {
        import.abandon().await;
        return Err(before_commit(e));
    }
    let lease_lost = || {
        with_code(
            "the copy's lease on the source was not renewed in time, so a Hub may have written \
             to it; nothing was put in place. Copy back again",
            ErrorCode::StorageDatabaseUnavailable,
        )
    };
    if !holding.can_work() {
        import.abandon().await;
        return Err(lease_lost());
    }
    let file_sha256 = match import.sha256() {
        Ok(sha) => sha,
        Err(e) => {
            import.abandon().await;
            return Err(before_commit(e));
        }
    };

    // 4. Nothing in the way; the marker pending; the mark in the source,
    // fenced by the lease; the database in place; the marker removed
    // (C62(1)). Once the mark is written no Hub accepts writes on the
    // source from anywhere, so nothing is written between the mark and
    // the rename, and the mark is never taken back.
    let in_the_way = target.in_the_way();
    if !in_the_way.is_empty() {
        import.abandon().await;
        return Err(format!(
            "{} appeared while the copy ran; nothing was put in place",
            in_the_way[0].display()
        ));
    }
    let back = MovedTo {
        installation,
        host: settings.host.clone(),
        port: settings.port,
        database: settings.name.clone(),
        schema: settings.schema.clone(),
        way: Way::ToSqlite,
        file_sha256,
        // Random, so that two copies are two also when their files are
        // equal (C64(1)).
        copy_id: openseat_store::postgres::new_copy_id(),
    };
    let version = openseat_store::sqlite::SqliteStore::schema_version();
    let before = std::fs::read(&marker).ok();
    if let Err(why) = database::write_private(&marker, &back.marker("pending", version)) {
        import.abandon().await;
        return Err(format!(
            "the marker could not be written before the new database is put in place: {why}; \
             nothing was committed"
        ));
    }
    let stays_pending = |what: &str| {
        with_code(
            format!(
                "{what}. {} stays pending: both configurations refuse to start until it is \
                 settled. Run the same `db copy` again, or start the Hub with the PostgreSQL \
                 configuration: either settles it",
                marker.display()
            ),
            ErrorCode::StorageDatabaseUnavailable,
        )
    };
    #[cfg(test)]
    if let Some(hook) = &seams.after_marker {
        hook().await;
    }
    #[cfg(test)]
    if seams.crash_at == Some(tests::CrashAt::MarkerWritten) {
        // What a killed process leaves: the file being made, too.
        drop(import);
        return Err(tests::CRASHED.to_owned());
    }
    if !holding.can_work() {
        // Nothing was sent: the marker goes back to what it said.
        import.abandon().await;
        let restored = match &before {
            Some(text) => database::write_private(&marker, &String::from_utf8_lossy(text)),
            None => std::fs::remove_file(&marker).map_err(|e| e.to_string()),
        };
        database::sync_dir(data_dir);
        return Err(match restored {
            Ok(()) => lease_lost(),
            Err(r) => stays_pending(&format!(
                "the copy's lease on the source was not renewed in time, and nothing was put in \
                 place; the marker could not be put back ({r})"
            )),
        });
    }
    #[cfg(test)]
    if seams.renewal_held_before_mark {
        holding.stop_renewing();
    }
    #[cfg(test)]
    if let Some(hook) = &seams.before_mark {
        hook().await;
    }
    // The mark names this copy by its id and by the digest of its file,
    // as the pending marker does (C63(1), C64(1)).
    let marked = source
        .mark_left(
            &database::left_said(&back.installation, data_dir),
            &back.copy_id,
            &back.file_sha256,
        )
        .await;
    #[cfg(test)]
    let marked = match marked {
        Ok(_) if seams.mark_answer_lost => Err(openseat_store::repo::StoreError::Unavailable(
            "outcome unknown: the answer of the commit was lost (a test)".to_owned(),
        )),
        other => other,
    };
    let mark = match marked {
        Ok(mark) if mark.names(&back.copy_id, &back.file_sha256) => mark,
        Ok(other) => {
            // A mark that was there already is kept: another copy left
            // this database, and this copy's file is stale (C63(2)).
            // Nothing is removed.
            drop(import);
            return Err(database::left_by_another_copy(
                data_dir,
                &target.beside(),
                &other,
            ));
        }
        Err(e) => {
            // The lease's own check refuses the write once another holder
            // has the lease. The file stays beside its place, for the
            // settling: when the mark was written after all, it puts the
            // file in place.
            drop(import);
            return Err(stays_pending(&format!(
                "the PostgreSQL database could not be marked as left ({}); nothing was put in \
                 place",
                database::store_refusal(&e)
            )));
        }
    };
    #[cfg(test)]
    if seams.crash_at == Some(tests::CrashAt::SourceMarked) {
        drop(import);
        return Err(tests::CRASHED.to_owned());
    }
    #[cfg(test)]
    if let Some(hook) = &seams.before_rename {
        hook().await;
    }
    match target.publish(import).await {
        Ok(()) => {}
        // The rename cannot be made here (C63(4), C64(3)).
        Err(CopyError::NoSafeRename(why)) => {
            return Err(database::no_safe_rename(
                data_dir,
                target,
                database_table,
                &mark,
                &why,
            ));
        }
        Err(e) => {
            // Not `before_commit`: the mark is written, so something was.
            let why = match e {
                CopyError::Store(e) => database::store_refusal(&e),
                other => other.to_string(),
            };
            return Err(stays_pending(&format!(
                "the PostgreSQL database is marked as left, and the new SQLite database could \
                 not be put in place: {why}. The copy's file is kept at {}, and the settling \
                 puts it in place",
                target.beside().display()
            )));
        }
    }
    // In place. On a file system without a rename that replaces nothing
    // the file got there by a hard link, and its other name may still be
    // beside the place: it goes before the marker does (C64(4), (5)).
    #[cfg(test)]
    if seams.old_name_left {
        std::fs::hard_link(target.path(), target.beside()).map_err(|e| e.to_string())?;
        return Err(in_place_with_its_other_name(
            target,
            &marker,
            "a test kept it",
        ));
    }
    match target.remove_copy_beside_leaving(&back.file_sha256) {
        // A side file is no name of the database: it is left and named,
        // and the copy goes on (C67(1)).
        Ok((_, sides)) => {
            for side in &sides {
                tracing::warn!("{}", database::side_file_left(side));
            }
        }
        Err(e) => {
            let why = match e {
                CopyError::Store(e) => e.to_string(),
                other => other.to_string(),
            };
            return Err(in_place_with_its_other_name(target, &marker, &why));
        }
    }
    #[cfg(test)]
    if seams.crash_at == Some(tests::CrashAt::FileInPlace) {
        return Err(tests::CRASHED.to_owned());
    }
    #[cfg(not(test))]
    let _ = seams;
    if let Err(e) = std::fs::remove_file(&marker) {
        return Err(stays_pending(&format!(
            "the new SQLite database is in place, and {} could not be removed: {e}",
            marker.display()
        )));
    }
    database::sync_dir(data_dir);
    let rows = copied.tables.iter().map(|(_, digest)| digest.rows).sum();
    Ok(Back::Copied {
        rows,
        tables: copied.tables.len(),
    })
}

/// What a copy back says when its database is in place and the file's
/// other name beside the place could not be removed (C64(5)).
#[cfg(feature = "postgres")]
fn in_place_with_its_other_name(
    target: &openseat_store::sqlite::copy::SqliteTarget,
    marker: &std::path::Path,
    why: &str,
) -> String {
    with_code(
        format!(
            "the PostgreSQL database is marked as left, and the new SQLite database is in place \
             at {}; its other name {} could not be removed ({why}). {} stays pending: both \
             configurations refuse to start until it is settled. Run the same `db copy` again, \
             or start the Hub with the PostgreSQL configuration: either removes that name and \
             settles it",
            target.path().display(),
            target.beside().display(),
            marker.display()
        ),
        ErrorCode::StorageDatabaseUnavailable,
    )
}

#[cfg(all(test, feature = "postgres"))]
pub(crate) mod tests {
    use super::*;
    use std::future::Future;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    pub(crate) type Hook = Box<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

    /// What a copy back stopped as a killed process says.
    pub(crate) const CRASHED: &str = "the process was killed (a test)";

    /// Where a copy back is stopped as a killed process is.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum CrashAt {
        /// The pending marker written, the new file not in place.
        MarkerWritten,
        /// The source marked as left, the new file beside its place, not
        /// in place (C62(1)).
        SourceMarked,
        /// The new file in place, the marker not removed.
        FileInPlace,
    }

    /// The lock and the lease a killed copy did not give up: dropped, as
    /// the end of its process, the lock goes; the lease row stays until
    /// its time runs out.
    pub(crate) struct Crashed {
        pub(crate) _lock: openseat_store::sqlite::copy::SqliteTarget,
        pub(crate) _holding: Arc<Holding>,
    }

    struct Case {
        db: openseat_store::testing_postgres::TestDatabase,
        dir: tempfile::TempDir,
        from: HubConfig,
        to: HubConfig,
        source_id: String,
    }

    fn base(dir: &Path) -> String {
        format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
            dir.display()
        )
    }

    /// A SQLite installation, made by a Hub's open and closed, and an
    /// empty PostgreSQL schema.
    async fn case(test: &str) -> Option<Case> {
        let server = openseat_store::testing_postgres::server_or_skip(test)?;
        let db = server.fresh().await;
        let dir = tempfile::tempdir().unwrap();
        let from = HubConfig::parse(&format!(
            "{}[database]\nkind = \"sqlite\"\n",
            base(dir.path())
        ))
        .unwrap();
        let to = HubConfig::parse(&format!(
            "{}{}",
            base(dir.path()),
            db.database_table(&dir.path().join("pg-password"))
        ))
        .unwrap();
        let layout = crate::config::layout(&from);
        crate::startup::ensure_layout_for(&layout, false).unwrap();
        let opened = database::open(&from, &layout, &database::holder("test"), Duration::ZERO)
            .await
            .unwrap();
        let source_id = opened.store.installation_id().await.unwrap();
        opened.finish().await;
        Some(Case {
            db,
            dir,
            from,
            to,
            source_id,
        })
    }

    impl Case {
        fn data_dir(&self) -> std::path::PathBuf {
            crate::config::layout(&self.from).data_dir().to_path_buf()
        }

        /// The target's installation id, read as a Hub reads it.
        async fn target_id(&self) -> Option<String> {
            let settings = crate::environment::pg_settings(
                &self.to.database,
                rustix::process::geteuid().as_raw(),
            )
            .unwrap();
            let store = openseat_store::postgres::PgStore::open_with(
                &settings,
                crate::state::now_ms(),
                openseat_store::postgres::Migrations::None,
            )
            .await
            .unwrap();
            let id = store.peek_installation().await.unwrap().id;
            store.close().await;
            id
        }

        /// Whether a Hub on SQLite starts with the old configuration.
        async fn sqlite_starts(&self) -> Result<(), String> {
            let layout = crate::config::layout(&self.from);
            let opened = database::open(
                &self.from,
                &layout,
                &database::holder("test"),
                Duration::ZERO,
            )
            .await?;
            opened.finish().await;
            Ok(())
        }
    }

    fn assert_moved_refusal(refused: Result<(), String>, part: &str) {
        let why = refused.unwrap_err();
        assert!(why.contains("storage.database_moved"), "{why}");
        assert!(why.contains(part), "{part}: {why}");
    }

    /// C59(1), (9): a copy stopped between its commit and its final marker
    /// leaves the marker pending. The old configuration is refused; the
    /// same command, run again, reads the target, finds the installation
    /// there and makes the marker final, copying nothing again.
    /// Mutation caught: the marker written only after the commit (no
    /// marker at all is left by the stop, and the SQLite Hub starts).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_stopped_after_its_commit_leaves_the_old_database_refused() {
        let Some(case) =
            case("a_copy_stopped_after_its_commit_leaves_the_old_database_refused").await
        else {
            return;
        };
        let seams = Seams {
            stop_after_commit: true,
            ..Seams::default()
        };
        let stopped = to_postgres(&case.from, &case.to, &seams).await;
        assert!(stopped.unwrap_err().contains("stopped after the commit"));
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Pending(_))
        ));
        assert_eq!(case.target_id().await.as_deref(), Some(&*case.source_id));
        assert_moved_refusal(case.sqlite_starts().await, "may have committed");

        let settled = run(&case.from, &case.to).await.unwrap();
        assert!(settled.contains("Nothing was copied again"), "{settled}");
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Final(_))
        ));
        assert_moved_refusal(case.sqlite_starts().await, "was moved to PostgreSQL");
        drop(case.db);
        drop(case.dir);
    }

    /// C59(1): a Hub started with the PostgreSQL configuration settles a
    /// pending marker under its lease: the target holds the installation,
    /// so the marker is made final.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hub_on_the_target_settles_a_pending_marker() {
        let Some(case) = case("a_hub_on_the_target_settles_a_pending_marker").await else {
            return;
        };
        let seams = Seams {
            stop_after_commit: true,
            ..Seams::default()
        };
        assert!(to_postgres(&case.from, &case.to, &seams).await.is_err());
        let layout = crate::config::layout(&case.to);
        let opened = database::open(
            &case.to,
            &layout,
            &database::holder("hub"),
            database::START_WAIT,
        )
        .await
        .unwrap();
        opened.finish().await;
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Final(_))
        ));
    }

    /// C59(2), (9): a commit whose answer is lost is said as unknown, never
    /// as "nothing was committed", and its marker stays pending. Run
    /// again, the command settles it either way: final when the copy
    /// committed, and a copy made anew when it did not.
    /// Mutation caught: the pending marker removed on an unknown outcome
    /// (the SQLite Hub then starts beside a committed copy).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commit_whose_answer_is_lost_is_settled_by_running_the_copy_again() {
        for rolled_back in [false, true] {
            let Some(case) =
                case("a_commit_whose_answer_is_lost_is_settled_by_running_the_copy_again").await
            else {
                return;
            };
            let seams = Seams {
                commit_answer_lost: true,
                lost_and_rolled_back: rolled_back,
                ..Seams::default()
            };
            let why = to_postgres(&case.from, &case.to, &seams).await.unwrap_err();
            assert!(why.contains("may have committed, or not"), "{why}");
            assert!(why.contains("Run the same `db copy` again"), "{why}");
            assert!(!why.contains("nothing was committed"), "{why}");
            assert!(matches!(
                database::moved(&case.data_dir()),
                Ok(Moved::Pending(_))
            ));
            assert_moved_refusal(case.sqlite_starts().await, "may have committed");

            let again = run(&case.from, &case.to).await.unwrap();
            if rolled_back {
                assert!(again.contains("Copied"), "{again}");
            } else {
                assert!(again.contains("Nothing was copied again"), "{again}");
            }
            assert!(matches!(
                database::moved(&case.data_dir()),
                Ok(Moved::Final(_))
            ));
            assert_eq!(case.target_id().await.as_deref(), Some(&*case.source_id));
        }
    }

    /// C59(9): the lease lost during the import (another holder took it
    /// on the server, as a take after it ran out does) commits nothing,
    /// leaves no marker, and gives the SQLite file back.
    /// Mutation caught: the pending marker kept when the commit is
    /// refused (the SQLite Hub stays refused with nothing copied).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lease_lost_during_the_import_commits_nothing_and_leaves_no_marker() {
        let Some(case) =
            case("a_lease_lost_during_the_import_commits_nothing_and_leaves_no_marker").await
        else {
            return;
        };
        let admin = Arc::new(tokio::sync::Mutex::new(case.db.admin().await));
        let steal = Arc::clone(&admin);
        let seams = Seams {
            after_import: Some(Box::new(move || {
                let steal = Arc::clone(&steal);
                Box::pin(async move {
                    use sqlx::Executor;
                    let mut admin = steal.lock().await;
                    admin
                        .execute(
                            "UPDATE leases SET holder = 'another', fencing = fencing + 1 \
                             WHERE name = 'hub'",
                        )
                        .await
                        .unwrap();
                })
            })),
            ..Seams::default()
        };
        let why = to_postgres(&case.from, &case.to, &seams).await.unwrap_err();
        assert!(why.contains("nothing was committed"), "{why}");
        assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
        assert_ne!(case.target_id().await.as_deref(), Some(&*case.source_id));
        case.sqlite_starts().await.unwrap();
    }

    /// C30, C59(9): a Hub started on the target while the command copies
    /// waits for the command's lease, then starts on the copy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hub_started_during_the_command_s_copy_waits_and_starts_on_the_copy() {
        let Some(case) =
            case("a_hub_started_during_the_command_s_copy_waits_and_starts_on_the_copy").await
        else {
            return;
        };
        type Started = std::thread::JoinHandle<Result<String, String>>;
        let started: Arc<Mutex<Option<Started>>> = Arc::new(Mutex::new(None));
        let keep = Arc::clone(&started);
        let to = case.to.clone();
        let seams = Seams {
            after_import: Some(Box::new(move || {
                let keep = Arc::clone(&keep);
                let to = to.clone();
                Box::pin(async move {
                    // The Hub's start, on a thread and a runtime of its own.
                    let hub = std::thread::spawn(move || {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .unwrap();
                        runtime.block_on(async {
                            let layout = crate::config::layout(&to);
                            let opened = database::open(
                                &to,
                                &layout,
                                &database::holder("hub"),
                                database::START_WAIT,
                            )
                            .await?;
                            let id = opened.store.installation_id().await.unwrap();
                            opened.finish().await;
                            Ok(id)
                        })
                    });
                    // While the copy holds the lease the Hub does not get
                    // past its start: neither started nor refused.
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    assert!(!hub.is_finished(), "{:?}", hub.join());
                    *keep.lock().unwrap() = Some(hub);
                })
            })),
            ..Seams::default()
        };
        let copied = to_postgres(&case.from, &case.to, &seams).await.unwrap();
        assert!(copied.contains("Copied"), "{copied}");
        let hub = started.lock().unwrap().take().unwrap();
        let id = tokio::task::spawn_blocking(move || hub.join().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, case.source_id);
    }

    /// C59(4): a Hub whose data directory belongs to another installation
    /// is refused by a read made before it joins: it displaces no member,
    /// also one whose heartbeat is old by the server's clock.
    /// Mutation caught: the comparison made only after the join (the
    /// wrong Hub declares the member gone, and joins).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hub_of_another_installation_displaces_no_holder() {
        use sqlx::Row;
        let Some(case) = case("a_hub_of_another_installation_displaces_no_holder").await else {
            return;
        };
        run(&case.from, &case.to).await.unwrap();
        let layout = crate::config::layout(&case.to);
        let first = database::open(
            &case.to,
            &layout,
            &database::holder("hub-a"),
            Duration::ZERO,
        )
        .await
        .unwrap();
        let mut admin = case.db.admin().await;
        // Since piece 5.2a2 the Hub is a member and holds no `hub`
        // lease: its heartbeat is made to look old, as its lease was.
        let member = first.holding.member().expect("the Hub is a member").id();
        sqlx::query("UPDATE node_beats SET beat_at = 0")
            .execute(&mut admin)
            .await
            .unwrap();
        let other = tempfile::tempdir().unwrap();
        let wrong = HubConfig::parse(&format!(
            "{}{}",
            base(other.path()),
            case.db.database_table(&case.dir.path().join("pg-password"))
        ))
        .unwrap();
        let wrong_layout = crate::config::layout(&wrong);
        crate::startup::ensure_layout_for(&wrong_layout, false).unwrap();
        database::write_private(
            &wrong_layout.data_dir().join(database::INSTALLATION_FILE),
            "another-installation\n",
        )
        .unwrap();
        let refused = database::open(
            &wrong,
            &wrong_layout,
            &database::holder("hub-b"),
            Duration::ZERO,
        )
        .await
        .err()
        .unwrap();
        assert!(
            refused.contains("storage.installation_mismatch"),
            "{refused}"
        );
        let live: Vec<String> =
            sqlx::query("SELECT id FROM nodes WHERE state NOT IN ('gone', 'left')")
                .fetch_all(&mut admin)
                .await
                .unwrap()
                .iter()
                .map(|row| row.get("id"))
                .collect();
        assert_eq!(live, [member.as_str().to_owned()], "no member was ended");
        first.finish().await;
    }

    /// C59(7): a marker that cannot be read refuses as a marker does,
    /// with the reason: a dangling link, a directory, a text this release
    /// does not read.
    #[test]
    fn a_marker_that_cannot_be_read_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(database::MOVED_MARKER);
        std::os::unix::fs::symlink(dir.path().join("gone"), &marker).unwrap();
        let why = database::refuse_moved(dir.path()).unwrap_err();
        assert!(why.contains("not a plain file"), "{why}");
        assert!(why.contains("storage.database_moved"), "{why}");
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        assert!(database::refuse_moved(dir.path()).is_err());
        std::fs::remove_dir(&marker).unwrap();
        std::fs::write(&marker, "state = \"unheard of\"\n").unwrap();
        let why = database::refuse_moved(dir.path()).unwrap_err();
        assert!(why.contains("not a marker this release reads"), "{why}");
        std::fs::write(&marker, "not = [toml\n").unwrap();
        assert!(database::refuse_moved(dir.path()).is_err());
        std::fs::remove_file(&marker).unwrap();
        assert_eq!(database::refuse_moved(dir.path()), Ok(()));
    }

    impl Case {
        /// Whether a Hub on PostgreSQL starts with the new configuration;
        /// what it read as the installation's id.
        async fn postgres_starts(&self) -> Result<String, String> {
            let layout = crate::config::layout(&self.to);
            let opened =
                database::open(&self.to, &layout, &database::holder("test"), Duration::ZERO)
                    .await?;
            let id = opened.store.installation_id().await.unwrap();
            opened.finish().await;
            Ok(id)
        }

        /// A user written by a Hub on PostgreSQL: the day of use.
        async fn use_postgres(&self, name: &str) {
            let layout = crate::config::layout(&self.to);
            let opened =
                database::open(&self.to, &layout, &database::holder("test"), Duration::ZERO)
                    .await
                    .unwrap();
            openseat_store::repo::UserRepo::insert_user(
                &opened.store,
                &openseat_store::conformance::user(name),
            )
            .await
            .unwrap();
            opened.finish().await;
        }

        /// Moves the old SQLite database aside, as the guide says.
        fn move_sqlite_aside(&self) {
            let path = crate::config::layout(&self.from).database();
            let aside = self.dir.path().join("hub.db.before-postgres");
            std::fs::rename(&path, aside).unwrap();
            for side in ["-wal", "-shm"] {
                let mut name = path.as_os_str().to_owned();
                name.push(side);
                let _ = std::fs::remove_file(std::path::PathBuf::from(name));
            }
        }

        /// Whether the SQLite database holds the user named `name`.
        async fn sqlite_has_user(&self, name: &str) -> bool {
            let path = crate::config::layout(&self.from).database();
            let store = openseat_store::sqlite::SqliteStore::open(&path, crate::state::now_ms())
                .await
                .unwrap();
            let found = openseat_store::repo::UserRepo::user_by_name(&store, name)
                .await
                .unwrap()
                .is_some();
            store.close().await;
            found
        }
    }

    fn assert_refused_on_postgres(refused: Result<String, String>) {
        let why = refused.unwrap_err();
        assert!(why.contains("storage.database_moved"), "{why}");
    }

    /// [5.1-D2], C51: a copy to PostgreSQL, a Hub's use there, then the
    /// copy back to a new SQLite file. The SQLite Hub starts on what was
    /// written on PostgreSQL, under the same installation; the marker is
    /// gone; the PostgreSQL configuration is refused from then on, by a
    /// Hub, `backup` and `check`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_back_brings_what_was_written_on_postgres_to_a_new_sqlite_file() {
        let Some(case) =
            case("a_copy_back_brings_what_was_written_on_postgres_to_a_new_sqlite_file").await
        else {
            return;
        };
        run(&case.from, &case.to).await.unwrap();
        case.use_postgres("written-on-postgres").await;
        // The old SQLite database is in the way until it is moved aside.
        let why = run(&case.to, &case.from).await.unwrap_err();
        assert!(why.contains("move the old one aside"), "{why}");
        case.move_sqlite_aside();
        let copied = run(&case.to, &case.from).await.unwrap();
        assert!(copied.contains("Copied"), "{copied}");
        assert!(copied.contains("every table's count and digest are equal"));
        assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
        case.sqlite_starts().await.unwrap();
        assert!(case.sqlite_has_user("written-on-postgres").await);
        assert_refused_on_postgres(case.postgres_starts().await);
        let backup = crate::backup::run(&case.to, &case.dir.path().join("backup")).await;
        assert!(backup.unwrap_err().contains("storage.database_moved"));
        // A second copy back finds the source marked as left (C61(2)).
        let again = run(&case.to, &case.from).await.unwrap_err();
        assert!(again.contains("left it"), "{again}");
        assert!(again.contains("storage.database_moved"), "{again}");
        // The new file is private (C61(5)).
        use std::os::unix::fs::PermissionsExt;
        let place = crate::config::layout(&case.from).database();
        assert_eq!(
            std::fs::metadata(&place).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // And the installation can move to PostgreSQL again, into a new
        // schema: its marker names that one.
        let other = openseat_store::testing_postgres::server()
            .unwrap()
            .fresh()
            .await;
        let to_other = HubConfig::parse(&format!(
            "{}{}",
            base(case.dir.path()),
            other.database_table(&case.dir.path().join("pg-password-2"))
        ))
        .unwrap();
        run(&case.from, &to_other).await.unwrap();
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Final(to)) if to.names_table(&to_other.database)
        ));
        assert_refused_on_postgres(case.postgres_starts().await);
    }

    /// C51: the copy back goes into the data directory the Hub on
    /// PostgreSQL used, and reads only the installation of that directory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_back_refuses_another_data_directory_and_another_installation() {
        let Some(case) =
            case("a_copy_back_refuses_another_data_directory_and_another_installation").await
        else {
            return;
        };
        run(&case.from, &case.to).await.unwrap();
        case.move_sqlite_aside();
        let elsewhere = tempfile::tempdir().unwrap();
        let other_dir = HubConfig::parse(&format!(
            "{}[database]\nkind = \"sqlite\"\n",
            base(elsewhere.path())
        ))
        .unwrap();
        let why = run(&case.to, &other_dir).await.unwrap_err();
        assert!(why.contains("two data directories"), "{why}");
        database::write_private(
            &case.data_dir().join(database::INSTALLATION_FILE),
            "another-installation\n",
        )
        .unwrap();
        let why = run(&case.to, &case.from).await.unwrap_err();
        assert!(why.contains("storage.installation_mismatch"), "{why}");
        assert!(!crate::config::layout(&case.from).database().exists());
    }

    /// C59(1) for the copy back: stopped after its new database is in
    /// place (its source marked before, C62(1)) and before its marker is
    /// removed, both configurations are
    /// refused. Run again, the command settles it and copies nothing; a
    /// Hub on PostgreSQL settles it too, and then refuses, since the
    /// installation is on SQLite.
    /// Mutation caught: the database put in place before the pending
    /// marker (the stop leaves the old final marker, and a Hub on
    /// PostgreSQL starts beside the new SQLite database).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_back_stopped_after_its_database_is_in_place_is_settled() {
        for by_the_hub in [false, true] {
            let Some(case) =
                case("a_copy_back_stopped_after_its_database_is_in_place_is_settled").await
            else {
                return;
            };
            run(&case.from, &case.to).await.unwrap();
            case.move_sqlite_aside();
            let seams = Seams {
                crash_at: Some(CrashAt::FileInPlace),
                ..Seams::default()
            };
            let stopped = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
            assert_eq!(stopped, CRASHED);
            assert!(matches!(
                database::moved(&case.data_dir()),
                Ok(Moved::Pending(to)) if to.way == Way::ToSqlite
            ));
            assert_moved_refusal(case.sqlite_starts().await, "back from");
            // While the killed copy's lock and lease are held, nothing
            // settles it.
            let held = run(&case.to, &case.from).await.unwrap_err();
            assert!(held.contains("storage.database_in_use"), "{held}");
            // Its process ends, and its lease runs out.
            drop(seams.crashed.lock().unwrap().take());
            let mut admin = case.db.admin().await;
            sqlx::query("UPDATE leases SET expires_at = 0 WHERE name = 'hub'")
                .execute(&mut admin)
                .await
                .unwrap();
            if by_the_hub {
                assert_refused_on_postgres(case.postgres_starts().await);
            } else {
                let settled = run(&case.to, &case.from).await.unwrap();
                assert!(settled.contains("Nothing was copied again"), "{settled}");
            }
            assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
            case.sqlite_starts().await.unwrap();
            assert_refused_on_postgres(case.postgres_starts().await);
        }
    }

    /// C51, C59(1): a copy back that puts nothing in place leaves the
    /// installation on PostgreSQL: a file that appeared at the place
    /// while it ran stops it, and the marker says again what it said. A
    /// pending marker of a copy back with no SQLite database is settled
    /// the same way by a Hub on PostgreSQL, which then starts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_back_that_puts_nothing_in_place_leaves_the_installation_on_postgres() {
        let Some(case) =
            case("a_copy_back_that_puts_nothing_in_place_leaves_the_installation_on_postgres")
                .await
        else {
            return;
        };
        run(&case.from, &case.to).await.unwrap();
        case.move_sqlite_aside();
        let before = std::fs::read_to_string(case.data_dir().join(database::MOVED_MARKER)).unwrap();
        let place = crate::config::layout(&case.from).database();
        let appears = place.clone();
        let seams = Seams {
            after_import: Some(Box::new(move || {
                let appears = appears.clone();
                Box::pin(async move {
                    std::fs::write(&appears, b"not a database").unwrap();
                })
            })),
            ..Seams::default()
        };
        let why = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
        assert!(why.contains("nothing was put in place"), "{why}");
        assert_eq!(
            std::fs::read_to_string(case.data_dir().join(database::MOVED_MARKER)).unwrap(),
            before
        );
        assert_eq!(std::fs::read(&place).unwrap(), b"not a database");
        std::fs::remove_file(&place).unwrap();
        assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
        assert_moved_refusal(case.sqlite_starts().await, "was moved to PostgreSQL");

        // A pending marker of a copy back, and no SQLite database.
        let Ok(Moved::Final(to)) = database::moved(&case.data_dir()) else {
            panic!("the marker is not final");
        };
        let back = MovedTo {
            way: Way::ToSqlite,
            file_sha256: "the-file-the-copy-made".to_owned(),
            ..to
        };
        database::write_private(
            &case.data_dir().join(database::MOVED_MARKER),
            &back.marker("pending", 21),
        )
        .unwrap();
        assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Final(to)) if to.way == Way::ToPostgres
        ));
    }

    impl Case {
        /// The `hub` lease ends, as the time of a holder that is gone runs
        /// out.
        async fn end_lease(&self) {
            let mut admin = self.db.admin().await;
            sqlx::query("UPDATE leases SET expires_at = 0 WHERE name = 'hub'")
                .execute(&mut admin)
                .await
                .unwrap();
        }

        fn write_marker(&self, text: &str) {
            database::write_private(&self.data_dir().join(database::MOVED_MARKER), text).unwrap();
        }

        /// The PostgreSQL configuration with the data directory `dir`: a
        /// second host, or a new volume.
        fn postgres_in(&self, dir: &Path) -> HubConfig {
            HubConfig::parse(&format!(
                "{}{}",
                base(dir),
                self.db.database_table(&self.dir.path().join("pg-password"))
            ))
            .unwrap()
        }

        /// Copied to PostgreSQL, the old SQLite database moved aside: ready
        /// for a copy back.
        async fn on_postgres(&self) {
            run(&self.from, &self.to).await.unwrap();
            self.move_sqlite_aside();
        }

        /// The SQLite configuration with the data directory `dir`.
        fn sqlite_in(&self, dir: &Path) -> HubConfig {
            HubConfig::parse(&format!("{}[database]\nkind = \"sqlite\"\n", base(dir))).unwrap()
        }

        /// The PostgreSQL configuration with a backend of the kind `test`
        /// in place of the `process` one, which is refused as root before
        /// the database is opened: for a command's start.
        fn for_a_command(&self) -> HubConfig {
            HubConfig::parse(&format!(
                "{}{}",
                base(self.dir.path()).replace("kind = \"process\"", "kind = \"test\""),
                self.db.database_table(&self.dir.path().join("pg-password"))
            ))
            .unwrap()
        }

        fn place(&self) -> std::path::PathBuf {
            crate::config::layout(&self.from).database()
        }

        /// Whether the data directory holds a pending marker of a copy
        /// back.
        fn pending_back(&self) -> bool {
            matches!(
                database::moved(&self.data_dir()),
                Ok(Moved::Pending(to)) if to.way == Way::ToSqlite
            )
        }

        /// The copy's id the pending marker names.
        fn marker_copy_id(&self) -> String {
            match database::moved(&self.data_dir()) {
                Ok(Moved::Pending(to)) => to.copy_id,
                other => panic!("no pending marker: {other:?}"),
            }
        }

        /// The digest the pending marker names.
        fn marker_sha256(&self) -> String {
            match database::moved(&self.data_dir()) {
                Ok(Moved::Pending(to)) => to.file_sha256,
                other => panic!("no pending marker: {other:?}"),
            }
        }

        fn building(&self) -> std::path::PathBuf {
            let mut name = self.place().into_os_string();
            name.push(".copying");
            name.into()
        }

        /// What the source's mark says, if it was marked as left.
        async fn marked(&self) -> Option<String> {
            let mut admin = self.db.admin().await;
            sqlx::query_scalar("SELECT holder FROM leases WHERE name = $1")
                .bind("database-left")
                .fetch_optional(&mut admin)
                .await
                .unwrap()
        }

        /// The mark gone, as from a dump restored into the schema, which
        /// leaves out the rows of `leases`.
        async fn unmark(&self) {
            let mut admin = self.db.admin().await;
            sqlx::query("DELETE FROM leases WHERE name = $1")
                .bind("database-left")
                .execute(&mut admin)
                .await
                .unwrap();
        }
    }

    /// A Hub on PostgreSQL with `config`, run in a process of its own (a
    /// runtime of its own), that writes the user `name`.
    fn hub_writes(config: &HubConfig, name: &str) -> Result<(), String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let layout = crate::config::layout(config);
            crate::startup::ensure_layout_for(&layout, false).unwrap();
            let opened =
                database::open(config, &layout, &database::holder("test"), Duration::ZERO).await?;
            openseat_store::repo::UserRepo::insert_user(
                &opened.store,
                &openseat_store::conformance::user(name),
            )
            .await
            .map_err(|e| database::store_refusal(&e))?;
            opened.finish().await;
            Ok(())
        })
    }

    /// C61(10), (3): a final marker is right for the database that holds
    /// its installation, whatever address it names: one of the first
    /// builds (host, database and schema only), one without `to` or a
    /// port, one at a changed address. One naming another installation is
    /// refused, with both in full, the port included.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_final_marker_names_the_installation_not_the_address() {
        let Some(case) = case("a_final_marker_names_the_installation_not_the_address").await else {
            return;
        };
        run(&case.from, &case.to).await.unwrap();
        let Ok(Moved::Final(to)) = database::moved(&case.data_dir()) else {
            panic!("the marker is not final");
        };
        let quoted = |value: &str| toml::Value::String(value.to_owned()).to_string();
        // The first format.
        case.write_marker(&format!(
            "moved_at = \"2026-01-01T00:00:00Z\"\nhost = {}\ndatabase = {}\nschema = {}\n",
            quoted(&to.host),
            quoted(&to.database),
            quoted(&to.schema)
        ));
        assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
        assert_moved_refusal(case.sqlite_starts().await, "moved to PostgreSQL");
        // Without `to` and without a port.
        case.write_marker(&format!(
            "state = \"final\"\ninstallation = {}\nhost = {}\ndatabase = {}\nschema = {}\n",
            quoted(&case.source_id),
            quoted(&to.host),
            quoted(&to.database),
            quoted(&to.schema)
        ));
        assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
        // The same installation at another address: a fail-over, a
        // restore under another name.
        let moved = MovedTo {
            host: "elsewhere.invalid".to_owned(),
            port: 1,
            database: "renamed".to_owned(),
            ..to.clone()
        };
        case.write_marker(&moved.marker("final", 21));
        assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
        // Another installation.
        let other = MovedTo {
            installation: "another-installation".to_owned(),
            ..to.clone()
        };
        case.write_marker(&other.marker("final", 21));
        let why = case.postgres_starts().await.unwrap_err();
        assert!(why.contains("storage.database_moved"), "{why}");
        assert!(why.contains("another-installation"), "{why}");
        assert!(why.contains(&case.source_id), "{why}");
        assert!(why.contains(&format!("port {}", to.port)), "{why}");
    }

    /// C61(1), (10), C62(1): the race of the review. The copy back has
    /// marked its source and not yet renamed; its lease ends (a stalled
    /// process), and a Hub on PostgreSQL with the same data directory
    /// takes it. The Hub must settle the pending marker, and cannot: the
    /// copy holds the lock at the SQLite place. It is refused and writes
    /// nothing. The copy, its source marked, needs its lease no more: it
    /// puts its file in place and ends. The installation is on SQLite,
    /// and PostgreSQL is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hub_started_while_the_copy_back_is_held_before_its_rename_does_not_settle() {
        let Some(case) =
            case("a_hub_started_while_the_copy_back_is_held_before_its_rename_does_not_settle")
                .await
        else {
            return;
        };
        case.on_postgres().await;
        case.use_postgres("written-on-postgres").await;
        let admin = Arc::new(tokio::sync::Mutex::new(case.db.admin().await));
        let said: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let (keep, to) = (Arc::clone(&said), case.to.clone());
        let seams = Seams {
            before_rename: Some(Box::new(move || {
                let (admin, keep, to) = (Arc::clone(&admin), Arc::clone(&keep), to.clone());
                Box::pin(async move {
                    sqlx::query("UPDATE leases SET expires_at = 0 WHERE name = 'hub'")
                        .execute(&mut *admin.lock().await)
                        .await
                        .unwrap();
                    // A Hub of its own, as another process is.
                    let why = tokio::task::spawn_blocking(move || {
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .unwrap();
                        rt.block_on(async {
                            let layout = crate::config::layout(&to);
                            let opened = database::open(
                                &to,
                                &layout,
                                &database::holder("test"),
                                Duration::ZERO,
                            )
                            .await;
                            match opened {
                                Ok(opened) => {
                                    opened.finish().await;
                                    "the Hub started".to_owned()
                                }
                                Err(why) => why,
                            }
                        })
                    })
                    .await
                    .unwrap();
                    *keep.lock().unwrap() = Some(why);
                })
            })),
            ..Seams::default()
        };
        let copied = to_sqlite(&case.to, &case.from, &seams).await.unwrap();
        let hub = said.lock().unwrap().take().unwrap();
        assert!(hub.contains("still runs"), "{hub}");
        assert!(hub.contains("storage.database_in_use"), "{hub}");
        assert!(copied.contains("Copied"), "{copied}");
        assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
        case.sqlite_starts().await.unwrap();
        assert!(case.sqlite_has_user("written-on-postgres").await);
        assert_refused_on_postgres(case.postgres_starts().await);
    }

    /// C61(1), (10), C62(1): a lease found not renewed once the pending
    /// marker is written stops the copy back before its mark: nothing is
    /// in place, the source is not marked, and the marker says again what
    /// it said, so a Hub on PostgreSQL starts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lease_lost_during_the_copy_back_puts_nothing_in_place() {
        let Some(case) = case("a_lease_lost_during_the_copy_back_puts_nothing_in_place").await
        else {
            return;
        };
        case.on_postgres().await;
        let admin = Arc::new(tokio::sync::Mutex::new(case.db.admin().await));
        let seams = Seams {
            after_marker: Some(Box::new(move || {
                let admin = Arc::clone(&admin);
                Box::pin(async move {
                    sqlx::query(
                        "UPDATE leases SET holder = 'another', fencing = fencing + 1 \
                         WHERE name = 'hub'",
                    )
                    .execute(&mut *admin.lock().await)
                    .await
                    .unwrap();
                    // Past the renewals and the copy's own deadline.
                    tokio::time::sleep(database::STOP_WORK_AFTER + Duration::from_secs(1)).await;
                })
            })),
            ..Seams::default()
        };
        let before = database::moved(&case.data_dir());
        let why = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
        assert!(why.contains("nothing was put in place"), "{why}");
        assert!(!case.place().exists());
        assert!(!case.building().exists());
        assert_eq!(database::moved(&case.data_dir()), before);
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Final(to)) if to.way == Way::ToPostgres
        ));
        assert_eq!(case.marked().await, None);
        case.end_lease().await;
        assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Final(to)) if to.way == Way::ToPostgres
        ));
        assert_moved_refusal(case.sqlite_starts().await, "moved to PostgreSQL");
    }

    /// C61(10): a copy back while a Hub on PostgreSQL holds the lease is
    /// refused, and changes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_back_is_refused_while_a_hub_holds_the_lease() {
        let Some(case) = case("a_copy_back_is_refused_while_a_hub_holds_the_lease").await else {
            return;
        };
        case.on_postgres().await;
        let before = database::moved(&case.data_dir());
        let layout = crate::config::layout(&case.to);
        let hub = database::open(&case.to, &layout, &database::holder("test"), Duration::ZERO)
            .await
            .unwrap();
        let why = run(&case.to, &case.from).await.unwrap_err();
        assert!(why.contains("storage.database_in_use"), "{why}");
        assert_eq!(database::moved(&case.data_dir()), before);
        assert!(!case.place().exists());
        assert!(!case.building().exists());
        hub.finish().await;
    }

    /// C61(10), (1), (8), C62(2), (6): a copy back killed after its
    /// pending marker, or after it marked the source and before its
    /// rename, keeps its lock and lease until its process ends and its
    /// lease runs out: nothing settles it meanwhile. A command, `init-admin`
    /// among them, refuses a pending marker and leaves it. Then a rerun or a
    /// Hub on PostgreSQL settles it: no mark, the installation stays on
    /// PostgreSQL (a rerun then copies); the source marked, the rename is
    /// finished from the file beside the place, and the installation is on
    /// SQLite.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_killed_copy_back_is_settled_by_a_rerun_or_a_hub() {
        for (at, by_the_hub) in [
            (CrashAt::MarkerWritten, false),
            (CrashAt::MarkerWritten, true),
            (CrashAt::SourceMarked, false),
            (CrashAt::SourceMarked, true),
        ] {
            let Some(case) = case("a_killed_copy_back_is_settled_by_a_rerun_or_a_hub").await else {
                return;
            };
            case.on_postgres().await;
            let seams = Seams {
                crash_at: Some(at),
                ..Seams::default()
            };
            let killed = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
            assert_eq!(killed, CRASHED, "{at:?}, by the Hub: {by_the_hub}");
            let pending = || {
                matches!(
                    database::moved(&case.data_dir()),
                    Ok(Moved::Pending(to)) if to.way == Way::ToSqlite
                )
            };
            assert!(pending(), "{at:?}");
            // Nothing in place; the file beside it; the mark only after it.
            assert!(!case.place().exists(), "{at:?}");
            assert!(case.building().exists(), "{at:?}");
            assert_eq!(
                case.marked().await.is_some(),
                at == CrashAt::SourceMarked,
                "{at:?}"
            );
            // The lock and the lease are held.
            let held = run(&case.to, &case.from).await.unwrap_err();
            assert!(held.contains("storage.database_in_use"), "{at:?}: {held}");
            let hub = case.postgres_starts().await.unwrap_err();
            assert!(hub.contains("storage.database_in_use"), "{at:?}: {hub}");
            assert_moved_refusal(case.sqlite_starts().await, "back from");
            // The process ends; its lease runs out.
            drop(seams.crashed.lock().unwrap().take());
            case.end_lease().await;
            // A command refuses the pending marker, and leaves it. Marked
            // or not, the refusal names what settles it (C63(5)).
            let refused = database::open_for_command(&case.to, "a-test-command").await;
            let why = refused.err().expect("the command opened the database");
            assert!(why.contains("storage.database_moved"), "{at:?}: {why}");
            assert!(why.contains("either settles it"), "{at:?}: {why}");
            assert_eq!(
                why.contains("left it"),
                at == CrashAt::SourceMarked,
                "{at:?}: {why}"
            );
            assert!(pending(), "{at:?}");
            // So does `check`, which settles nothing (C61(4), C63(5)).
            let (report, _) = crate::check::report(&case.to).await;
            assert!(report.contains("MOVED"), "{at:?}: {report}");
            assert!(report.contains("either settles it"), "{at:?}: {report}");
            assert!(pending(), "{at:?}");
            // `init-admin`'s start (C62(3)), with a backend of the kind
            // `test`: a `process` backend is refused as root before the
            // database is opened, and this statement holds for root too.
            let why = crate::startup::build_for_command(case.for_a_command())
                .await
                .err()
                .expect("init-admin's start opened the database");
            assert!(why.contains("storage.database_moved"), "{at:?}: {why}");
            assert!(why.contains("either settles it"), "{at:?}: {why}");
            assert!(pending(), "{at:?}");
            match (at, by_the_hub) {
                (CrashAt::MarkerWritten, false) => {
                    let copied = run(&case.to, &case.from).await.unwrap();
                    assert!(copied.contains("Copied"), "{copied}");
                    case.sqlite_starts().await.unwrap();
                    assert_refused_on_postgres(case.postgres_starts().await);
                }
                (CrashAt::MarkerWritten, true) => {
                    assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
                    assert_moved_refusal(case.sqlite_starts().await, "moved to PostgreSQL");
                    assert!(!case.building().exists());
                }
                (_, false) => {
                    let settled = run(&case.to, &case.from).await.unwrap();
                    assert!(settled.contains("Nothing was copied again"), "{settled}");
                    case.sqlite_starts().await.unwrap();
                    assert_refused_on_postgres(case.postgres_starts().await);
                }
                (_, true) => {
                    assert_refused_on_postgres(case.postgres_starts().await);
                    assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
                    case.sqlite_starts().await.unwrap();
                }
            }
        }
    }

    /// C61(8), (10): a SQLite database at the place is the copy back's
    /// result only when it is the file the copy made. An older database
    /// of the same installation put back under a pending marker is
    /// refused, by a Hub and by a rerun.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_older_database_under_a_pending_marker_is_refused() {
        let Some(case) = case("an_older_database_under_a_pending_marker_is_refused").await else {
            return;
        };
        case.on_postgres().await;
        let seams = Seams {
            crash_at: Some(CrashAt::MarkerWritten),
            ..Seams::default()
        };
        assert_eq!(
            to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
            CRASHED
        );
        drop(seams.crashed.lock().unwrap().take());
        case.end_lease().await;
        std::fs::copy(case.dir.path().join("hub.db.before-postgres"), case.place()).unwrap();
        let hub = case.postgres_starts().await.unwrap_err();
        assert!(hub.contains("not the one that copy made"), "{hub}");
        let again = run(&case.to, &case.from).await.unwrap_err();
        assert!(again.contains("not the one that copy made"), "{again}");
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Pending(_))
        ));
    }

    /// C61(2), (10): after a copy back the PostgreSQL database says it was
    /// left. A Hub with another data directory (a second host, a new
    /// volume), `backup` from there and `check` refuse it or say MOVED.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_database_left_is_refused_from_any_data_directory() {
        let Some(case) = case("a_database_left_is_refused_from_any_data_directory").await else {
            return;
        };
        case.on_postgres().await;
        run(&case.to, &case.from).await.unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let other = case.postgres_in(elsewhere.path());
        let layout = crate::config::layout(&other);
        crate::startup::ensure_layout_for(&layout, false).unwrap();
        let why = database::open(&other, &layout, &database::holder("test"), Duration::ZERO)
            .await
            .err()
            .expect("a Hub started on the database that was left");
        assert!(why.contains("left it"), "{why}");
        assert!(why.contains("storage.database_moved"), "{why}");
        let backup = crate::backup::run(&other, &elsewhere.path().join("backup")).await;
        assert!(backup.unwrap_err().contains("left it"));
        assert!(!elsewhere.path().join("backup").exists());
        for config in [&other, &case.to] {
            let (report, _) = crate::check::report(config).await;
            assert!(
                report.contains("MOVED") && report.contains("left it"),
                "{report}"
            );
        }
    }

    /// C62(1), (6): the case of the review (A-M1). The copy back is held
    /// before its mark; its lease passes to a Hub with another data
    /// directory (a second host, a new volume), which starts and writes.
    /// The copy's mark is then refused by the lease's own check: nothing is
    /// in place and the source is not marked, and that Hub works on. Once
    /// it has stopped, the copy back run again settles the marker (no mark:
    /// the installation stayed on PostgreSQL) and copies what that Hub
    /// wrote.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hub_from_another_data_directory_that_takes_the_lease_before_the_mark_stops_the_copy()
    {
        let Some(case) =
            case("a_hub_from_another_data_directory_takes_the_lease_before_the_mark").await
        else {
            return;
        };
        case.on_postgres().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = case.postgres_in(elsewhere.path());
        let admin = Arc::new(tokio::sync::Mutex::new(case.db.admin().await));
        let said: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
        let (keep, hub) = (Arc::clone(&said), other.clone());
        let seams = Seams {
            // The copy stalled: nothing renews its lease, and its local
            // deadline is still open, so only the server's own check of
            // the lease can refuse its mark (C63(7)).
            renewal_held_before_mark: true,
            before_mark: Some(Box::new(move || {
                let (admin, keep, hub) = (Arc::clone(&admin), Arc::clone(&keep), hub.clone());
                Box::pin(async move {
                    // The copy's lease ran out and is another's now.
                    sqlx::query(
                        "UPDATE leases SET holder = 'gone', fencing = fencing + 1, \
                         expires_at = 0 WHERE name = 'hub'",
                    )
                    .execute(&mut *admin.lock().await)
                    .await
                    .unwrap();
                    let wrote =
                        tokio::task::spawn_blocking(move || hub_writes(&hub, "written-elsewhere"))
                            .await
                            .unwrap();
                    *keep.lock().unwrap() = Some(wrote);
                })
            })),
            ..Seams::default()
        };
        let why = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
        said.lock().unwrap().take().unwrap().unwrap();
        assert!(why.contains("could not be marked as left"), "{why}");
        assert!(why.contains("nothing was put in place"), "{why}");
        // The refusal is the server's, not the local deadline's.
        assert!(
            why.contains("the server no longer gives this process"),
            "{why}"
        );
        assert!(!case.place().exists());
        assert_eq!(case.marked().await, None);
        // A failed mark keeps the copy's file beside its place (C63(7)).
        assert_eq!(
            openseat_store::sqlite::copy::file_sha256(&case.building()).unwrap(),
            case.marker_sha256()
        );
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Pending(to)) if to.way == Way::ToSqlite
        ));
        // That Hub works on.
        tokio::task::spawn_blocking(move || hub_writes(&other, "after-the-copy"))
            .await
            .unwrap()
            .unwrap();
        assert_moved_refusal(case.sqlite_starts().await, "back from");
        let copied = run(&case.to, &case.from).await.unwrap();
        assert!(copied.contains("Copied"), "{copied}");
        assert!(!case.building().exists());
        case.sqlite_starts().await.unwrap();
        assert!(case.sqlite_has_user("written-elsewhere").await);
        assert!(case.sqlite_has_user("after-the-copy").await);
        assert_refused_on_postgres(case.postgres_starts().await);
    }

    /// C62(2), (6) and A-L3: a copy back killed after its mark, whose file
    /// is neither in place nor beside it (lost, or another file there), is
    /// refused by a Hub and by a rerun with the way out, and its marker is
    /// left pending: the mark is never taken back. The way out (a dump,
    /// which has no mark, restored into the schema) lets the rerun copy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_marked_source_without_the_copy_s_file_is_refused_with_the_way_out() {
        let Some(case) =
            case("a_marked_source_without_the_copy_s_file_is_refused_with_the_way_out").await
        else {
            return;
        };
        case.on_postgres().await;
        case.use_postgres("written-on-postgres").await;
        let seams = Seams {
            crash_at: Some(CrashAt::SourceMarked),
            ..Seams::default()
        };
        assert_eq!(
            to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
            CRASHED
        );
        drop(seams.crashed.lock().unwrap().take());
        case.end_lease().await;
        let pending = || {
            matches!(
                database::moved(&case.data_dir()),
                Ok(Moved::Pending(to)) if to.way == Way::ToSqlite
            )
        };
        for lost in [false, true] {
            if lost {
                std::fs::remove_file(case.building()).unwrap();
            } else {
                std::fs::write(case.building(), b"not the copy's file").unwrap();
            }
            let hub = case.postgres_starts().await.unwrap_err();
            let again = run(&case.to, &case.from).await.unwrap_err();
            let mark = case.marked().await.unwrap();
            let said = mark.split(" [").next().unwrap();
            for why in [&hub, &again] {
                assert!(why.contains("storage.database_moved"), "{why}");
                assert!(why.contains("marked as left"), "{why}");
                assert!(why.contains("pg_dump"), "{why}");
                assert!(why.contains("--exclude-table-data"), "{why}");
                // C63(3): two steps, the dump checked before the schema is
                // dropped, what the mark says, and the file the rerun
                // removes.
                assert!(why.contains("1. Dump") && why.contains("2. Restore"));
                assert!(why.find("pg_restore -l").unwrap() < why.find("drop the schema").unwrap());
                assert!(why.contains(said), "{said}: {why}");
                assert!(why.contains("removes any file at"), "{why}");
                assert!(why.contains("Do not start the Hub"), "{why}");
            }
            assert!(pending(), "lost: {lost}");
            assert!(case.marked().await.is_some());
            assert!(!case.place().exists());
        }
        case.unmark().await;
        let copied = run(&case.to, &case.from).await.unwrap();
        assert!(copied.contains("Copied"), "{copied}");
        case.sqlite_starts().await.unwrap();
        assert!(case.sqlite_has_user("written-on-postgres").await);
        assert_refused_on_postgres(case.postgres_starts().await);
    }

    /// C62(2): the copy's file in place under a pending marker, and the
    /// source not marked: a copy back marks its source before its rename,
    /// so the source may have been written since. Refused by a Hub and by
    /// a rerun; moved aside, the rerun copies again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_copy_s_file_in_place_without_the_mark_is_refused() {
        let Some(case) = case("the_copy_s_file_in_place_without_the_mark_is_refused").await else {
            return;
        };
        case.on_postgres().await;
        let seams = Seams {
            crash_at: Some(CrashAt::FileInPlace),
            ..Seams::default()
        };
        assert_eq!(
            to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
            CRASHED
        );
        drop(seams.crashed.lock().unwrap().take());
        case.end_lease().await;
        assert!(case.marked().await.is_some());
        case.unmark().await;
        let hub = case.postgres_starts().await.unwrap_err();
        let again = run(&case.to, &case.from).await.unwrap_err();
        for why in [&hub, &again] {
            assert!(why.contains("not marked as left"), "{why}");
            assert!(why.contains("storage.database_moved"), "{why}");
        }
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Pending(_))
        ));
        std::fs::rename(case.place(), case.dir.path().join("hub.db.aside")).unwrap();
        let copied = run(&case.to, &case.from).await.unwrap();
        assert!(copied.contains("Copied"), "{copied}");
        case.sqlite_starts().await.unwrap();
        assert_refused_on_postgres(case.postgres_starts().await);
    }

    /// C63(1), (2), (7): the fault of this row. A copy back in the data
    /// directory A stops with its marker pending and its file beside its
    /// place. A Hub with the data directory B (a second host, a new
    /// volume) takes the lease and writes; then the copy back is run in B,
    /// in full or only as far as its mark. PostgreSQL now carries the mark
    /// of B's copy. In A, a rerun, a Hub, a command and `check` refuse:
    /// the mark is another copy's. A's stale file is not put in place, and
    /// nothing is removed; no dump is offered as a way out, also when A's
    /// file is gone. B holds the installation, with what was written.
    /// Mutation caught: any mark taken as this copy's mark (A's file,
    /// which lacks the later write, is put in place, and one installation
    /// has two SQLite databases).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mark_of_another_copy_does_not_settle_this_data_directory_s_marker() {
        for b_in_full in [true, false] {
            let Some(case) =
                case("a_mark_of_another_copy_does_not_settle_this_data_directory_s_marker").await
            else {
                return;
            };
            case.on_postgres().await;
            // A: stopped after its pending marker, before its mark.
            let seams = Seams {
                crash_at: Some(CrashAt::MarkerWritten),
                ..Seams::default()
            };
            assert_eq!(
                to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
                CRASHED
            );
            drop(seams.crashed.lock().unwrap().take());
            case.end_lease().await;
            let stale = std::fs::read(case.building()).unwrap();
            let marker = std::fs::read(case.data_dir().join(database::MOVED_MARKER)).unwrap();
            // B: a Hub writes, then the copy back.
            let elsewhere = tempfile::tempdir().unwrap();
            let b_postgres = case.postgres_in(elsewhere.path());
            let b_sqlite = case.sqlite_in(elsewhere.path());
            let hub = b_postgres.clone();
            tokio::task::spawn_blocking(move || hub_writes(&hub, "written-elsewhere"))
                .await
                .unwrap()
                .unwrap();
            let b_seams = Seams {
                crash_at: (!b_in_full).then_some(CrashAt::SourceMarked),
                ..Seams::default()
            };
            let b_copied = to_sqlite(&b_postgres, &b_sqlite, &b_seams).await;
            if b_in_full {
                assert!(b_copied.unwrap().contains("Copied"));
            } else {
                assert_eq!(b_copied.unwrap_err(), CRASHED);
                drop(b_seams.crashed.lock().unwrap().take());
                case.end_lease().await;
            }
            let mark = case.marked().await.expect("B's copy marked the database");
            assert!(
                mark.contains(&elsewhere.path().display().to_string()),
                "{mark}"
            );
            assert!(!mark.contains(&case.marker_sha256()), "{mark}");

            // A: nothing settles its marker by B's mark.
            let untouched = |what: &str| {
                assert!(!case.place().exists(), "{what}");
                assert_eq!(std::fs::read(case.building()).unwrap(), stale, "{what}");
                assert_eq!(
                    std::fs::read(case.data_dir().join(database::MOVED_MARKER)).unwrap(),
                    marker,
                    "{what}"
                );
            };
            let said = mark.split(" [").next().unwrap().to_owned();
            let refused = |why: &str, what: &str| {
                assert!(why.contains("storage.database_moved"), "{what}: {why}");
                assert!(
                    why.contains("another copy left this database"),
                    "{what}: {why}"
                );
                assert!(why.contains(&said), "{what}: {why}");
                assert!(why.contains("stale"), "{what}: {why}");
                assert!(
                    why.contains("does not hold the installation's database"),
                    "{what}: {why}"
                );
                assert!(!why.contains("pg_dump"), "{what}: {why}");
                assert!(!why.contains("settles it"), "{what}: {why}");
                // How the directory is cleared for use again (C64(2)).
                assert!(
                    why.contains("To clear this data directory for use again"),
                    "{what}: {why}"
                );
                assert!(why.contains("then remove"), "{what}: {why}");
            };
            let again = run(&case.to, &case.from).await.unwrap_err();
            refused(&again, "a rerun");
            untouched("a rerun");
            let hub = case.postgres_starts().await.unwrap_err();
            refused(&hub, "a Hub");
            untouched("a Hub");
            let command = database::open_for_command(&case.to, "a-test-command").await;
            refused(&command.err().unwrap(), "a command");
            let (report, _) = crate::check::report(&case.to).await;
            assert!(report.contains("MOVED"), "{report}");
            refused(&report, "check");
            untouched("a command and check");
            assert_moved_refusal(case.sqlite_starts().await, "back from");
            // With A's file gone, the answer is the same: no dump.
            std::fs::remove_file(case.building()).unwrap();
            refused(&run(&case.to, &case.from).await.unwrap_err(), "no file");
            refused(&case.postgres_starts().await.unwrap_err(), "no file");
            assert!(!case.place().exists());
            assert!(case.pending_back());
            assert_eq!(case.marked().await.as_deref(), Some(&*mark));
            // Cleared as the message says, the directory holds no marker:
            // the PostgreSQL configuration is refused by the mark alone.
            std::fs::remove_file(case.data_dir().join(database::MOVED_MARKER)).unwrap();
            let cleared = case.postgres_starts().await.unwrap_err();
            assert!(cleared.contains("left it"), "{cleared}");
            assert!(!cleared.contains("another copy"), "{cleared}");

            // B holds the installation, with the later write.
            if !b_in_full {
                let settled = run(&b_postgres, &b_sqlite).await.unwrap();
                assert!(settled.contains("Nothing was copied again"), "{settled}");
            }
            let layout = crate::config::layout(&b_sqlite);
            let opened = database::open(
                &b_sqlite,
                &layout,
                &database::holder("test"),
                Duration::ZERO,
            )
            .await
            .unwrap();
            assert_eq!(
                opened.store.installation_id().await.unwrap(),
                case.source_id
            );
            let wrote =
                openseat_store::repo::UserRepo::user_by_name(&opened.store, "written-elsewhere")
                    .await
                    .unwrap();
            assert!(wrote.is_some());
            opened.finish().await;
        }
    }

    /// C63(2), C64(1): a mark that names no copy's id, as earlier builds
    /// wrote it (with the digest of the copy's file, or with nothing), is
    /// no copy's mark: a pending marker is not settled by it, with the
    /// copy's file beside its place or in place, also when the digest is
    /// the marker's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mark_that_names_no_copy_settles_no_marker() {
        for (at, with_digest) in [
            (CrashAt::SourceMarked, false),
            (CrashAt::SourceMarked, true),
            (CrashAt::FileInPlace, false),
            (CrashAt::FileInPlace, true),
        ] {
            let Some(case) = case("a_mark_that_names_no_copy_settles_no_marker").await else {
                return;
            };
            case.on_postgres().await;
            let seams = Seams {
                crash_at: Some(at),
                ..Seams::default()
            };
            assert_eq!(
                to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
                CRASHED
            );
            drop(seams.crashed.lock().unwrap().take());
            case.end_lease().await;
            // The mark's id and digest are the marker's.
            let mark = case.marked().await.unwrap();
            assert_eq!(case.marker_copy_id().len(), 32);
            assert!(
                mark.ends_with(&format!(
                    " [copy {} sqlite_sha256 {}]",
                    case.marker_copy_id(),
                    case.marker_sha256()
                )),
                "{mark}"
            );
            let earlier = if with_digest {
                format!(
                    "the installation was copied back, said an earlier build [sqlite_sha256 {}]",
                    case.marker_sha256()
                )
            } else {
                "the installation was copied back, said an earlier build".to_owned()
            };
            let mut admin = case.db.admin().await;
            sqlx::query("UPDATE leases SET holder = $1 WHERE name = 'database-left'")
                .bind(&earlier)
                .execute(&mut admin)
                .await
                .unwrap();
            let in_place = case.place().exists();
            assert_eq!(in_place, at == CrashAt::FileInPlace);
            let hub = case.postgres_starts().await.unwrap_err();
            let again = run(&case.to, &case.from).await.unwrap_err();
            for why in [&hub, &again] {
                assert!(why.contains("storage.database_moved"), "{at:?}: {why}");
                assert!(why.contains("names no copy"), "{at:?}: {why}");
                assert!(why.contains("said an earlier build"), "{at:?}: {why}");
                assert!(
                    why.contains("A build before the copy's id wrote this mark"),
                    "{at:?}: {why}"
                );
                assert!(!why.contains("pg_dump"), "{at:?}: {why}");
            }
            assert!(case.pending_back(), "{at:?}");
            assert_eq!(case.place().exists(), in_place, "{at:?}");
            assert_eq!(case.building().exists(), !in_place, "{at:?}");
            // Without a pending marker the mark refuses as any mark does.
            std::fs::remove_file(case.data_dir().join(database::MOVED_MARKER)).unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let other = case.postgres_in(elsewhere.path());
            let why = tokio::task::spawn_blocking(move || hub_writes(&other, "never"))
                .await
                .unwrap()
                .unwrap_err();
            assert!(why.contains("left it"), "{why}");
            assert!(why.contains("storage.database_moved"), "{why}");
        }
    }

    /// C64(1), (6): two copies made equal. The copy back in the data
    /// directory A stops after its marker; the copy back in B is made in
    /// full. Then A's file is made the same bytes as B's, and A's marker
    /// names that digest, as two copies of an unchanged source could be
    /// were the new file reproducible. The mark is still B's: it carries
    /// B's id. A's rerun and a Hub in A refuse, and A's file is not put in
    /// place. A marker without an id, as an earlier build wrote it, is
    /// settled by no mark either.
    /// Mutation caught: the copy told by the digest alone (A's file, equal
    /// to B's at this moment and stale from B's next write on, is put in
    /// place: two SQLite databases of one installation).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_copies_with_equal_files_are_two_copies() {
        for marker_has_id in [true, false] {
            let Some(case) = case("two_copies_with_equal_files_are_two_copies").await else {
                return;
            };
            case.on_postgres().await;
            let seams = Seams {
                crash_at: Some(CrashAt::MarkerWritten),
                ..Seams::default()
            };
            assert_eq!(
                to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
                CRASHED
            );
            drop(seams.crashed.lock().unwrap().take());
            case.end_lease().await;
            let Ok(Moved::Pending(a)) = database::moved(&case.data_dir()) else {
                panic!("no pending marker");
            };
            // B's copy, in full.
            let elsewhere = tempfile::tempdir().unwrap();
            let b_postgres = case.postgres_in(elsewhere.path());
            let b_sqlite = case.sqlite_in(elsewhere.path());
            let hub = b_postgres.clone();
            tokio::task::spawn_blocking(move || hub_writes(&hub, "written-elsewhere"))
                .await
                .unwrap()
                .unwrap();
            run(&b_postgres, &b_sqlite).await.unwrap();
            let b_file = crate::config::layout(&b_sqlite).database();
            let b_sha256 = openseat_store::sqlite::copy::file_sha256(&b_file).unwrap();
            let mark = case.marked().await.unwrap();
            assert!(mark.contains(&b_sha256), "{mark}");
            assert!(!mark.contains(&a.copy_id), "{mark}");
            // A's copy made equal to B's.
            std::fs::copy(&b_file, case.building()).unwrap();
            let equal = MovedTo {
                file_sha256: b_sha256.clone(),
                copy_id: if marker_has_id {
                    a.copy_id.clone()
                } else {
                    String::new()
                },
                ..a.clone()
            };
            case.write_marker(&equal.marker("pending", 21));
            assert_eq!(case.marker_sha256(), b_sha256);
            let again = run(&case.to, &case.from).await.unwrap_err();
            let hub = case.postgres_starts().await.unwrap_err();
            for why in [&again, &hub] {
                assert!(why.contains("storage.database_moved"), "{why}");
                assert!(why.contains("another copy left this database"), "{why}");
                assert!(!why.contains("pg_dump"), "{why}");
            }
            assert!(!case.place().exists());
            assert_eq!(
                openseat_store::sqlite::copy::file_sha256(&case.building()).unwrap(),
                b_sha256
            );
            assert!(case.pending_back());
            assert_moved_refusal(case.sqlite_starts().await, "back from");
        }
    }

    /// C64(4): settling removes from beside the place only the file its
    /// copy made, by its digest. Another file there is left: when the
    /// copy's file is in place (the marker goes), and when the copy did
    /// not get as far as its mark (the marker says PostgreSQL again).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settling_leaves_a_file_beside_the_place_that_is_not_its_copy_s() {
        for at in [CrashAt::FileInPlace, CrashAt::MarkerWritten] {
            let Some(case) =
                case("settling_leaves_a_file_beside_the_place_that_is_not_its_copy_s").await
            else {
                return;
            };
            case.on_postgres().await;
            let seams = Seams {
                crash_at: Some(at),
                ..Seams::default()
            };
            assert_eq!(
                to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
                CRASHED
            );
            drop(seams.crashed.lock().unwrap().take());
            case.end_lease().await;
            std::fs::write(case.building(), b"a file the operator put there").unwrap();
            assert_refused_or_started(&case, at).await;
            assert_eq!(
                std::fs::read(case.building()).unwrap(),
                b"a file the operator put there",
                "{at:?}"
            );
        }
    }

    /// C65(1): the copy did not get as far as its mark, and what it left
    /// beside the place cannot be read or removed. A Hub on PostgreSQL
    /// starts all the same, at each start, and leaves the marker pending;
    /// `check` and a command say what is in the way. A rerun of the copy
    /// goes on to its new copy, which removes what is beside the place
    /// first (C65(2)), or says why it cannot. With the way clear, a Hub
    /// settles the marker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_beside_that_cannot_be_removed_keeps_no_hub_on_postgres_from_starting() {
        use std::os::unix::fs::PermissionsExt;
        let name = "a_file_beside_that_cannot_be_removed_keeps_no_hub_on_postgres_from_starting";
        for by_the_hub in [false, true] {
            let Some(case) = case(name).await else {
                return;
            };
            case.on_postgres().await;
            let seams = Seams {
                crash_at: Some(CrashAt::MarkerWritten),
                ..Seams::default()
            };
            assert_eq!(
                to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
                CRASHED
            );
            drop(seams.crashed.lock().unwrap().take());
            case.end_lease().await;
            // A side file that cannot be removed as a file, for root too.
            let mut wal = case.building().into_os_string();
            wal.push("-wal");
            let wal = std::path::PathBuf::from(wal);
            let _ = std::fs::remove_file(&wal);
            std::fs::create_dir(&wal).unwrap();
            std::fs::write(wal.join("kept"), b"").unwrap();
            for start in 0..2 {
                assert_eq!(
                    case.postgres_starts().await.unwrap(),
                    case.source_id,
                    "start {start}"
                );
                assert!(case.pending_back(), "start {start}");
                assert!(wal.join("kept").exists(), "start {start}");
                assert!(case.marked().await.is_none(), "start {start}");
            }
            assert_moved_refusal(case.sqlite_starts().await, "back from");
            let (report, _) = crate::check::report(&case.to).await;
            assert!(report.contains("MOVED"), "{report}");
            assert!(report.contains("cannot read or remove"), "{report}");
            let refused = database::open_for_command(&case.to, "a-test-command").await;
            let why = refused.err().expect("the command opened the database");
            assert!(why.contains("cannot read or remove"), "{why}");
            assert!(case.pending_back());
            // A rerun goes on to a new copy, which cannot begin.
            let why = run(&case.to, &case.from).await.unwrap_err();
            assert!(why.contains("nothing was committed"), "{why}");
            assert!(case.pending_back());
            assert!(!case.place().exists());
            std::fs::remove_dir_all(&wal).unwrap();
            if by_the_hub {
                assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
                assert!(matches!(
                    database::moved(&case.data_dir()),
                    Ok(Moved::Final(to)) if to.way == Way::ToPostgres
                ));
                continue;
            }
            // A file that cannot be read: not for root, which reads it.
            if !rustix::process::geteuid().is_root() {
                let sha = match database::moved(&case.data_dir()) {
                    Ok(Moved::Pending(to)) => to.file_sha256,
                    other => panic!("{other:?}"),
                };
                // The copy's own file went with the first start.
                assert!(!case.building().exists());
                std::fs::write(case.building(), b"a file no one may read").unwrap();
                std::fs::set_permissions(case.building(), std::fs::Permissions::from_mode(0o000))
                    .unwrap();
                assert_ne!(sha, "");
                assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
                assert!(case.pending_back());
                assert!(case.building().exists());
            }
            // The rerun removes what is beside the place, unlooked, and
            // copies (C65(2)).
            let copied = run(&case.to, &case.from).await.unwrap();
            assert!(copied.contains("Copied"), "{copied}");
            assert!(!case.building().exists());
            case.sqlite_starts().await.unwrap();
            assert_refused_on_postgres(case.postgres_starts().await);
        }
    }

    /// C67(2), (3): a Hub runs on PostgreSQL with the marker of a copy
    /// back pending, because of what is beside the place. A command says
    /// that this Hub must be restarted once the file is removed, also
    /// after the file is gone; a rerun of the copy does not go on while
    /// the Hub holds the lease, and changes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hub_that_runs_with_the_marker_pending_is_to_be_restarted_and_keeps_the_copy_out() {
        let name =
            "a_hub_that_runs_with_the_marker_pending_is_to_be_restarted_and_keeps_the_copy_out";
        let Some(case) = case(name).await else {
            return;
        };
        case.on_postgres().await;
        let seams = Seams {
            crash_at: Some(CrashAt::MarkerWritten),
            ..Seams::default()
        };
        assert_eq!(
            to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
            CRASHED
        );
        drop(seams.crashed.lock().unwrap().take());
        case.end_lease().await;
        let mut wal = case.building().into_os_string();
        wal.push("-wal");
        let wal = std::path::PathBuf::from(wal);
        let _ = std::fs::remove_file(&wal);
        std::fs::create_dir(&wal).unwrap();
        std::fs::write(wal.join("kept"), b"").unwrap();
        // The Hub starts, leaves the marker, and runs.
        let layout = crate::config::layout(&case.to);
        let hub = database::open(&case.to, &layout, &database::holder("test"), Duration::ZERO)
            .await
            .unwrap();
        assert!(case.pending_back());
        let marker = std::fs::read(case.data_dir().join(database::MOVED_MARKER)).unwrap();
        for removed in [false, true] {
            if removed {
                std::fs::remove_dir_all(&wal).unwrap();
            }
            let refused = database::open_for_command(&case.to, "a-test-command").await;
            let why = refused.err().expect("the command opened the database");
            assert!(why.contains("storage.database_moved"), "{why}");
            assert!(why.contains("a Hub runs on this database"), "{why}");
            assert!(why.contains("then restart the Hub"), "{why}");
            // The rerun cannot go on under the Hub's lease.
            let why = run(&case.to, &case.from).await.unwrap_err();
            assert!(why.contains("storage.database_in_use"), "{why}");
            assert_eq!(
                std::fs::read(case.data_dir().join(database::MOVED_MARKER)).unwrap(),
                marker
            );
            assert!(!case.place().exists());
            assert!(!case.building().exists());
            assert_eq!(wal.exists(), !removed);
            assert!(case.marked().await.is_none());
        }
        hub.finish().await;
        // Restarted, the Hub settles the marker; the command then opens.
        assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
        assert!(matches!(
            database::moved(&case.data_dir()),
            Ok(Moved::Final(to)) if to.way == Way::ToPostgres
        ));
        let opened = database::open_for_command(&case.to, "a-test-command")
            .await
            .unwrap();
        opened.finish().await;
    }

    /// C67(1): the copy back committed, its database is in place, and a
    /// side file beside the place cannot be removed. The settling leaves
    /// it and goes on, by a rerun and by a Hub: the marker goes, and the
    /// installation is on SQLite. Before, the marker stayed pending and
    /// no Hub started on SQLite.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_side_file_that_cannot_be_removed_does_not_stop_the_settling_of_a_committed_copy() {
        let name =
            "a_side_file_that_cannot_be_removed_does_not_stop_the_settling_of_a_committed_copy";
        for by_the_hub in [false, true] {
            let Some(case) = case(name).await else {
                return;
            };
            case.on_postgres().await;
            let seams = Seams {
                crash_at: Some(CrashAt::FileInPlace),
                ..Seams::default()
            };
            assert_eq!(
                to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
                CRASHED
            );
            drop(seams.crashed.lock().unwrap().take());
            case.end_lease().await;
            assert!(case.pending_back());
            assert!(case.place().exists());
            assert!(!case.building().exists());
            // A side file that cannot be removed as a file, for root too.
            let mut journal = case.building().into_os_string();
            journal.push("-journal");
            let journal = std::path::PathBuf::from(journal);
            std::fs::create_dir(&journal).unwrap();
            std::fs::write(journal.join("kept"), b"").unwrap();
            if by_the_hub {
                assert_refused_on_postgres(case.postgres_starts().await);
            } else {
                let settled = run(&case.to, &case.from).await.unwrap();
                assert!(settled.contains("Nothing was copied again"), "{settled}");
            }
            assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
            assert!(journal.join("kept").exists(), "it is left");
            case.sqlite_starts().await.unwrap();
            assert_refused_on_postgres(case.postgres_starts().await);
        }
    }

    /// A Hub on PostgreSQL settles the marker a copy stopped at `at` left:
    /// after the file is in place it refuses, and the marker is gone;
    /// before the mark it starts, and the marker says PostgreSQL again.
    async fn assert_refused_or_started(case: &Case, at: CrashAt) {
        if at == CrashAt::FileInPlace {
            assert_refused_on_postgres(case.postgres_starts().await);
            assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
        } else {
            assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
            assert!(matches!(
                database::moved(&case.data_dir()),
                Ok(Moved::Final(to)) if to.way == Way::ToPostgres
            ));
        }
    }

    /// C63(4), C64(4), (5): the copy's file is in place by a hard link, and
    /// its other name beside the place could not be removed. The copy says
    /// that its database is in place, not that it could not be put there,
    /// and leaves its marker pending. The settling removes the other name
    /// first, then the marker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_in_place_with_its_other_name_left_says_so_and_is_settled() {
        use std::os::unix::fs::MetadataExt;
        for by_the_hub in [false, true] {
            let Some(case) =
                case("a_copy_in_place_with_its_other_name_left_says_so_and_is_settled").await
            else {
                return;
            };
            case.on_postgres().await;
            let seams = Seams {
                old_name_left: true,
                ..Seams::default()
            };
            let why = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
            assert!(why.contains("the new SQLite database is in place"), "{why}");
            assert!(why.contains("its other name"), "{why}");
            assert!(why.contains("stays pending"), "{why}");
            assert!(!why.contains("could not be put in place"), "{why}");
            assert!(case.pending_back());
            assert_eq!(std::fs::metadata(case.place()).unwrap().nlink(), 2);
            assert!(case.building().exists());
            assert_moved_refusal(case.sqlite_starts().await, "back from");
            if by_the_hub {
                assert_refused_on_postgres(case.postgres_starts().await);
            } else {
                let settled = run(&case.to, &case.from).await.unwrap();
                assert!(settled.contains("Nothing was copied again"), "{settled}");
            }
            assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
            assert!(!case.building().exists());
            assert_eq!(std::fs::metadata(case.place()).unwrap().nlink(), 1);
            case.sqlite_starts().await.unwrap();
        }
    }

    /// C63(7), the lost answer: the mark is written, and the copy is told
    /// that it failed. The copy stops with its marker pending, and keeps
    /// its file beside its place; the mark is this copy's, so a rerun or a
    /// Hub finishes the rename.
    /// Mutation caught: the file removed when the mark fails (the settling
    /// then finds the mark and no file, and asks for a dump and a restore).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mark_written_although_the_copy_was_told_it_failed_is_settled() {
        for by_the_hub in [false, true] {
            let Some(case) =
                case("a_mark_written_although_the_copy_was_told_it_failed_is_settled").await
            else {
                return;
            };
            case.on_postgres().await;
            case.use_postgres("written-on-postgres").await;
            let seams = Seams {
                mark_answer_lost: true,
                ..Seams::default()
            };
            let why = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
            assert!(why.contains("could not be marked as left"), "{why}");
            assert!(why.contains("stays pending"), "{why}");
            assert!(case.pending_back());
            assert!(!case.place().exists());
            assert_eq!(
                openseat_store::sqlite::copy::file_sha256(&case.building()).unwrap(),
                case.marker_sha256()
            );
            let mark = case.marked().await.expect("the mark was written");
            assert!(mark.contains(&case.marker_sha256()), "{mark}");
            assert_moved_refusal(case.sqlite_starts().await, "back from");
            if by_the_hub {
                assert_refused_on_postgres(case.postgres_starts().await);
            } else {
                let settled = run(&case.to, &case.from).await.unwrap();
                assert!(settled.contains("Nothing was copied again"), "{settled}");
            }
            assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
            assert!(!case.building().exists());
            case.sqlite_starts().await.unwrap();
            assert!(case.sqlite_has_user("written-on-postgres").await);
            assert_refused_on_postgres(case.postgres_starts().await);
        }
    }

    /// C61(10), C63(7): a Hub on the same data directory takes the lease
    /// while the copy back is held before its mark (a stalled process: its
    /// lease ran out, and nothing renews it). The Hub must settle the
    /// pending marker and cannot, since the copy holds the lock at the
    /// SQLite place: it is refused. The copy's mark is refused by the
    /// server's check: the lease was another's meanwhile. Nothing is in
    /// place and the source is not marked; the marker stays pending with
    /// the file beside. A later Hub or rerun settles it: the installation
    /// stayed on PostgreSQL.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hub_on_the_same_data_directory_that_takes_the_lease_before_the_mark() {
        for by_the_hub in [false, true] {
            let Some(case) =
                case("a_hub_on_the_same_data_directory_that_takes_the_lease_before_the_mark").await
            else {
                return;
            };
            case.on_postgres().await;
            let admin = Arc::new(tokio::sync::Mutex::new(case.db.admin().await));
            let said: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let (keep, to) = (Arc::clone(&said), case.to.clone());
            let seams = Seams {
                renewal_held_before_mark: true,
                before_mark: Some(Box::new(move || {
                    let (admin, keep, to) = (Arc::clone(&admin), Arc::clone(&keep), to.clone());
                    Box::pin(async move {
                        sqlx::query("UPDATE leases SET expires_at = 0 WHERE name = 'hub'")
                            .execute(&mut *admin.lock().await)
                            .await
                            .unwrap();
                        let why = tokio::task::spawn_blocking(move || {
                            let rt = tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                                .unwrap();
                            rt.block_on(async {
                                let layout = crate::config::layout(&to);
                                let opened = database::open(
                                    &to,
                                    &layout,
                                    &database::holder("test"),
                                    Duration::ZERO,
                                )
                                .await;
                                match opened {
                                    Ok(opened) => {
                                        opened.finish().await;
                                        "the Hub started".to_owned()
                                    }
                                    Err(why) => why,
                                }
                            })
                        })
                        .await
                        .unwrap();
                        *keep.lock().unwrap() = Some(why);
                    })
                })),
                ..Seams::default()
            };
            let why = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
            let hub = said.lock().unwrap().take().unwrap();
            assert!(hub.contains("still runs"), "{hub}");
            assert!(hub.contains("storage.database_in_use"), "{hub}");
            assert!(why.contains("could not be marked as left"), "{why}");
            assert!(
                why.contains("the server no longer gives this process"),
                "{why}"
            );
            assert!(why.contains("stays pending"), "{why}");
            assert!(!case.place().exists());
            assert!(case.building().exists());
            assert_eq!(case.marked().await, None);
            assert!(case.pending_back());
            assert_moved_refusal(case.sqlite_starts().await, "back from");
            if by_the_hub {
                assert_eq!(case.postgres_starts().await.unwrap(), case.source_id);
                assert!(matches!(
                    database::moved(&case.data_dir()),
                    Ok(Moved::Final(to)) if to.way == Way::ToPostgres
                ));
                assert!(!case.building().exists());
                assert_moved_refusal(case.sqlite_starts().await, "moved to PostgreSQL");
            } else {
                let copied = run(&case.to, &case.from).await.unwrap();
                assert!(copied.contains("Copied"), "{copied}");
                case.sqlite_starts().await.unwrap();
                assert_refused_on_postgres(case.postgres_starts().await);
            }
        }
    }

    /// C63(7): a file, or a side file, that appears at the place between
    /// the mark and the rename. The copy replaces nothing: it stops with
    /// its source marked, its marker pending and its file beside the
    /// place. While the file is there no settling puts the copy's file in
    /// place; once it is moved away, a rerun or a Hub finishes the rename.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_that_appears_at_the_place_after_the_mark_is_not_replaced() {
        for (side, by_the_hub) in [("", false), ("", true), ("-wal", false), ("-wal", true)] {
            let Some(case) =
                case("a_file_that_appears_at_the_place_after_the_mark_is_not_replaced").await
            else {
                return;
            };
            case.on_postgres().await;
            let mut appears = case.place().into_os_string();
            appears.push(side);
            let appears = std::path::PathBuf::from(appears);
            let write = appears.clone();
            let seams = Seams {
                before_rename: Some(Box::new(move || {
                    let write = write.clone();
                    Box::pin(async move {
                        std::fs::write(&write, b"not the copy's file").unwrap();
                    })
                })),
                ..Seams::default()
            };
            let why = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
            assert!(why.contains("could not be put in place"), "{side}: {why}");
            assert!(why.contains("appeared while the copy ran"), "{side}: {why}");
            assert!(why.contains("stays pending"), "{side}: {why}");
            let kept = |what: &str| {
                assert_eq!(
                    std::fs::read(&appears).unwrap(),
                    b"not the copy's file",
                    "{side}: {what}"
                );
                assert_eq!(
                    openseat_store::sqlite::copy::file_sha256(&case.building()).unwrap(),
                    case.marker_sha256(),
                    "{side}: {what}"
                );
                assert!(case.pending_back(), "{side}: {what}");
            };
            kept("the copy");
            assert!(case.marked().await.is_some());
            let hub = case.postgres_starts().await.unwrap_err();
            let again = run(&case.to, &case.from).await.unwrap_err();
            for refused in [&hub, &again] {
                if side.is_empty() {
                    assert!(refused.contains("not the one that copy made"), "{refused}");
                } else {
                    assert!(refused.contains("appeared"), "{refused}");
                }
                assert!(!refused.contains("pg_dump"), "{refused}");
            }
            kept("the settling");
            std::fs::remove_file(&appears).unwrap();
            if by_the_hub {
                assert_refused_on_postgres(case.postgres_starts().await);
            } else {
                let settled = run(&case.to, &case.from).await.unwrap();
                assert!(settled.contains("Nothing was copied again"), "{settled}");
            }
            assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
            assert!(!case.building().exists());
            case.sqlite_starts().await.unwrap();
            assert_refused_on_postgres(case.postgres_starts().await);
        }
    }

    /// C63(4): on a file system that makes neither a rename that replaces
    /// nothing nor a hard link, the copy back fails after its mark. The
    /// message names this and gives the way out; the marker stays pending
    /// and the file stays beside its place. Where the rename can be made
    /// (here: the next run), the settling finishes it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rename_the_file_system_cannot_make_safely_fails_after_the_mark_with_the_way_out() {
        let Some(case) = case("a_rename_the_file_system_cannot_make_safely_fails").await else {
            return;
        };
        case.on_postgres().await;
        let seams = Seams {
            no_safe_rename: true,
            ..Seams::default()
        };
        let why = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
        assert!(why.contains("storage.database_moved"), "{why}");
        assert!(
            why.contains("makes no rename that replaces nothing"),
            "{why}"
        );
        assert!(why.contains("to a file system that does"), "{why}");
        assert!(why.contains("1. Dump") && why.contains("pg_dump"), "{why}");
        assert!(why.contains("2. Restore"), "{why}");
        assert!(case.pending_back());
        assert!(case.marked().await.is_some());
        assert!(!case.place().exists());
        assert_eq!(
            openseat_store::sqlite::copy::file_sha256(&case.building()).unwrap(),
            case.marker_sha256()
        );
        // The wording of C64(5).
        assert!(why.contains("server.data_dir"), "{why}");
        assert!(why.contains("keep no second copy"), "{why}");
        // The settling's own path, on the same file system (C64(6)): the
        // rerun finds this copy's mark and its file beside the place, and
        // cannot put it in place either. Same message, same state.
        let again = to_sqlite(&case.to, &case.from, &seams).await.unwrap_err();
        assert!(again.contains("storage.database_moved"), "{again}");
        assert!(
            again.contains("makes no rename that replaces nothing"),
            "{again}"
        );
        assert!(again.contains("Every settling here fails the same way"));
        assert!(again.contains("1. Dump") && again.contains("2. Restore"));
        assert!(case.pending_back());
        assert!(!case.place().exists());
        assert_eq!(
            openseat_store::sqlite::copy::file_sha256(&case.building()).unwrap(),
            case.marker_sha256()
        );
        // Where the rename can be made, the settling finishes it.
        let settled = run(&case.to, &case.from).await.unwrap();
        assert!(settled.contains("Nothing was copied again"), "{settled}");
        case.sqlite_starts().await.unwrap();
        assert_refused_on_postgres(case.postgres_starts().await);
    }

    /// The `PATH` on which `pg_dump` and `pg_restore` are found: with the
    /// directory `OPENSEAT_PG_BIN` names first, as for `tests/db_copy.rs`.
    /// `None`, after a line that says so, where they are not installed;
    /// that fails where `OPENSEAT_REQUIRE_CLIENTS=1`.
    fn path_with_pg_clients(test: &str) -> Option<String> {
        let path = std::env::var("PATH").unwrap_or_default();
        let path = match std::env::var("OPENSEAT_PG_BIN") {
            Ok(bin) => format!("{bin}:{path}"),
            Err(_) => path,
        };
        let found = ["pg_dump", "pg_restore"].iter().all(|program| {
            path.split(':')
                .any(|dir| !dir.is_empty() && Path::new(dir).join(program).is_file())
        });
        if found {
            return Some(path);
        }
        assert!(
            std::env::var("OPENSEAT_REQUIRE_CLIENTS").as_deref() != Ok("1"),
            "pg_dump and pg_restore are not found, and OPENSEAT_REQUIRE_CLIENTS=1 requires them"
        );
        eprintln!("SKIPPED: {test}: pg_dump and pg_restore are not installed");
        None
    }

    /// `command` in a shell in `dir`, as the operator runs it, with the
    /// role's password at hand. Its output.
    fn operator_shell(
        command: &str,
        dir: &Path,
        path: &str,
        db: &openseat_store::testing_postgres::TestDatabase,
    ) -> String {
        let mut shell = std::process::Command::new("/bin/sh");
        shell
            .args(["-c", command])
            .current_dir(dir)
            .env("PATH", path)
            .env("PGPASSWORD", db.password());
        for (name, value) in db.client().1 {
            shell.env(name, value);
        }
        let ran = shell.output().unwrap();
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );
        assert!(ran.status.success(), "{command}: {all}");
        all
    }

    /// C62(2), C63(3), (7): the way out with a real dump and restore. A
    /// copy back killed after its mark loses its file. The refusal prints
    /// the `pg_dump` command; that command is run as printed, the dump is
    /// checked, the schema is dropped and made again, and the dump is
    /// restored with the documented `pg_restore` list. The restored schema
    /// has no mark and passes the copy back's own checks: the rerun
    /// settles the marker left pending and copies, with what was written
    /// before the first copy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_way_out_with_a_real_dump_and_restore_lets_the_rerun_copy() {
        let test = "the_way_out_with_a_real_dump_and_restore_lets_the_rerun_copy";
        let Some(case) = case(test).await else {
            return;
        };
        let Some(path) = path_with_pg_clients(test) else {
            return;
        };
        case.on_postgres().await;
        case.use_postgres("written-on-postgres").await;
        let seams = Seams {
            crash_at: Some(CrashAt::SourceMarked),
            ..Seams::default()
        };
        assert_eq!(
            to_sqlite(&case.to, &case.from, &seams).await.unwrap_err(),
            CRASHED
        );
        drop(seams.crashed.lock().unwrap().take());
        case.end_lease().await;
        std::fs::remove_file(case.building()).unwrap();
        let why = run(&case.to, &case.from).await.unwrap_err();
        // 1. The dump, by the command as printed, and its check.
        let dump = why
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("(umask 077 && ") && line.contains("pg_dump "))
            .unwrap_or_else(|| panic!("no pg_dump command: {why}"))
            .to_owned();
        assert!(!dump.contains(case.db.password()), "{dump}");
        let work = tempfile::tempdir().unwrap();
        operator_shell(&dump, work.path(), &path, &case.db);
        let listed = operator_shell("pg_restore -l ./backup.dump", work.path(), &path, &case.db);
        assert!(listed.contains("TABLE DATA"), "{listed}");
        assert!(
            !listed
                .lines()
                .any(|line| line.contains("TABLE DATA") && line.contains(" leases ")),
            "{listed}"
        );
        // 2. The restore: the schema again, then everything but the
        // schema itself, as "Backup and restore" says. No Hub is started.
        case.db.remake_schema().await;
        let restore = format!(
            "pg_restore -l backup.dump | grep -v ' SCHEMA - ' > list && \
             pg_restore --no-owner --no-privileges --exit-on-error -L list {} backup.dump",
            case.db.client().0
        );
        operator_shell(&restore, work.path(), &path, &case.db);
        assert_eq!(case.marked().await, None);
        assert!(case.pending_back());
        // A file beside the place is removed by the rerun, as the message
        // warns.
        std::fs::write(case.building(), b"a file left beside the place").unwrap();
        let copied = run(&case.to, &case.from).await.unwrap();
        assert!(copied.contains("Copied"), "{copied}");
        assert_eq!(database::moved(&case.data_dir()), Ok(Moved::No));
        assert!(!case.building().exists());
        case.sqlite_starts().await.unwrap();
        assert!(case.sqlite_has_user("written-on-postgres").await);
        assert_refused_on_postgres(case.postgres_starts().await);
    }
}
