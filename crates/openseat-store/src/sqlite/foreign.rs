//! `foreign_bundles`: the archives spaces hold (stage 3b).

use super::{SqliteStore, execute, fetch_list, fetch_opt, get, map_error, parsed};
use crate::model::ForeignBundle;
use crate::repo::{ForeignBundleRepo, StoreError, StoreResult};
use openseat_types::id::{ForeignBundleId, SpaceId};
use sqlx::sqlite::SqliteRow;

fn foreign_bundle_from(row: &SqliteRow) -> StoreResult<ForeignBundle> {
    Ok(ForeignBundle {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        format: get(row, "format")?,
        size: get(row, "size")?,
        uploaded_by: parsed(row, "uploaded_by")?,
        expires_at: get(row, "expires_at")?,
    })
}

impl ForeignBundleRepo for SqliteStore {
    async fn put_foreign_bundle(
        &self,
        bundle: &ForeignBundle,
        keep: &[ForeignBundleId],
        max: usize,
    ) -> StoreResult<Vec<ForeignBundle>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &bundle.space_id.to_string()).await?;
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM spaces WHERE id = ?")
            .bind(bundle.space_id.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        if exists.is_none() {
            return Err(StoreError::NotFound);
        }
        let held = fetch_list(
            sqlx::query("SELECT * FROM foreign_bundles WHERE space_id = ? ORDER BY created_at, id")
                .bind(bundle.space_id.to_string()),
            &mut *tx,
            foreign_bundle_from,
        )
        .await?;
        if held.iter().any(|old| old == bundle) {
            // A repeat of the same put.
            return Ok(Vec::new());
        }
        let (replaced, staying): (Vec<ForeignBundle>, Vec<ForeignBundle>) = held
            .into_iter()
            .partition(|old| old.uploaded_by == bundle.uploaded_by && !keep.contains(&old.id));
        if staying.len() >= max {
            return Err(StoreError::InProgress);
        }
        for old in &replaced {
            execute(
                sqlx::query("DELETE FROM foreign_bundles WHERE id = ?").bind(old.id.to_string()),
                &mut *tx,
            )
            .await?;
        }
        execute(
            sqlx::query(
                "INSERT INTO foreign_bundles (id, created_at, space_id, format, size,
                    uploaded_by, expires_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(bundle.id.to_string())
            .bind(bundle.created_at)
            .bind(bundle.space_id.to_string())
            .bind(&bundle.format)
            .bind(bundle.size)
            .bind(bundle.uploaded_by.to_string())
            .bind(bundle.expires_at),
            &mut *tx,
        )
        .await?;
        execute(
            sqlx::query("UPDATE spaces SET updated_at = MAX(updated_at, ?) WHERE id = ?")
                .bind(bundle.created_at)
                .bind(bundle.space_id.to_string()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(replaced)
    }

    async fn foreign_bundle(&self, id: ForeignBundleId) -> StoreResult<Option<ForeignBundle>> {
        fetch_opt(
            sqlx::query("SELECT * FROM foreign_bundles WHERE id = ?").bind(id.to_string()),
            &self.readers,
            foreign_bundle_from,
        )
        .await
    }

    async fn held_foreign_bundles(&self, space: SpaceId) -> StoreResult<Vec<ForeignBundle>> {
        fetch_list(
            sqlx::query("SELECT * FROM foreign_bundles WHERE space_id = ? ORDER BY created_at, id")
                .bind(space.to_string()),
            &self.readers,
            foreign_bundle_from,
        )
        .await
    }

    async fn list_foreign_bundles(&self) -> StoreResult<Vec<ForeignBundle>> {
        fetch_list(
            sqlx::query("SELECT * FROM foreign_bundles ORDER BY id"),
            &self.readers,
            foreign_bundle_from,
        )
        .await
    }

    async fn delete_foreign_bundle(&self, id: ForeignBundleId) -> StoreResult<bool> {
        let deleted = execute(
            sqlx::query("DELETE FROM foreign_bundles WHERE id = ?").bind(id.to_string()),
            &self.writer,
        )
        .await?;
        Ok(deleted > 0)
    }
}
