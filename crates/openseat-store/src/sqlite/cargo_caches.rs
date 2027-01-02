//! `cargo_cache_generations`: which generation of its Cargo caches a space
//! is at.

use super::{SqliteStore, map_error};
use crate::repo::{CargoCacheRepo, StoreError, StoreResult, cargo_generation};
use openseat_types::id::SpaceId;

impl CargoCacheRepo for SqliteStore {
    async fn cargo_cache_generation(&self, space: SpaceId) -> StoreResult<u64> {
        let found: Option<i64> =
            sqlx::query_scalar("SELECT generation FROM cargo_cache_generations WHERE space_id = ?")
                .bind(space.to_string())
                .fetch_optional(&self.readers)
                .await
                .map_err(map_error)?;
        found.map_or(Ok(0), cargo_generation)
    }

    async fn next_cargo_cache_generation(&self, space: SpaceId) -> StoreResult<u64> {
        let space = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space).await?;
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM spaces WHERE id = ?")
            .bind(&space)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        if exists.is_none() {
            return Err(StoreError::NotFound);
        }
        let next: i64 = sqlx::query_scalar(
            "INSERT INTO cargo_cache_generations (space_id, generation) VALUES (?, 1)
             ON CONFLICT (space_id) DO UPDATE SET generation = generation + 1
             RETURNING generation",
        )
        .bind(&space)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_error)?;
        tx.commit().await.map_err(map_error)?;
        cargo_generation(next)
    }
}
