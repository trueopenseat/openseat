//! `environments`.

use super::{
    SqliteStore, execute, fetch_list, fetch_opt, get, parsed, parsed_opt, repeated_insert,
    unmatched, word,
};
use crate::model::{Environment, EnvironmentKind, EnvironmentState, Millis};
use crate::repo::{EnvironmentRepo, StoreError, StoreResult};
use openseat_types::id::EnvironmentId;
use sqlx::sqlite::SqliteRow;

fn environment_from(row: &SqliteRow) -> StoreResult<Environment> {
    Ok(Environment {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        key: get(row, "key")?,
        kind: word(row, "kind", EnvironmentKind::parse)?,
        private_space_id: parsed_opt(row, "private_space_id")?,
        state: word(row, "state", EnvironmentState::parse)?,
        size: get(row, "size")?,
        last_used_at: get(row, "last_used_at")?,
        backend: get(row, "backend")?,
        image_id: get(row, "image_id")?,
    })
}

impl SqliteStore {
    async fn environment_on(
        &self,
        pool: &sqlx::SqlitePool,
        id: EnvironmentId,
    ) -> StoreResult<Option<Environment>> {
        fetch_opt(
            sqlx::query("SELECT * FROM environments WHERE id = ?").bind(id.to_string()),
            pool,
            environment_from,
        )
        .await
    }
}

impl EnvironmentRepo for SqliteStore {
    async fn insert_environment(&self, environment: &Environment) -> StoreResult<()> {
        let changed = execute(
            sqlx::query(
                "INSERT INTO environments (id, created_at, updated_at, revision, key, kind,
                    private_space_id, state, size, last_used_at, backend, image_id)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(environment.id.to_string())
            .bind(environment.created_at)
            .bind(environment.updated_at)
            .bind(environment.revision)
            .bind(&environment.key)
            .bind(environment.kind.as_str())
            .bind(environment.private_space_id.map(|s| s.to_string()))
            .bind(environment.state.as_str())
            .bind(environment.size)
            .bind(environment.last_used_at)
            .bind(&environment.backend)
            .bind(&environment.image_id),
            &self.writer,
        )
        .await?;
        if changed == 0 {
            return repeated_insert(
                self.environment_on(&self.writer, environment.id).await?,
                environment,
            );
        }
        Ok(())
    }

    async fn environment(&self, id: EnvironmentId) -> StoreResult<Option<Environment>> {
        self.environment_on(&self.readers, id).await
    }

    async fn environment_by_key(&self, key: &str) -> StoreResult<Option<Environment>> {
        fetch_opt(
            sqlx::query("SELECT * FROM environments WHERE key = ?").bind(key),
            &self.readers,
            environment_from,
        )
        .await
    }

    async fn list_environments_in_state(
        &self,
        state: EnvironmentState,
    ) -> StoreResult<Vec<Environment>> {
        fetch_list(
            sqlx::query("SELECT * FROM environments WHERE state = ? ORDER BY id")
                .bind(state.as_str()),
            &self.readers,
            environment_from,
        )
        .await
    }

    async fn list_environments_unused_since(
        &self,
        cutoff: Millis,
    ) -> StoreResult<Vec<Environment>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM environments
                 WHERE last_used_at < ?
                   AND NOT EXISTS
                       (SELECT 1 FROM versions WHERE versions.environment_id = environments.id)
                 ORDER BY last_used_at, id",
            )
            .bind(cutoff),
            &self.readers,
            environment_from,
        )
        .await
    }

    async fn set_environment_state(
        &self,
        id: EnvironmentId,
        revision: i64,
        state: EnvironmentState,
        size: Option<i64>,
        now: Millis,
    ) -> StoreResult<Environment> {
        let stored = fetch_opt(
            sqlx::query(
                "UPDATE environments SET updated_at = ?, revision = revision + 1, state = ?,
                    size = ?
                 WHERE id = ? AND revision = ?
                 RETURNING *",
            )
            .bind(now)
            .bind(state.as_str())
            .bind(size)
            .bind(id.to_string())
            .bind(revision),
            &self.writer,
            environment_from,
        )
        .await?;
        match stored {
            Some(stored) => Ok(stored),
            None => Err(unmatched(self.environment_on(&self.writer, id).await?)),
        }
    }

    async fn touch_environment(&self, id: EnvironmentId, now: Millis) -> StoreResult<()> {
        execute(
            sqlx::query("UPDATE environments SET last_used_at = MAX(last_used_at, ?) WHERE id = ?")
                .bind(now)
                .bind(id.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn delete_environment(&self, id: EnvironmentId, revision: i64) -> StoreResult<()> {
        let changed = execute(
            sqlx::query("DELETE FROM environments WHERE id = ? AND revision = ?")
                .bind(id.to_string())
                .bind(revision),
            &self.writer,
        )
        .await?;
        if changed == 0 && self.environment_on(&self.writer, id).await?.is_some() {
            return Err(StoreError::Conflict);
        }
        Ok(())
    }
}
