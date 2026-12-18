//! The installation's id (stage 5, C45, C48): one row, made by migration
//! 20. Advisory keys are computed from it (C36).

use super::{PgStore, get, migrate, sql};
use crate::model::InstallationPeek;
use crate::repo::{StoreError, StoreResult};

pub(crate) const INSTALLATION_ID: &str = "SELECT id FROM installation";

impl PgStore {
    /// The installation's id.
    pub async fn installation_id(&self) -> StoreResult<String> {
        self.fetch_one(sql(INSTALLATION_ID), |row| get(row, "id"))
            .await
    }

    /// The server's `system_identifier` (`pg_control_system()`): the id
    /// `initdb` gave the cluster, which a restore into another cluster does
    /// not keep. It names the copy of the state that the Hubs outside the
    /// cluster share (stage 6, 6.4-J).
    pub async fn system_identifier(&self) -> StoreResult<String> {
        self.fetch_one(
            sql("SELECT system_identifier::text AS id FROM pg_control_system()"),
            |row| get(row, "id"),
        )
        .await
    }

    /// Records that a Hub outside the cluster uses the database, so that
    /// a Hub of release 6.4-D, which does not know the record, refuses it
    /// (stage 6, 6.4-J; see `migrate::OUTSIDE_RECORD`).
    pub async fn record_outside(&self, now: crate::model::Millis) -> StoreResult<()> {
        let mut conn = self.connection().await?;
        migrate::record_outside(&mut conn, now).await
    }

    /// Whether a Hub outside the cluster recorded its use of the database.
    pub async fn outside_recorded(&self) -> StoreResult<bool> {
        let mut conn = self.connection().await?;
        migrate::outside_recorded(&mut conn).await
    }

    /// Whether the database records that the installation's Hubs take
    /// `hub.lock` (migration 38; stage 6, C94).
    pub async fn hub_lock_recorded(&self) -> StoreResult<bool> {
        let rows: i64 = self
            .fetch_one(
                sql("SELECT count(*) AS n FROM hub_lock WHERE id = 1"),
                |row| get(row, "n"),
            )
            .await?;
        Ok(rows == 1)
    }

    /// What the schema says of its installation, read before anything is
    /// migrated (C56).
    pub async fn peek_installation(&self) -> StoreResult<InstallationPeek> {
        let mut conn = self.connection().await?;
        let limit = self.client_timeout();
        let schema = &*self.inner.schema;
        tokio::time::timeout(limit, async {
            let tables = !migrate::is_empty(&mut conn, schema).await?;
            let id = migrate::installation_id(&mut conn).await?;
            let schema = migrate::applied(&mut conn).await?;
            Ok(InstallationPeek { tables, id, schema })
        })
        .await
        .map_err(|_| {
            StoreError::Unavailable(format!(
                "the database did not answer within {} s",
                limit.as_secs()
            ))
        })?
    }
}
