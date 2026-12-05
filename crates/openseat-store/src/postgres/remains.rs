//! `remains`: what deletions and moves still have to remove (stage 4,
//! C126).

use super::events::INSERT_EVENTS;
use super::rebuilds::update_space_in;
use super::spaces::delete_cascade_in;
use super::tx::End;
use super::{PgStore, get, parsed, sql, word};
use crate::model::{Millis, RebuildSpaceRow, Remain, RemainKind};
use crate::repo::{RemainsRepo, StoreError, StoreResult};
use openseat_types::event::Event;
use openseat_types::id::SpaceId;
use sqlx::postgres::PgRow;

/// The one statement of `insert_remain` (kind R): the row's key decides.
const INSERT_REMAIN: &str = "INSERT INTO remains (space_id, space_name, backend, kind, item,
        since, tries, tried_at, last_error)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
     ON CONFLICT DO NOTHING";

fn remain_from(row: &PgRow) -> StoreResult<Remain> {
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
    sql(INSERT_REMAIN)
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

impl RemainsRepo for PgStore {
    async fn delete_space_leaving(
        &self,
        id: SpaceId,
        revision: i64,
        remains: &[Remain],
        event: &Event,
    ) -> StoreResult<bool> {
        let key = id.to_string();
        let ids = vec![event.id.to_string()];
        let created = vec![event.created_at];
        let spaces = vec![event.space_id.map(|s| s.to_string())];
        let actors = vec![event.actor_id.map(|a| a.to_string())];
        let kinds = vec![event.kind.clone()];
        let reasons = vec![event.reason.map(|r| r.as_str().to_owned())];
        let details = vec![event.detail.to_string()];
        let addrs = vec![event.source_addr.map(|a| a.to_string())];
        with_retry!(self, "delete_space_leaving", |tx| {
            if !delete_cascade_in(tx, &key, revision).await? {
                return Ok(End::Rollback(false));
            }
            tx.execute(
                sql(INSERT_EVENTS)
                    .bind(&ids)
                    .bind(&created)
                    .bind(&spaces)
                    .bind(&actors)
                    .bind(&kinds)
                    .bind(&reasons)
                    .bind(&details)
                    .bind(&addrs),
            )
            .await?;
            for remain in remains {
                tx.execute(insert(remain)).await?;
            }
            Ok(End::Commit(true))
        })
    }

    async fn insert_remain(&self, remain: &Remain) -> StoreResult<bool> {
        with_retry!(self, "insert_remain", |tx| {
            let stored = tx.execute(insert(remain)).await? > 0;
            Ok(End::Commit(stored))
        })
    }

    async fn list_remains(&self, limit: u32) -> StoreResult<Vec<Remain>> {
        // The oldest try first; rows never tried before all others.
        self.fetch_list(
            sql("SELECT * FROM remains
                 ORDER BY tried_at IS NOT NULL, tried_at, since, space_id, backend, kind, item
                 LIMIT $1")
            .bind(i64::from(limit)),
            remain_from,
        )
        .await
    }

    async fn remains_of(&self, space: SpaceId) -> StoreResult<Vec<Remain>> {
        self.fetch_list(
            sql("SELECT * FROM remains WHERE space_id = $1
                 ORDER BY tried_at IS NOT NULL, tried_at, since, space_id, backend, kind, item")
            .bind(space.to_string()),
            remain_from,
        )
        .await
    }

    async fn note_remain_try(&self, remain: &Remain, at: Millis, error: &str) -> StoreResult<()> {
        let (space, backend, kind, item) = named(remain);
        with_retry!(self, "note_remain_try", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE remains SET tries = tries + 1, tried_at = $1, last_error = $2
                         WHERE space_id = $3 AND backend = $4 AND kind = $5 AND item = $6",
                    )
                    .bind(at)
                    .bind(error)
                    .bind(&space)
                    .bind(&backend)
                    .bind(kind)
                    .bind(&item),
                )
                .await?;
            if changed == 0 {
                return Err(StoreError::NotFound.into());
            }
            Ok(End::Commit(()))
        })
    }

    async fn delete_remain(&self, remain: &Remain) -> StoreResult<bool> {
        let (space, backend, kind, item) = named(remain);
        with_retry!(self, "delete_remain", |tx| {
            let deleted = tx
                .execute(
                    sql("DELETE FROM remains
                         WHERE space_id = $1 AND backend = $2 AND kind = $3 AND item = $4")
                    .bind(&space)
                    .bind(&backend)
                    .bind(kind)
                    .bind(&item),
                )
                .await?;
            Ok(End::Commit(deleted > 0))
        })
    }

    async fn update_rebuild_space_towards(
        &self,
        row: &RebuildSpaceRow,
        now: Millis,
        backend: &str,
    ) -> StoreResult<()> {
        let space = row.space_id.to_string();
        with_retry!(self, "update_rebuild_space_towards", |tx| {
            update_space_in(tx, row, now).await?;
            tx.execute(
                sql("DELETE FROM remains
                     WHERE space_id = $1 AND backend = $2 AND kind = 'data'")
                .bind(&space)
                .bind(backend),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }
}
