//! `remains`: what deletions and moves still have to remove (stage 4,
//! C126).

use super::events::INSERT_EVENTS;
use super::rebuilds::update_space_in;
use super::spaces::delete_cascade_in;
use super::tx::{End, Tx, TxResult};
use super::{PgStore, get, parsed, sql, word};
use crate::model::{Millis, RebuildSpaceRow, Remain, RemainKind, RemainLogs};
use crate::repo::{RemainsRepo, StoreError, StoreResult};
use openseat_types::event::Event;
use openseat_types::id::SpaceId;
use sqlx::postgres::PgRow;

/// The one statement of `insert_remain` (kind R): the row's key decides.
const INSERT_REMAIN: &str = "INSERT INTO remains (space_id, space_name, backend, kind, item,
        since, tries, tried_at, last_error, logs)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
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
        logs: RemainLogs::from_text(&get::<String, _>(row, "logs")?),
    })
}

fn id_from(row: &PgRow) -> StoreResult<String> {
    get(row, "id")
}

/// The rows of remains a deletion makes from the rows it deletes, in its
/// transaction, before they go (C131(1), (9)): the Hub's own files of the
/// space with the ids of its deployments' and runs' logs, and each private
/// environment of the space on its backend. A row that is stored already
/// is kept.
pub(crate) async fn remains_of_cascade(
    tx: &mut Tx<'_>,
    id: &str,
    leaving: Leaving,
) -> TxResult<()> {
    let since = leaving.since;
    let deployments = tx
        .all(
            sql("SELECT id FROM deployments WHERE space_id = $1 ORDER BY id").bind(id),
            id_from,
        )
        .await?;
    let runs = tx
        .all(
            sql("SELECT id FROM runs WHERE space_id = $1 ORDER BY id").bind(id),
            id_from,
        )
        .await?;
    let logs = RemainLogs {
        deployments: deployments.iter().filter_map(|d| d.parse().ok()).collect(),
        runs: runs.iter().filter_map(|r| r.parse().ok()).collect(),
    };
    tx.execute(
        sql(
            "INSERT INTO remains (space_id, space_name, backend, kind, item, since, tries,
                tried_at, last_error, logs)
             SELECT id, name, '', 'files', '', $1, 0, NULL, NULL, $2 FROM spaces WHERE id = $3
             ON CONFLICT DO NOTHING",
        )
        .bind(since)
        .bind(logs.to_text())
        .bind(id),
    )
    .await?;
    tx.execute(
        sql(
            "INSERT INTO remains (space_id, space_name, backend, kind, item, since, tries,
                tried_at, last_error, logs)
             SELECT e.private_space_id, s.name, COALESCE(e.backend, ''), 'environment', e.key,
                $1, 0, NULL, NULL, ''
             FROM environments e JOIN spaces s ON s.id = e.private_space_id
             WHERE e.private_space_id = $2
             ON CONFLICT DO NOTHING",
        )
        .bind(since)
        .bind(id),
    )
    .await?;
    // A space that holds an id has at least one row of its data, so that
    // its id is released only after what it owns is gone (C132(1)): on the
    // backend recorded for it, or, with none recorded, a row that names no
    // backend, which a pass ends at once.
    if leaving.data_given {
        return Ok(());
    }
    // The space's id first, as the deletion of a row of its data takes it
    // (C58(6)): a deletion of the space's last earlier row of data under
    // way is waited for, and this insert then sees that it is gone, so
    // that the id is never left being released with no row of its data.
    if !tx.unguarded() {
        tx.execute(sql(LOCK_UID_OF_REMAINS).bind(id)).await?;
    }
    tx.execute(
        sql(
            "INSERT INTO remains (space_id, space_name, backend, kind, item, since, tries,
                tried_at, last_error, logs)
             SELECT s.id, s.name, COALESCE(s.backend, ''), 'data', '', $1, 0, NULL, NULL, ''
             FROM spaces s
             WHERE s.id = $2
               AND EXISTS (SELECT 1 FROM container_uids WHERE space_id = $2)
               AND NOT EXISTS (SELECT 1 FROM remains WHERE space_id = $2 AND kind = 'data')
             ON CONFLICT DO NOTHING",
        )
        .bind(since)
        .bind(id),
    )
    .await?;
    Ok(())
}

/// What a deletion that leaves rows of remains tells the cascade.
#[derive(Clone, Copy)]
pub(crate) struct Leaving {
    /// The time of the rows.
    pub since: Millis,
    /// Whether the caller writes a row of the space's data itself.
    pub data_given: bool,
}

/// The guard of a deletion of a row of remains (C132(1)): the space's
/// container-side id, locked first, so that two deletions of its last
/// rows of data at once are one after the other, and the second sees
/// what the first deleted.
pub(crate) const LOCK_UID_OF_REMAINS: &str =
    "SELECT space_id FROM container_uids WHERE space_id = $1 FOR UPDATE";

/// The release of a space's container-side id, in the step that deletes a
/// row of its data: only when the space is gone, the id is being released,
/// and no row of its data is left.
const RELEASE: &str = "DELETE FROM container_uids
     WHERE space_id = $1 AND state = 'releasing'
       AND NOT EXISTS (SELECT 1 FROM spaces WHERE id = $1)
       AND NOT EXISTS (SELECT 1 FROM remains WHERE space_id = $1 AND kind = 'data')";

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
        .bind(remain.logs.to_text())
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
        let leaving = Leaving {
            since: event.created_at,
            data_given: remains.iter().any(|r| r.kind == RemainKind::Data),
        };
        let ids = vec![event.id.to_string()];
        let created = vec![event.created_at];
        let spaces = vec![event.space_id.map(|s| s.to_string())];
        let actors = vec![event.actor_id.map(|a| a.to_string())];
        let kinds = vec![event.kind.clone()];
        let reasons = vec![event.reason.map(|r| r.as_str().to_owned())];
        let details = vec![event.detail.to_string()];
        let addrs = vec![event.source_addr.map(|a| a.to_string())];
        with_retry!(self, "delete_space_leaving", |tx| {
            if !delete_cascade_in(tx, &key, revision, Some(leaving)).await? {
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
        let data = remain.kind == RemainKind::Data;
        with_retry!(self, "delete_remain", |tx| {
            // Kind O: the space's id, which the release decides on, first.
            tx.guard_row(sql(LOCK_UID_OF_REMAINS).bind(&space)).await?;
            let deleted = tx
                .execute(
                    sql("DELETE FROM remains
                         WHERE space_id = $1 AND backend = $2 AND kind = $3 AND item = $4")
                    .bind(&space)
                    .bind(&backend)
                    .bind(kind)
                    .bind(&item),
                )
                .await?
                > 0;
            if deleted && data {
                tx.execute(sql(RELEASE).bind(&space)).await?;
            }
            Ok(End::Commit(deleted))
        })
    }

    async fn update_rebuild_space_remains(
        &self,
        row: &RebuildSpaceRow,
        now: Millis,
        written: &[Remain],
        ended: &[Remain],
    ) -> StoreResult<()> {
        let ended: Vec<_> = ended.iter().map(named).collect();
        with_retry!(self, "update_rebuild_space_remains", |tx| {
            update_space_in(tx, row, now).await?;
            for remain in written {
                tx.execute(insert(remain)).await?;
            }
            for (space, backend, kind, item) in &ended {
                tx.execute(
                    sql("DELETE FROM remains
                         WHERE space_id = $1 AND backend = $2 AND kind = $3 AND item = $4")
                    .bind(space)
                    .bind(backend)
                    .bind(*kind)
                    .bind(item),
                )
                .await?;
            }
            Ok(End::Commit(()))
        })
    }
}
