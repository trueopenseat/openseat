//! The installation's id (stage 5, C45, C48): one row, made by migration
//! 20.

use super::{SqliteStore, map_error};
use crate::repo::{StoreError, StoreResult};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::path::Path;
use std::time::Duration;

const INSTALLATION_ID: &str = "SELECT id FROM installation";

const TABLES: &str = "SELECT count(*) FROM sqlite_master WHERE type = 'table'";

const HAS_INSTALLATION: &str =
    "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'installation'";

const HAS_RECORD: &str =
    "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'";

/// Gives the installation the id its data directory holds, in the
/// transaction of the migration that makes it (C56).
const ADOPT: &str = "UPDATE installation SET id = ?";

/// Gives the installation the id `id`, in the migration's transaction.
pub(super) async fn adopt(tx: &mut sqlx::SqliteConnection, id: &str) -> StoreResult<()> {
    sqlx::query(ADOPT)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(map_error)?;
    Ok(())
}

impl SqliteStore {
    /// The installation's id.
    pub async fn installation_id(&self) -> StoreResult<String> {
        let id: Option<String> = sqlx::query_scalar(INSTALLATION_ID)
            .fetch_optional(&self.readers)
            .await
            .map_err(map_error)?;
        id.ok_or_else(|| StoreError::Unavailable("the database has no installation id".to_owned()))
    }

    /// Whether the database records that the installation's Hubs take
    /// `hub.lock` (migration 38; stage 6, C94).
    pub async fn hub_lock_recorded(&self) -> StoreResult<bool> {
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM hub_lock WHERE id = 1")
            .fetch_one(&self.readers)
            .await
            .map_err(map_error)?;
        Ok(rows == 1)
    }

    /// What the database at `path` says of its installation, read before
    /// anything is migrated (C56): no table and no id when there is no
    /// file. It only reads.
    pub async fn peek_installation(path: &Path) -> StoreResult<crate::model::InstallationPeek> {
        if !path.exists() {
            return Ok(crate::model::InstallationPeek {
                tables: false,
                id: None,
                schema: None,
            });
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let peeked = async {
            let tables: i64 = sqlx::query_scalar(TABLES)
                .fetch_one(&pool)
                .await
                .map_err(map_error)?;
            let has_installation: i64 = sqlx::query_scalar(HAS_INSTALLATION)
                .fetch_one(&pool)
                .await
                .map_err(map_error)?;
            let id = if has_installation > 0 {
                sqlx::query_scalar(INSTALLATION_ID)
                    .fetch_optional(&pool)
                    .await
                    .map_err(map_error)?
            } else {
                None
            };
            let has_record: i64 = sqlx::query_scalar(HAS_RECORD)
                .fetch_one(&pool)
                .await
                .map_err(map_error)?;
            let schema = if has_record > 0 {
                sqlx::query_scalar("SELECT MAX(number) FROM schema_migrations")
                    .fetch_one(&pool)
                    .await
                    .map_err(map_error)?
            } else {
                None
            };
            Ok(crate::model::InstallationPeek {
                tables: tables > 0,
                id,
                schema,
            })
        }
        .await;
        super::close_pool(&pool).await;
        peeked
    }
}
