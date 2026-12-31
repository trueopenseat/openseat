//! `space_generated_values`: the values the Hub makes for spaces.

use super::spaces::{LOCK_SPACE, space_exists};
use super::tx::End;
use super::{PgStore, get, parsed, sql};
use crate::model::GeneratedValue;
use crate::repo::{GeneratedRepo, StoreError, StoreResult};
use openseat_types::id::SpaceId;
use sqlx::postgres::PgRow;

fn generated_value_from(row: &PgRow) -> StoreResult<GeneratedValue> {
    Ok(GeneratedValue {
        space_id: parsed(row, "space_id")?,
        name: get(row, "name")?,
        created_at: get(row, "created_at")?,
        key_id: get(row, "key_id")?,
        ciphertext: get(row, "ciphertext")?,
    })
}

impl GeneratedRepo for PgStore {
    async fn generated_values(&self, space: SpaceId) -> StoreResult<Vec<GeneratedValue>> {
        self.fetch_list(
            sql("SELECT * FROM space_generated_values WHERE space_id = $1 ORDER BY name")
                .bind(space.to_string()),
            generated_value_from,
        )
        .await
    }

    async fn insert_generated_value_if_absent(&self, value: &GeneratedValue) -> StoreResult<bool> {
        let space = value.space_id.to_string();
        with_retry!(self, "insert_generated_value_if_absent", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            if !space_exists(tx, &space).await? {
                return Err(StoreError::NotFound.into());
            }
            let stored = tx
                .execute(
                    sql(
                        "INSERT INTO space_generated_values (space_id, name, created_at, key_id,
                            ciphertext)
                         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (space_id, name) DO NOTHING",
                    )
                    .bind(&space)
                    .bind(&value.name)
                    .bind(value.created_at)
                    .bind(&value.key_id)
                    .bind(&value.ciphertext),
                )
                .await?;
            Ok(End::Commit(stored == 1))
        })
    }

    async fn list_all_generated_values(&self) -> StoreResult<Vec<GeneratedValue>> {
        self.fetch_list(
            sql("SELECT * FROM space_generated_values ORDER BY space_id, name"),
            generated_value_from,
        )
        .await
    }

    async fn reseal_generated_value(
        &self,
        space: SpaceId,
        name: &str,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> StoreResult<bool> {
        with_retry!(self, "reseal_generated_value", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE space_generated_values SET key_id = $1, ciphertext = $2
                         WHERE space_id = $3 AND name = $4 AND key_id = $5",
                    )
                    .bind(key_id)
                    .bind(ciphertext)
                    .bind(space.to_string())
                    .bind(name)
                    .bind(old_key_id),
                )
                .await?;
            Ok(End::Commit(changed == 1))
        })
    }
}
