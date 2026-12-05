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
        position: get(row, "position")?,
        state: word(row, "state", RebuildSpaceState::parse)?,
        phase: get(row, "phase")?,
        deployment_id: parsed_opt(row, "deployment_id")?,
        reason: get(row, "reason")?,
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
        if rebuild.state == RebuildState::Running {
            let running: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM rebuilds WHERE state = 'running'")
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(map_error)?;
            if running.is_some() {
                return Ok(false);
            }
        }
        execute(
            sqlx::query(
                "INSERT INTO rebuilds (id, created_at, updated_at, revision, requested_by, state,
                    to_backend, allow_weaker, include_owner_integrations)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
        for space in spaces {
            if space.rebuild_id != rebuild.id {
                return Err(StoreError::Conflict);
            }
            execute(insert_space(space), &mut *tx).await?;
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

    async fn update_rebuild_space(&self, row: &RebuildSpaceRow) -> StoreResult<()> {
        let changed = execute(
            sqlx::query(
                "UPDATE rebuild_spaces SET state = ?, phase = ?, deployment_id = ?, reason = ?
                 WHERE rebuild_id = ? AND space_id = ?",
            )
            .bind(row.state.as_str())
            .bind(row.phase.clone())
            .bind(row.deployment_id.map(|d| d.to_string()))
            .bind(row.reason.clone())
            .bind(row.rebuild_id.to_string())
            .bind(row.space_id.to_string()),
            &self.writer,
        )
        .await?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    async fn finish_rebuild(
        &self,
        id: RebuildId,
        state: RebuildState,
        now: Millis,
    ) -> StoreResult<RebuildRow> {
        let id = id.to_string();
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
}

fn insert_space(space: &RebuildSpaceRow) -> super::Query<'static> {
    sqlx::query(
        "INSERT INTO rebuild_spaces (rebuild_id, space_id, position, state, phase,
            deployment_id, reason)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(space.rebuild_id.to_string())
    .bind(space.space_id.to_string())
    .bind(space.position)
    .bind(space.state.as_str())
    .bind(space.phase.clone())
    .bind(space.deployment_id.map(|d| d.to_string()))
    .bind(space.reason.clone())
}
