//! `openseat-hub db copy --config <file> --to <file>` (stage 5, piece
//! 5.1-D1; C30, C48, C50): moves an installation from the SQLite database
//! of the first configuration into the PostgreSQL database of the second,
//! while the Hub is stopped.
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
//! 3.  A source or target at another schema version than this release's,
//!     and a target with rows, are refused before anything is written.
//! 4.  Every table of [`openseat_store::copy::TABLES`] is copied by column
//!     name in one PostgreSQL transaction, and read back from both sides;
//!     the commit follows only when every count and digest is equal, and
//!     only while the lease is held (C57).
//! 5.  The SQLite files are hashed again: they must be as they were. Then
//!     `<data_dir>/database_moved` is written, and a Hub, `backup` and
//!     `rotate-keys` with the old configuration refuse
//!     (`storage.database_moved`).
//!
//! The copy back (C51) is piece 5.1-D2's.

#[cfg(feature = "postgres")]
use crate::database::{self, Holding, MOVED_MARKER};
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
    to_postgres(from, to).await
}

#[cfg(feature = "postgres")]
async fn to_postgres(from: &HubConfig, to: &HubConfig) -> Result<String, String> {
    use openseat_store::copy::CopyError;
    use openseat_store::postgres::{Migrations, PgStore};
    use openseat_store::sqlite::SqliteStore;
    use openseat_store::{DatabaseKind as Kind, HubStore};

    let layout = crate::config::layout(from);
    let data_dir = layout.data_dir();
    database::refuse_moved(data_dir)?;
    let path = layout.database();
    let refusal = |e: CopyError| match e {
        CopyError::InUse(why) => with_code(why, ErrorCode::StorageDatabaseInUse),
        CopyError::Refused(why) => format!("the copy was refused: {why}"),
        CopyError::Store(e) => database::store_refusal(&e),
    };

    // 1. The source, under the lock a Hub holds on it.
    let export = SqliteStore::export(&path).await.map_err(refusal)?;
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
    let hold = match hub_store
        .hold_hub(&database::holder(HOLDER), database::lease_timing())
        .await
    {
        Ok(hold) => hold,
        Err(e) => {
            let _ = export.finish().await;
            target.close().await;
            return Err(format!(
                "{}. The copy goes into a database no Hub uses: stop the Hub on it",
                database::store_refusal(&e)
            ));
        }
    };
    let holding = Holding::start(Kind::Postgres, hold);

    let copied = copy_under_lease(&target, export, &holding).await;
    holding.release().await;
    target.close().await;
    let (rows, tables) = copied?;

    // 5. The marker: the old configuration is refused from now on.
    let marker = data_dir.join(MOVED_MARKER);
    let text = format!(
        "# Written by `openseat-hub db copy`: this installation moved to PostgreSQL.\n\
         moved_at = \"{}\"\nschema_version = {release}\nhost = \"{}\"\ndatabase = \"{}\"\n\
         schema = \"{}\"\n",
        openseat_types::api::Timestamp::from_millis(crate::state::now_ms()),
        settings.host,
        settings.name,
        settings.schema
    );
    database::write_private(&marker, &text).map_err(|why| {
        format!(
            "the copy is committed, and the marker was not written: {why}. Write it by hand \
             before anything starts a Hub on the SQLite database"
        )
    })?;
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
    Ok(format!(
        "Copied {tables} tables, {rows} rows, from {} to {}; every table's count and digest \
         are equal on both sides, and the SQLite files are unchanged.\n\
         Wrote {}: a Hub with the old configuration now refuses to start.{keys}\n\
         Start the Hub with the new configuration.\n",
        path.display(),
        settings.describe(),
        marker.display()
    ))
}

/// Steps 3 and 4: the checks of the target, the copy and its commit; then
/// the source's files compared. The number of rows and tables copied.
#[cfg(feature = "postgres")]
async fn copy_under_lease(
    target: &openseat_store::postgres::PgStore,
    mut export: openseat_store::sqlite::copy::SqliteExport,
    holding: &Holding,
) -> Result<(u64, usize), String> {
    use openseat_store::copy::{self, CopyError};
    use openseat_store::postgres::PgStore;
    let refusal = |e: CopyError| match e {
        CopyError::InUse(why) => with_code(why, ErrorCode::StorageDatabaseInUse),
        CopyError::Refused(why) => format!("the copy was refused: {why}"),
        CopyError::Store(e) => {
            format!("{}; nothing was committed", database::store_refusal(&e))
        }
    };
    let version = match target.schema_version_in_database().await {
        Ok(version) => version,
        Err(e) => {
            let _ = export.finish().await;
            return Err(database::store_refusal(&e));
        }
    };
    if version != Some(PgStore::SCHEMA_VERSION) {
        let _ = export.finish().await;
        return Err(format!(
            "the copy was refused: the PostgreSQL schema is at schema version {}, and this \
             release's is {}. Copy into a new schema, or into this one once a Hub of this \
             release migrated it",
            version.unwrap_or(0),
            PgStore::SCHEMA_VERSION
        ));
    }
    let import = match target.begin_import().await {
        Ok(import) => import,
        Err(e) => {
            let _ = export.finish().await;
            return Err(refusal(e));
        }
    };
    let mut import = import;
    let copied = copy::copy(&mut export, &mut import).await;
    let copied = match copied {
        Ok(copied) => copied,
        Err(e) => {
            import.rollback().await;
            let _ = export.finish().await;
            return Err(refusal(e));
        }
    };
    if !holding.can_work() {
        import.rollback().await;
        let _ = export.finish().await;
        return Err(with_code(
            "the copy's lease on the target was not renewed in time; nothing was committed. \
             Copy again",
            ErrorCode::StorageDatabaseUnavailable,
        ));
    }
    if let Err(e) = import.commit().await {
        let _ = export.finish().await;
        return Err(refusal(e));
    }
    let unchanged = export.finish().await.map_err(refusal)?;
    if !unchanged {
        return Err(
            "the SQLite files changed while they were copied, though the copy held the lock a \
             Hub takes: the copy is committed in PostgreSQL, and no marker was written. Find \
             what wrote to the file, empty the PostgreSQL schema, and copy again"
                .to_owned(),
        );
    }
    let rows = copied.tables.iter().map(|(_, digest)| digest.rows).sum();
    Ok((rows, copied.tables.len()))
}

#[cfg(not(feature = "postgres"))]
async fn to_postgres(_from: &HubConfig, _to: &HubConfig) -> Result<String, String> {
    Err(with_code(
        "the configuration of `--to` names PostgreSQL, and this build of the Hub was made \
         without PostgreSQL (the feature `postgres`)",
        ErrorCode::StorageDatabaseUnsupported,
    ))
}
