//! `foreign_bundles`: the archives spaces hold (stage 3b).

use super::spaces::{LOCK_SPACE, space_exists};
use super::tx::End;
use super::{PgStore, get, parsed, sql};
use crate::model::ForeignBundle;
use crate::repo::{ForeignBundleRepo, StoreError, StoreResult};
use openseat_types::id::{ForeignBundleId, SpaceId};
use sqlx::postgres::PgRow;

const HELD: &str = "SELECT * FROM foreign_bundles WHERE space_id = $1 ORDER BY created_at, id";

fn foreign_bundle_from(row: &PgRow) -> StoreResult<ForeignBundle> {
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

impl ForeignBundleRepo for PgStore {
    async fn put_foreign_bundle(
        &self,
        bundle: &ForeignBundle,
        keep: &[ForeignBundleId],
        max: usize,
    ) -> StoreResult<Vec<ForeignBundle>> {
        let space = bundle.space_id.to_string();
        with_retry!(self, "put_foreign_bundle", |tx| {
            // How many a space holds is a decision over its bundles.
            tx.guard_personal(sql(LOCK_SPACE).bind(&space)).await?;
            if !space_exists(tx, &space).await? {
                return Err(StoreError::NotFound.into());
            }
            let held = tx.all(sql(HELD).bind(&space), foreign_bundle_from).await?;
            if held.iter().any(|old| old == bundle) {
                // A repeat of the same put.
                return Ok(End::Rollback(Vec::new()));
            }
            let (replaced, staying): (Vec<ForeignBundle>, Vec<ForeignBundle>) = held
                .into_iter()
                .partition(|old| old.uploaded_by == bundle.uploaded_by && !keep.contains(&old.id));
            if staying.len() >= max {
                return Err(StoreError::InProgress.into());
            }
            for old in &replaced {
                tx.execute(
                    sql("DELETE FROM foreign_bundles WHERE id = $1").bind(old.id.to_string()),
                )
                .await?;
            }
            tx.execute(
                sql(
                    "INSERT INTO foreign_bundles (id, created_at, space_id, format, size,
                        uploaded_by, expires_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(bundle.id.to_string())
                .bind(bundle.created_at)
                .bind(&space)
                .bind(&bundle.format)
                .bind(bundle.size)
                .bind(bundle.uploaded_by.to_string())
                .bind(bundle.expires_at),
            )
            .await?;
            tx.execute(
                sql("UPDATE spaces SET updated_at = GREATEST(updated_at, $1) WHERE id = $2")
                    .bind(bundle.created_at)
                    .bind(&space),
            )
            .await?;
            Ok(End::Commit(replaced))
        })
    }

    async fn foreign_bundle(&self, id: ForeignBundleId) -> StoreResult<Option<ForeignBundle>> {
        self.fetch_opt(
            sql("SELECT * FROM foreign_bundles WHERE id = $1").bind(id.to_string()),
            foreign_bundle_from,
        )
        .await
    }

    async fn held_foreign_bundles(&self, space: SpaceId) -> StoreResult<Vec<ForeignBundle>> {
        self.fetch_list(sql(HELD).bind(space.to_string()), foreign_bundle_from)
            .await
    }

    async fn list_foreign_bundles(&self) -> StoreResult<Vec<ForeignBundle>> {
        self.fetch_list(
            sql("SELECT * FROM foreign_bundles ORDER BY id"),
            foreign_bundle_from,
        )
        .await
    }

    async fn delete_foreign_bundle(&self, id: ForeignBundleId) -> StoreResult<bool> {
        with_retry!(self, "delete_foreign_bundle", |tx| {
            let deleted = tx
                .execute(sql("DELETE FROM foreign_bundles WHERE id = $1").bind(id.to_string()))
                .await?;
            Ok(End::Commit(deleted > 0))
        })
    }
}
