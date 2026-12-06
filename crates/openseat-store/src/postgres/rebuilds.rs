//! `rebuilds` and `rebuild_spaces` (stage 4).

use super::tx::{End, Tx, TxResult};
use super::{PgStore, get, parsed, parsed_opt, sql, word};
use crate::model::{Millis, RebuildRow, RebuildSpaceRow};
use crate::repo::{RebuildRepo, StoreError, StoreResult};
use openseat_types::api::rebuilds::{RebuildSpaceState, RebuildState};
use openseat_types::id::RebuildId;
use sqlx::postgres::PgRow;

/// The first statement of `insert_rebuild`: the partial unique index
/// `rebuilds_running` decides between two running rebuilds (kind R). The
/// second waits for the first, and then inserts nothing (E-9).
pub(crate) const INSERT_REBUILD: &str = "INSERT INTO rebuilds (id, created_at, updated_at,
        revision, requested_by, state, to_backend, allow_weaker, include_owner_integrations)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
     ON CONFLICT DO NOTHING";

/// A space's row of a rebuild, stored only while the space exists. The
/// space's row is held `FOR KEY SHARE`, so that a delete of the space
/// waits and then finds this row, which it keeps with the space's name.
const INSERT_REBUILD_SPACE: &str = "INSERT INTO rebuild_spaces (rebuild_id, space_id, space_name,
        position, state, phase, deployment_id, reason, held_since, from_backend)
     SELECT $1::text, id, $2::text, $3::bigint, $4::text, $5::text, $6::text, $7::text,
        $9::bigint, $10::text
     FROM spaces WHERE id = $8
     FOR KEY SHARE";

const REBUILD: &str = "SELECT * FROM rebuilds WHERE id = $1";
const SPACES_OF: &str = "SELECT * FROM rebuild_spaces WHERE rebuild_id = $1 ORDER BY position";

fn rebuild_from(row: &PgRow) -> StoreResult<RebuildRow> {
    Ok(RebuildRow {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        requested_by: parsed_opt(row, "requested_by")?,
        state: word(row, "state", RebuildState::parse)?,
        to_backend: get(row, "to_backend")?,
        allow_weaker: get(row, "allow_weaker")?,
        include_owner_integrations: get(row, "include_owner_integrations")?,
    })
}

fn rebuild_space_from(row: &PgRow) -> StoreResult<RebuildSpaceRow> {
    Ok(RebuildSpaceRow {
        rebuild_id: parsed(row, "rebuild_id")?,
        space_id: parsed(row, "space_id")?,
        space_name: parsed(row, "space_name")?,
        position: get(row, "position")?,
        state: word(row, "state", RebuildSpaceState::parse)?,
        phase: get(row, "phase")?,
        deployment_id: parsed_opt(row, "deployment_id")?,
        reason: get(row, "reason")?,
        held_since: get(row, "held_since")?,
        from_backend: get(row, "from_backend")?,
    })
}

type WithSpaces = (RebuildRow, Vec<RebuildSpaceRow>);

/// A rebuild and its spaces, read in the caller's transaction.
async fn with_spaces_in(tx: &mut Tx<'_>, id: &str) -> TxResult<Option<WithSpaces>> {
    let Some(rebuild) = tx
        .optional(sql(REBUILD).bind(id.to_owned()), rebuild_from)
        .await?
    else {
        return Ok(None);
    };
    let spaces = tx
        .all(sql(SPACES_OF).bind(id.to_owned()), rebuild_space_from)
        .await?;
    Ok(Some((rebuild, spaces)))
}

/// Whether the rebuild exists: the error of a write that found it in
/// another state.
async fn conflict_or_missing(tx: &mut Tx<'_>, id: &str) -> TxResult<StoreError> {
    let stored = tx
        .optional(sql(REBUILD).bind(id.to_owned()), rebuild_from)
        .await?;
    Ok(match stored {
        Some(_) => StoreError::Conflict,
        None => StoreError::NotFound,
    })
}

impl PgStore {
    async fn with_spaces(&self, rebuild: Option<RebuildRow>) -> StoreResult<Option<WithSpaces>> {
        let Some(rebuild) = rebuild else {
            return Ok(None);
        };
        let spaces = self
            .fetch_list(
                sql(SPACES_OF).bind(rebuild.id.to_string()),
                rebuild_space_from,
            )
            .await?;
        Ok(Some((rebuild, spaces)))
    }

    async fn rebuild_row(&self, id: &str) -> StoreResult<Option<RebuildRow>> {
        self.fetch_opt(sql(REBUILD).bind(id.to_owned()), rebuild_from)
            .await
    }
}

impl RebuildRepo for PgStore {
    async fn insert_rebuild(
        &self,
        rebuild: &RebuildRow,
        spaces: &[RebuildSpaceRow],
    ) -> StoreResult<bool> {
        let id = rebuild.id.to_string();
        with_retry!(self, "insert_rebuild", |tx| {
            let inserted = tx
                .execute(
                    sql(INSERT_REBUILD)
                        .bind(&id)
                        .bind(rebuild.created_at)
                        .bind(rebuild.updated_at)
                        .bind(rebuild.revision)
                        .bind(rebuild.requested_by.map(|u| u.to_string()))
                        .bind(rebuild.state.as_str())
                        .bind(&rebuild.to_backend)
                        .bind(rebuild.allow_weaker)
                        .bind(rebuild.include_owner_integrations),
                )
                .await?;
            if inserted == 0 {
                // Either this rebuild is stored already, which makes this
                // a repeat, or another one is running.
                return Ok(End::Rollback(match with_spaces_in(tx, &id).await? {
                    Some((row, rows)) if row == *rebuild && rows == spaces => Ok(true),
                    Some(_) => Err(StoreError::Conflict),
                    None => Ok(false),
                }));
            }
            for space in spaces {
                if space.rebuild_id != rebuild.id {
                    return Err(StoreError::Conflict.into());
                }
                let stored = tx
                    .execute(
                        sql(INSERT_REBUILD_SPACE)
                            .bind(&id)
                            .bind(space.space_name.to_string())
                            .bind(space.position)
                            .bind(space.state.as_str())
                            .bind(space.phase.clone())
                            .bind(space.deployment_id.map(|d| d.to_string()))
                            .bind(space.reason.clone())
                            .bind(space.space_id.to_string())
                            .bind(space.held_since)
                            .bind(space.from_backend.clone()),
                    )
                    .await?;
                if stored == 0 {
                    return Err(StoreError::NotFound.into());
                }
            }
            Ok(End::Commit(Ok(true)))
        })?
    }

    async fn rebuild(&self, id: RebuildId) -> StoreResult<Option<WithSpaces>> {
        let row = self.rebuild_row(&id.to_string()).await?;
        self.with_spaces(row).await
    }

    async fn running_rebuild(&self) -> StoreResult<Option<WithSpaces>> {
        let row = self
            .fetch_opt(
                sql("SELECT * FROM rebuilds WHERE state = 'running'"),
                rebuild_from,
            )
            .await?;
        self.with_spaces(row).await
    }

    async fn update_rebuild_space(&self, row: &RebuildSpaceRow, now: Millis) -> StoreResult<()> {
        with_retry!(self, "update_rebuild_space", |tx| {
            update_space_in(tx, row, now).await?;
            Ok(End::Commit(()))
        })
    }

    async fn finish_rebuild(
        &self,
        id: RebuildId,
        state: RebuildState,
        now: Millis,
    ) -> StoreResult<RebuildRow> {
        let id = id.to_string();
        if state == RebuildState::Running {
            return match self.rebuild_row(&id).await? {
                Some(_) => Err(StoreError::Conflict),
                None => Err(StoreError::NotFound),
            };
        }
        with_retry!(self, "finish_rebuild", |tx| {
            let written = tx
                .optional(
                    sql(
                        "UPDATE rebuilds SET state = $1, updated_at = $2, revision = revision + 1
                         WHERE id = $3 AND state = 'running'
                         RETURNING *",
                    )
                    .bind(state.as_str())
                    .bind(now)
                    .bind(&id),
                    rebuild_from,
                )
                .await?;
            match written {
                Some(row) => Ok(End::Commit(row)),
                None => Err(conflict_or_missing(tx, &id).await?.into()),
            }
        })
    }

    async fn end_rebuild(
        &self,
        id: RebuildId,
        state: RebuildState,
        waiting: RebuildSpaceState,
        reason: &str,
        now: Millis,
    ) -> StoreResult<WithSpaces> {
        let key = id.to_string();
        if state == RebuildState::Running
            || !matches!(
                waiting,
                RebuildSpaceState::Skipped | RebuildSpaceState::Failed
            )
        {
            return match self.rebuild_row(&key).await? {
                Some(_) => Err(StoreError::Conflict),
                None => Err(StoreError::NotFound),
            };
        }
        with_retry!(self, "end_rebuild", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE rebuilds SET state = $1, updated_at = $2, revision = revision + 1
                         WHERE id = $3 AND state = 'running'",
                    )
                    .bind(state.as_str())
                    .bind(now)
                    .bind(&key),
                )
                .await?;
            if changed == 0 {
                return Err(conflict_or_missing(tx, &key).await?.into());
            }
            tx.execute(
                sql("UPDATE rebuild_spaces SET state = $1, reason = $2
                     WHERE rebuild_id = $3 AND state = 'waiting'")
                .bind(waiting.as_str())
                .bind(reason)
                .bind(&key),
            )
            .await?;
            match with_spaces_in(tx, &key).await? {
                Some(with) => Ok(End::Commit(with)),
                None => Err(StoreError::NotFound.into()),
            }
        })
    }

    async fn next_rebuild(&self, rebuild: &RebuildRow) -> StoreResult<Option<RebuildRow>> {
        // `id` is `COLLATE "C"`: the same order as on SQLite.
        self.fetch_opt(
            sql("SELECT * FROM rebuilds
                 WHERE created_at > $1 OR (created_at = $1 AND id > $2)
                 ORDER BY created_at, id
                 LIMIT 1")
            .bind(rebuild.created_at)
            .bind(rebuild.id.to_string()),
            rebuild_from,
        )
        .await
    }

    async fn unsettled_rebuilds(&self) -> StoreResult<Vec<WithSpaces>> {
        let rows = self
            .fetch_list(
                sql("SELECT * FROM rebuilds
                     WHERE state <> 'running'
                       AND EXISTS (SELECT 1 FROM rebuild_spaces
                                   WHERE rebuild_spaces.rebuild_id = rebuilds.id
                                     AND rebuild_spaces.state IN ('waiting', 'deploying'))
                     ORDER BY created_at, id"),
                rebuild_from,
            )
            .await?;
        let mut found = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(with) = self.with_spaces(Some(row)).await? {
                found.push(with);
            }
        }
        Ok(found)
    }
}

/// `update_rebuild_space` in the caller's transaction, which an error
/// rolls back. Shared with `update_rebuild_space_towards`.
pub(crate) async fn update_space_in(
    tx: &mut Tx<'_>,
    row: &RebuildSpaceRow,
    now: Millis,
) -> TxResult<()> {
    let rebuild_id = row.rebuild_id.to_string();
    let space_id = row.space_id.to_string();
    let ends = matches!(
        row.state,
        RebuildSpaceState::Succeeded | RebuildSpaceState::Failed | RebuildSpaceState::Skipped
    );
    // A move under way when its rebuild ended goes on: its phases are
    // still stored (C57).
    let goes_on = row.state == RebuildSpaceState::Deploying;
    // The rebuild's row first: it is locked while the space's row
    // is decided, so the rebuild cannot end in between.
    let running = tx
        .execute(
            sql(
                "UPDATE rebuilds SET updated_at = $1, revision = revision + 1
                 WHERE id = $2 AND state = 'running'",
            )
            .bind(now)
            .bind(&rebuild_id),
        )
        .await?
        > 0;
    // A rebuild that is over: only a space that had not ended may
    // take its end, and one that is deploying may stay so.
    let changed = tx
        .execute(
            sql(
                "UPDATE rebuild_spaces SET state = $1, phase = $2, deployment_id = $3,
                    reason = $4, held_since = $10, from_backend = $11
                 WHERE rebuild_id = $5 AND space_id = $6
                   AND ($7 OR ($8 AND state IN ('waiting', 'deploying'))
                        OR ($9 AND state = 'deploying'))",
            )
            .bind(row.state.as_str())
            .bind(row.phase.clone())
            .bind(row.deployment_id.map(|d| d.to_string()))
            .bind(row.reason.clone())
            .bind(&rebuild_id)
            .bind(&space_id)
            .bind(running)
            .bind(ends)
            .bind(goes_on)
            .bind(row.held_since)
            .bind(row.from_backend.clone()),
        )
        .await?
        > 0;
    if !changed {
        let exists = tx
            .one(
                sql("SELECT EXISTS (SELECT 1 FROM rebuild_spaces
                     WHERE rebuild_id = $1 AND space_id = $2) AS present")
                .bind(&rebuild_id)
                .bind(&space_id),
                |r| get::<bool, _>(r, "present"),
            )
            .await?;
        // The transaction is rolled back, and nothing of it is kept.
        return Err(if exists {
            StoreError::Conflict
        } else {
            StoreError::NotFound
        }
        .into());
    }
    if !running {
        tx.execute(
            sql(
                "UPDATE rebuilds SET updated_at = $1, revision = revision + 1
                 WHERE id = $2",
            )
            .bind(now)
            .bind(&rebuild_id),
        )
        .await?;
    }
    Ok(())
}
