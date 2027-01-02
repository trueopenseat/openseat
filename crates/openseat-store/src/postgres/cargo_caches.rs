//! `cargo_cache_generations`: which generation of its Cargo caches a space
//! is at.

use super::spaces::{LOCK_SPACE, space_exists};
use super::tx::End;
use super::{PgStore, get, sql};
use crate::repo::{CargoCacheRepo, StoreError, StoreResult};
use openseat_types::id::SpaceId;
use sqlx::postgres::PgRow;

fn generation_from(row: &PgRow) -> StoreResult<u64> {
    crate::repo::cargo_generation(get(row, "generation")?)
}

impl CargoCacheRepo for PgStore {
    async fn cargo_cache_generation(&self, space: SpaceId) -> StoreResult<u64> {
        let found = self
            .fetch_opt(
                sql("SELECT generation FROM cargo_cache_generations WHERE space_id = $1")
                    .bind(space.to_string()),
                generation_from,
            )
            .await?;
        Ok(found.unwrap_or(0))
    }

    async fn next_cargo_cache_generation(&self, space: SpaceId) -> StoreResult<u64> {
        let space = space.to_string();
        with_retry!(self, "next_cargo_cache_generation", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            if !space_exists(tx, &space).await? {
                return Err(StoreError::NotFound.into());
            }
            let next = tx
                .one(
                    sql(
                        "INSERT INTO cargo_cache_generations (space_id, generation) VALUES ($1, 1)
                         ON CONFLICT (space_id) DO UPDATE
                            SET generation = cargo_cache_generations.generation + 1
                         RETURNING generation",
                    )
                    .bind(&space),
                    generation_from,
                )
                .await?;
            Ok(End::Commit(next))
        })
    }
}
