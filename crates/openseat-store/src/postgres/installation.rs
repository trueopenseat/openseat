//! The installation's id (stage 5, C45, C48): one row, made by migration
//! 18. Advisory keys are computed from it (C36).

use super::{PgStore, get, sql};
use crate::repo::StoreResult;

pub(crate) const INSTALLATION_ID: &str = "SELECT id FROM installation";

impl PgStore {
    /// The installation's id.
    pub async fn installation_id(&self) -> StoreResult<String> {
        self.fetch_one(sql(INSTALLATION_ID), |row| get(row, "id"))
            .await
    }
}
