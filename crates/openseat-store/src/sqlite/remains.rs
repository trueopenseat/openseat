//! `remains`: what deletions and moves still have to remove (stage 4,
//! C126).

use super::rebuilds::update_space_in;
use super::spaces::delete_cascade_in;
use super::{SqliteStore, execute, fetch_list, get, map_error, parsed, word};
use crate::model::{Millis, RebuildSpaceRow, Remain, RemainKind, RemainLogs};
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
        logs: RemainLogs::from_text(&get::<String>(row, "logs")?),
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
            last_error, logs)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
    .bind(remain.logs.to_text())
}

/// The rows of remains a deletion makes from the rows it deletes, in its
/// transaction, before they go (C131(1), (9)): the Hub's own files of the
/// space with the ids of its deployments' and runs' logs, and each private
/// environment of the space on its backend. A row that is stored already
/// is kept.
/// The release of a space's container-side id (C132(1)), in the step that
/// deletes a row of its data: only when the space is gone, the id is being
/// released, and no row of its data is left.
const RELEASE: &str = "DELETE FROM container_uids
     WHERE space_id = ?1 AND state = 'releasing'
       AND NOT EXISTS (SELECT 1 FROM spaces WHERE id = ?1)
       AND NOT EXISTS (SELECT 1 FROM remains WHERE space_id = ?1 AND kind = 'data')";

/// What a deletion that leaves rows of remains tells the cascade.
#[derive(Clone, Copy)]
pub(crate) struct Leaving {
    /// The time of the rows.
    pub since: Millis,
    /// Whether the caller writes a row of the space's data itself.
    pub data_given: bool,
}

pub(crate) async fn remains_of_cascade(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
    leaving: Leaving,
) -> StoreResult<()> {
    let since = leaving.since;
    let ids = |table: &'static str| {
        sqlx::query_scalar::<_, String>(match table {
            "deployments" => "SELECT id FROM deployments WHERE space_id = ? ORDER BY id",
            _ => "SELECT id FROM runs WHERE space_id = ? ORDER BY id",
        })
        .bind(id.to_owned())
    };
    let deployments = ids("deployments")
        .fetch_all(&mut **tx)
        .await
        .map_err(map_error)?;
    let runs = ids("runs").fetch_all(&mut **tx).await.map_err(map_error)?;
    let logs = RemainLogs {
        deployments: deployments.iter().filter_map(|d| d.parse().ok()).collect(),
        runs: runs.iter().filter_map(|r| r.parse().ok()).collect(),
    };
    execute(
        sqlx::query(
            "INSERT INTO remains (space_id, space_name, backend, kind, item, since, tries,
                tried_at, last_error, logs)
             SELECT id, name, '', 'files', '', ?, 0, NULL, NULL, ? FROM spaces WHERE id = ?
             ON CONFLICT DO NOTHING",
        )
        .bind(since)
        .bind(logs.to_text())
        .bind(id.to_owned()),
        &mut **tx,
    )
    .await?;
    execute(
        sqlx::query(
            "INSERT INTO remains (space_id, space_name, backend, kind, item, since, tries,
                tried_at, last_error, logs)
             SELECT e.private_space_id, s.name, COALESCE(e.backend, ''), 'environment', e.key,
                ?, 0, NULL, NULL, ''
             FROM environments e JOIN spaces s ON s.id = e.private_space_id
             WHERE e.private_space_id = ?
             ON CONFLICT DO NOTHING",
        )
        .bind(since)
        .bind(id.to_owned()),
        &mut **tx,
    )
    .await?;
    // A space that holds an id has at least one row of its data, so that
    // its id is released only after what it owns is gone (C132(1)): on the
    // backend recorded for it, or, with none recorded, a row that names no
    // backend, which a pass ends at once.
    if leaving.data_given {
        return Ok(());
    }
    execute(
        sqlx::query(
            "INSERT INTO remains (space_id, space_name, backend, kind, item, since, tries,
                tried_at, last_error, logs)
             SELECT s.id, s.name, COALESCE(s.backend, ''), 'data', '', ?1, 0, NULL, NULL, ''
             FROM spaces s
             WHERE s.id = ?2
               AND EXISTS (SELECT 1 FROM container_uids WHERE space_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM remains WHERE space_id = ?2 AND kind = 'data')
             ON CONFLICT DO NOTHING",
        )
        .bind(since)
        .bind(id.to_owned()),
        &mut **tx,
    )
    .await?;
    Ok(())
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
        let leaving = Leaving {
            since: event.created_at,
            data_given: remains.iter().any(|r| r.kind == RemainKind::Data),
        };
        if !delete_cascade_in(&mut tx, &id.to_string(), revision, Some(leaving)).await? {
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
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let deleted = execute(
            sqlx::query(
                "DELETE FROM remains WHERE space_id = ? AND backend = ? AND kind = ? AND item = ?",
            )
            .bind(space.clone())
            .bind(backend)
            .bind(kind)
            .bind(item),
            &mut *tx,
        )
        .await?
            > 0;
        if deleted && remain.kind == RemainKind::Data {
            execute(sqlx::query(RELEASE).bind(space), &mut *tx).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(deleted)
    }

    async fn update_rebuild_space_remains(
        &self,
        row: &RebuildSpaceRow,
        now: Millis,
        written: &[Remain],
        ended: &[Remain],
    ) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        update_space_in(&mut tx, row, now).await?;
        for remain in written {
            execute(insert(remain), &mut *tx).await?;
        }
        for remain in ended {
            let (space, backend, kind, item) = named(remain);
            execute(
                sqlx::query(
                    "DELETE FROM remains
                     WHERE space_id = ? AND backend = ? AND kind = ? AND item = ?",
                )
                .bind(space)
                .bind(backend)
                .bind(kind)
                .bind(item),
                &mut *tx,
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)
    }
}
