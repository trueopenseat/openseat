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

    /// What the schema says of its installation, read before anything is
    /// migrated (C56).
    pub async fn peek_installation(&self) -> StoreResult<InstallationPeek> {
        let mut conn = self.connection().await?;
        let limit = self.client_timeout();
        let schema = &*self.inner.schema;
        tokio::time::timeout(limit, async {
            let tables = !migrate::is_empty(&mut conn, schema).await?;
            let id = migrate::installation_id(&mut conn).await?;
            Ok(InstallationPeek { tables, id })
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
