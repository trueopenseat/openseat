//! `rebuilds` and `rebuild_spaces` (stage 4).

use super::{
    SqliteStore, corrupt, execute, fetch_list, fetch_opt, get, map_error, parsed, parsed_opt, word,
};
use crate::model::{Millis, RebuildRow, RebuildSpaceRow};
use crate::repo::{RebuildRepo, StoreError, StoreResult};
use openseat_types::api::rebuilds::{RebuildSpaceState, RebuildState};
use openseat_types::id::RebuildId;
use sqlx::sqlite::SqliteRow;

fn rebuild_from(row: &SqliteRow) -> StoreResult<RebuildRow> {
    let truth = |column: &str| -> StoreResult<bool> {
        match get::<i64>(row, column)? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(corrupt(column, &other.to_string())),
        }
    };
    Ok(RebuildRow {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        requested_by: parsed_opt(row, "requested_by")?,
        state: word(row, "state", RebuildState::parse)?,
        to_backend: get(row, "to_backend")?,
        allow_weaker: truth("allow_weaker")?,
        include_owner_integrations: truth("include_owner_integrations")?,
    })
}

fn rebuild_space_from(row: &SqliteRow) -> StoreResult<RebuildSpaceRow> {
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

impl SqliteStore {
    async fn rebuild_on<'c, E>(&self, id: &str, on: E) -> StoreResult<Option<RebuildRow>>
    where
        E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
    {
        fetch_opt(
            sqlx::query("SELECT * FROM rebuilds WHERE id = ?").bind(id.to_owned()),
            on,
            rebuild_from,
        )
        .await
    }

    async fn with_spaces(&self, rebuild: Option<RebuildRow>) -> StoreResult<Option<WithSpaces>> {
        let Some(rebuild) = rebuild else {
            return Ok(None);
        };
        let spaces = fetch_list(
            sqlx::query("SELECT * FROM rebuild_spaces WHERE rebuild_id = ? ORDER BY position")
                .bind(rebuild.id.to_string()),
            &self.readers,
            rebuild_space_from,
        )
        .await?;
        Ok(Some((rebuild, spaces)))
    }
}

impl RebuildRepo for SqliteStore {
    async fn insert_rebuild(
        &self,
        rebuild: &RebuildRow,
        spaces: &[RebuildSpaceRow],
    ) -> StoreResult<bool> {
        let id = rebuild.id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if let Some(stored) = self.rebuild_on(&id, &mut *tx).await? {
            drop(tx);
            let stored = self.with_spaces(Some(stored)).await?;
            return match stored {
                Some((row, rows)) if row == *rebuild && rows == spaces => Ok(true),
                _ => Err(StoreError::Conflict),
            };
        }
        // The partial unique index decides between two running rebuilds:
        // the insert that comes second stores nothing, and the answer is
        // `false`. Any other store does the same with its own index.
        let inserted = execute(
            sqlx::query(
                "INSERT INTO rebuilds (id, created_at, updated_at, revision, requested_by, state,
                    to_backend, allow_weaker, include_owner_integrations)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT DO NOTHING",
            )
            .bind(id.clone())
            .bind(rebuild.created_at)
            .bind(rebuild.updated_at)
            .bind(rebuild.revision)
            .bind(rebuild.requested_by.map(|u| u.to_string()))
            .bind(rebuild.state.as_str())
            .bind(rebuild.to_backend.clone())
            .bind(i64::from(rebuild.allow_weaker))
            .bind(i64::from(rebuild.include_owner_integrations)),
            &mut *tx,
        )
        .await?;
        if inserted == 0 {
            // The id was read above in this transaction, so it is the
            // running rebuild that is there.
            return Ok(false);
        }
        for space in spaces {
            if space.rebuild_id != rebuild.id {
                return Err(StoreError::Conflict);
            }
            if execute(insert_space(space), &mut *tx).await? == 0 {
                return Err(StoreError::NotFound);
            }
        }
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn rebuild(&self, id: RebuildId) -> StoreResult<Option<WithSpaces>> {
        let row = self.rebuild_on(&id.to_string(), &self.readers).await?;
        self.with_spaces(row).await
    }

    async fn running_rebuild(&self) -> StoreResult<Option<WithSpaces>> {
        let row = fetch_opt(
            sqlx::query("SELECT * FROM rebuilds WHERE state = 'running'"),
            &self.readers,
            rebuild_from,
        )
        .await?;
        self.with_spaces(row).await
    }

    async fn update_rebuild_space(&self, row: &RebuildSpaceRow, now: Millis) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        update_space_in(&mut tx, row, now).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn finish_rebuild(
        &self,
        id: RebuildId,
        state: RebuildState,
        now: Millis,
    ) -> StoreResult<RebuildRow> {
        let id = id.to_string();
        if state == RebuildState::Running {
            return match self.rebuild_on(&id, &self.readers).await? {
                Some(_) => Err(StoreError::Conflict),
                None => Err(StoreError::NotFound),
            };
        }
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE rebuilds SET state = ?, updated_at = ?, revision = revision + 1
                 WHERE id = ? AND state = 'running'",
            )
            .bind(state.as_str())
            .bind(now)
            .bind(id.clone()),
            &mut *tx,
        )
        .await?;
        let stored = self.rebuild_on(&id, &mut *tx).await?;
        match (changed, stored) {
            (_, None) => Err(StoreError::NotFound),
            (0, Some(_)) => Err(StoreError::Conflict),
            (_, Some(row)) => {
                tx.commit().await.map_err(map_error)?;
                Ok(row)
            }
        }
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
            return match self.rebuild_on(&key, &self.readers).await? {
                Some(_) => Err(StoreError::Conflict),
                None => Err(StoreError::NotFound),
            };
        }
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE rebuilds SET state = ?, updated_at = ?, revision = revision + 1
                 WHERE id = ? AND state = 'running'",
            )
            .bind(state.as_str())
            .bind(now)
            .bind(key.clone()),
            &mut *tx,
        )
        .await?;
        if changed == 0 {
            return match self.rebuild_on(&key, &mut *tx).await? {
                Some(_) => Err(StoreError::Conflict),
                None => Err(StoreError::NotFound),
            };
        }
        execute(
            sqlx::query(
                "UPDATE rebuild_spaces SET state = ?, reason = ?
                 WHERE rebuild_id = ? AND state = 'waiting'",
            )
            .bind(waiting.as_str())
            .bind(reason.to_owned())
            .bind(key.clone()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        let row = self.rebuild_on(&key, &self.readers).await?;
        self.with_spaces(row).await?.ok_or(StoreError::NotFound)
    }

    async fn unsettled_rebuilds(&self) -> StoreResult<Vec<WithSpaces>> {
        let rows = fetch_list(
            sqlx::query(
                "SELECT * FROM rebuilds
                 WHERE state <> 'running'
                   AND EXISTS (SELECT 1 FROM rebuild_spaces
                               WHERE rebuild_spaces.rebuild_id = rebuilds.id
                                 AND rebuild_spaces.state IN ('waiting', 'deploying'))
                 ORDER BY created_at, id",
            ),
            &self.readers,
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

    async fn next_rebuild(&self, rebuild: &RebuildRow) -> StoreResult<Option<RebuildRow>> {
        fetch_opt(
            sqlx::query(
                "SELECT * FROM rebuilds
                 WHERE created_at > ? OR (created_at = ? AND id > ?)
                 ORDER BY created_at, id LIMIT 1",
            )
            .bind(rebuild.created_at)
            .bind(rebuild.created_at)
            .bind(rebuild.id.to_string()),
            &self.readers,
            rebuild_from,
        )
        .await
    }
}

fn insert_space(space: &RebuildSpaceRow) -> super::Query<'static> {
    sqlx::query(
        "INSERT INTO rebuild_spaces (rebuild_id, space_id, space_name, position, state, phase,
            deployment_id, reason, held_since, from_backend)
         SELECT ?, id, ?, ?, ?, ?, ?, ?, ?, ? FROM spaces WHERE id = ?",
    )
    .bind(space.rebuild_id.to_string())
    .bind(space.space_name.to_string())
    .bind(space.position)
    .bind(space.state.as_str())
    .bind(space.phase.clone())
    .bind(space.deployment_id.map(|d| d.to_string()))
    .bind(space.reason.clone())
    .bind(space.held_since)
    .bind(space.from_backend.clone())
    .bind(space.space_id.to_string())
}

/// [`RebuildRepo::update_rebuild_space`] in the caller's transaction,
/// which an error leaves to be dropped.
pub(crate) async fn update_space_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    row: &RebuildSpaceRow,
    now: Millis,
) -> StoreResult<()> {
    let rebuild_id = row.rebuild_id.to_string();
    let space_id = row.space_id.to_string();
    let ends = matches!(
        row.state,
        RebuildSpaceState::Succeeded | RebuildSpaceState::Failed | RebuildSpaceState::Skipped
    );
    // A move under way when its rebuild ended goes on: its phases are
    // still stored (C57).
    let goes_on = row.state == RebuildSpaceState::Deploying;
    let running = execute(
        sqlx::query(
            "UPDATE rebuilds SET updated_at = ?, revision = revision + 1
             WHERE id = ? AND state = 'running'",
        )
        .bind(now)
        .bind(rebuild_id.clone()),
        &mut **tx,
    )
    .await?
        > 0;
    // A rebuild that is over: only a space that had not ended may
    // take its end, and one that is deploying may stay so.
    let changed = execute(
        sqlx::query(
            "UPDATE rebuild_spaces SET state = ?, phase = ?, deployment_id = ?, reason = ?,
                held_since = ?, from_backend = ?
             WHERE rebuild_id = ? AND space_id = ?
               AND (? OR (? AND state IN ('waiting', 'deploying'))
                    OR (? AND state = 'deploying'))",
        )
        .bind(row.state.as_str())
        .bind(row.phase.clone())
        .bind(row.deployment_id.map(|d| d.to_string()))
        .bind(row.reason.clone())
        .bind(row.held_since)
        .bind(row.from_backend.clone())
        .bind(rebuild_id.clone())
        .bind(space_id.clone())
        .bind(running)
        .bind(ends)
        .bind(goes_on),
        &mut **tx,
    )
    .await?
        > 0;
    if !changed {
        let exists = execute(
            sqlx::query(
                "UPDATE rebuild_spaces SET state = state
                 WHERE rebuild_id = ? AND space_id = ?",
            )
            .bind(rebuild_id)
            .bind(space_id),
            &mut **tx,
        )
        .await?
            > 0;
        // The transaction is dropped, and nothing of it is kept.
        return Err(if exists {
            StoreError::Conflict
        } else {
            StoreError::NotFound
        });
    }
    if !running {
        execute(
            sqlx::query("UPDATE rebuilds SET updated_at = ?, revision = revision + 1 WHERE id = ?")
                .bind(now)
                .bind(rebuild_id),
            &mut **tx,
        )
        .await?;
    }
    Ok(())
}
