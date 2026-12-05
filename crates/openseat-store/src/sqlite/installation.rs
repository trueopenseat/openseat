//! The installation's id (stage 5, C45, C48): one row, made by migration
//! 18.

use super::{SqliteStore, map_error};
use crate::repo::{StoreError, StoreResult};

const INSTALLATION_ID: &str = "SELECT id FROM installation";

impl SqliteStore {
    /// The installation's id.
    pub async fn installation_id(&self) -> StoreResult<String> {
        let id: Option<String> = sqlx::query_scalar(INSTALLATION_ID)
            .fetch_optional(&self.readers)
            .await
            .map_err(map_error)?;
        id.ok_or_else(|| StoreError::Unavailable("the database has no installation id".to_owned()))
    }
}
