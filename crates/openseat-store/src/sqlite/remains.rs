//! `remains`: what deletions and moves still have to remove (stage 4,
//! C126).

use super::rebuilds::update_space_in;
use super::spaces::delete_cascade_in;
use super::{SqliteStore, execute, fetch_list, get, map_error, parsed, word};
use crate::model::{Millis, RebuildSpaceRow, Remain, RemainKind};
use crate::repo::{RemainsRepo, StoreError, StoreResult};
use openseat_types::event::Event;
use openseat_types::id::SpaceId;
use sqlx::sqlite::SqliteRow;

fn remain_from(row: &SqliteRow) -> StoreResult<Remain> {
    let backend: String = get(row, "backend")?;
    let item: String = get(row, "item")?;
    Ok(Remain {
        space_id: parsed(row, "space_id")?,
        space_name: get(row, "space_name")?,
        backend: (!backend.is_empty()).then_some(backend),
        kind: word(row, "kind", RemainKind::parse)?,
        key: (!item.is_empty()).then_some(item),
        since: get(row, "since")?,
        tries: get(row, "tries")?,
        tried_at: get(row, "tried_at")?,
        last_error: get(row, "last_error")?,
    })
}

/// The four columns that name a row, as stored.
fn named(remain: &Remain) -> (String, String, &'static str, String) {
    (
        remain.space_id.to_string(),
        remain.backend.clone().unwrap_or_default(),
        remain.kind.as_str(),
        remain.key.clone().unwrap_or_default(),
    )
}

fn insert(remain: &Remain) -> super::Query<'static> {
    let (space, backend, kind, item) = named(remain);
    sqlx::query(
        "INSERT INTO remains (space_id, space_name, backend, kind, item, since, tries, tried_at,
            last_error)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(space)
    .bind(remain.space_name.clone())
    .bind(backend)
    .bind(kind)
    .bind(item)
    .bind(remain.since)
    .bind(remain.tries)
    .bind(remain.tried_at)
    .bind(remain.last_error.clone())
}

impl RemainsRepo for SqliteStore {
    async fn delete_space_leaving(
        &self,
        id: SpaceId,
        revision: i64,
        remains: &[Remain],
        event: &Event,
    ) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !delete_cascade_in(&mut tx, &id.to_string(), revision).await? {
            return Ok(false);
        }
        execute(
            sqlx::query(
                "INSERT INTO events (id, created_at, space_id, actor_id, kind, reason, detail,
                    source_addr)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(event.id.to_string())
            .bind(event.created_at)
            .bind(event.space_id.map(|s| s.to_string()))
            .bind(event.actor_id.map(|a| a.to_string()))
            .bind(event.kind.clone())
            .bind(event.reason.map(|r| r.as_str()))
            .bind(event.detail.to_string())
            .bind(event.source_addr.map(|a| a.to_string())),
            &mut *tx,
        )
        .await?;
        for remain in remains {
            execute(insert(remain), &mut *tx).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn insert_remain(&self, remain: &Remain) -> StoreResult<bool> {
        Ok(execute(insert(remain), &self.writer).await? > 0)
    }

    async fn list_remains(&self, limit: u32) -> StoreResult<Vec<Remain>> {
        fetch_list(
            // The oldest try first; rows never tried before all others.
            sqlx::query(
                "SELECT * FROM remains
                 ORDER BY tried_at IS NOT NULL, tried_at, since, space_id, backend, kind, item
                 LIMIT ?",
            )
            .bind(i64::from(limit)),
            &self.readers,
            remain_from,
        )
        .await
    }

    async fn remains_of(&self, space: SpaceId) -> StoreResult<Vec<Remain>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM remains WHERE space_id = ?
                 ORDER BY tried_at IS NOT NULL, tried_at, since, space_id, backend, kind, item",
            )
            .bind(space.to_string()),
            &self.readers,
            remain_from,
        )
        .await
    }

    async fn note_remain_try(&self, remain: &Remain, at: Millis, error: &str) -> StoreResult<()> {
        let (space, backend, kind, item) = named(remain);
        let changed = execute(
            sqlx::query(
                "UPDATE remains SET tries = tries + 1, tried_at = ?, last_error = ?
                 WHERE space_id = ? AND backend = ? AND kind = ? AND item = ?",
            )
            .bind(at)
            .bind(error.to_owned())
            .bind(space)
            .bind(backend)
            .bind(kind)
            .bind(item),
            &self.writer,
        )
        .await?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    async fn delete_remain(&self, remain: &Remain) -> StoreResult<bool> {
        let (space, backend, kind, item) = named(remain);
        Ok(execute(
            sqlx::query(
                "DELETE FROM remains WHERE space_id = ? AND backend = ? AND kind = ? AND item = ?",
            )
            .bind(space)
            .bind(backend)
            .bind(kind)
            .bind(item),
            &self.writer,
        )
        .await?
            > 0)
    }

    async fn update_rebuild_space_towards(
        &self,
        row: &RebuildSpaceRow,
        now: Millis,
        backend: &str,
    ) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        update_space_in(&mut tx, row, now).await?;
        execute(
            sqlx::query("DELETE FROM remains WHERE space_id = ? AND backend = ? AND kind = 'data'")
                .bind(row.space_id.to_string())
                .bind(backend.to_owned()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)
    }
}
