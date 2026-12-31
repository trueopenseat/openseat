//! `space_generated_values`: the values the Hub makes for spaces.

use super::{SqliteStore, execute, fetch_list, get, map_error, parsed};
use crate::model::GeneratedValue;
use crate::repo::{GeneratedRepo, StoreError, StoreResult};
use openseat_types::id::SpaceId;
use sqlx::sqlite::SqliteRow;

fn generated_value_from(row: &SqliteRow) -> StoreResult<GeneratedValue> {
    Ok(GeneratedValue {
        space_id: parsed(row, "space_id")?,
        name: get(row, "name")?,
        created_at: get(row, "created_at")?,
        key_id: get(row, "key_id")?,
        ciphertext: get(row, "ciphertext")?,
    })
}

impl GeneratedRepo for SqliteStore {
    async fn generated_values(&self, space: SpaceId) -> StoreResult<Vec<GeneratedValue>> {
        fetch_list(
            sqlx::query("SELECT * FROM space_generated_values WHERE space_id = ? ORDER BY name")
                .bind(space.to_string()),
            &self.readers,
            generated_value_from,
        )
        .await
    }

    async fn insert_generated_value_if_absent(&self, value: &GeneratedValue) -> StoreResult<bool> {
        let space = value.space_id.to_string();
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
        let stored = execute(
            sqlx::query(
                "INSERT INTO space_generated_values (space_id, name, created_at, key_id,
                    ciphertext)
                 VALUES (?, ?, ?, ?, ?) ON CONFLICT (space_id, name) DO NOTHING",
            )
            .bind(&space)
            .bind(&value.name)
            .bind(value.created_at)
            .bind(&value.key_id)
            .bind(&value.ciphertext),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(stored == 1)
    }

    async fn list_all_generated_values(&self) -> StoreResult<Vec<GeneratedValue>> {
        fetch_list(
            sqlx::query("SELECT * FROM space_generated_values ORDER BY space_id, name"),
            &self.readers,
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
        let changed = execute(
            sqlx::query(
                "UPDATE space_generated_values SET key_id = ?, ciphertext = ?
                 WHERE space_id = ? AND name = ? AND key_id = ?",
            )
            .bind(key_id)
            .bind(ciphertext)
            .bind(space.to_string())
            .bind(name)
            .bind(old_key_id),
            &self.writer,
        )
        .await?;
        Ok(changed == 1)
    }
}
