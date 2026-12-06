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
//! The copy back (C51) is piece 5.1-D2's.

#[cfg(feature = "postgres")]
use crate::database::{self, Holding, Moved, MovedTo};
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
    match (from.database.kind, to.database.kind) {
        (DatabaseKind::Sqlite, DatabaseKind::Postgres) => {}
        (DatabaseKind::Postgres, DatabaseKind::Sqlite) => {
            return Err(with_code(
                "`db copy` copies from SQLite to PostgreSQL in this release: the copy back \
                 to SQLite is not built yet",
                ErrorCode::StorageDatabaseUnsupported,
            ));
        }
        _ => {
            return Err(with_code(
                "`db copy` copies from the SQLite database of `--config` to the PostgreSQL \
                 database of `--to`: give a configuration with [database] kind = \"sqlite\" (or \
                 none) to `--config`, and one with kind = \"postgres\" to `--to`",
                ErrorCode::StorageDatabaseUnsupported,
            ));
        }
    }
    #[cfg(feature = "postgres")]
    {
        to_postgres(from, to, &Seams::default()).await
    }
    #[cfg(not(feature = "postgres"))]
    {
        Err(with_code(
            "the configuration of `--to` names PostgreSQL, and this build of the Hub was made \
             without PostgreSQL (the feature `postgres`)",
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
        Ok(Moved::Pending(to)) => Ok(Some(to)),
        Ok(Moved::No) => Ok(None),
        _ => database::refuse_moved(data_dir).map(|()| None),
    };
    pending(data_dir)?;
    let path = layout.database();
    let refusal = |e: CopyError| match e {
        CopyError::InUse(why) => with_code(why, ErrorCode::StorageDatabaseInUse),
        CopyError::Refused(why) => format!("the copy was refused: {why}"),
        CopyError::Store(e) => database::store_refusal(&e),
        CopyError::Unknown(why) => with_code(why, ErrorCode::StorageDatabaseUnavailable),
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
    let hold = match database::take(
        &hub_store,
        &database::holder(HOLDER),
        std::time::Duration::ZERO,
    )
    .await
    {
        Ok(hold) => hold,
        Err(why) => {
            let _ = export.finish().await;
            target.close().await;
            return Err(format!(
                "{why}. The copy goes into a database no Hub uses: stop the Hub on it"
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
    holding.release().await;
    target.close().await;
    if !export.finish().await.unwrap_or(false) {
        tracing::warn!("the SQLite files differ from those read when the copy began");
    }
    let marker = data_dir.join(database::MOVED_MARKER);
    let keys = if from.server.keys_dir == to.server.keys_dir {
        String::new()
    } else {
        format!(
            "\nThe secrets are sealed by the keys in {}: put the same keys in {} before the \
             Hub starts with the new configuration.",
            from.server.keys_dir.display(),
            to.server.keys_dir.display()
        )
    };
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
        CopyError::Unknown(why) => with_code(why, ErrorCode::StorageDatabaseUnavailable),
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

#[cfg(all(test, feature = "postgres"))]
pub(crate) mod tests {
    use super::*;
    use std::future::Future;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    pub(crate) type Hook = Box<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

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
    /// is refused by a read made before the lease is taken: it displaces
    /// no holder, also one whose lease ran out by the server's clock.
    /// Mutation caught: the comparison made only under the lease (the
    /// wrong Hub takes the lease, and the holder's row names it).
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
        sqlx::query("UPDATE leases SET expires_at = 0 WHERE name = 'hub'")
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
        let holder: String = sqlx::query("SELECT holder FROM leases WHERE name = 'hub'")
            .fetch_one(&mut admin)
            .await
            .unwrap()
            .get("holder");
        assert!(holder.starts_with("hub-a"), "{holder}");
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
}
