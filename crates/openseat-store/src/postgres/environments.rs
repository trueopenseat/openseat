//! `environments`.

use super::tx::{End, Tx, TxResult};
use super::{PgStore, get, parsed, parsed_opt, repeated_insert, sql, unmatched, word};
use crate::model::{Environment, EnvironmentKind, EnvironmentState, Millis};
use crate::repo::{EnvironmentRepo, StoreError, StoreResult};
use openseat_types::id::EnvironmentId;
use sqlx::postgres::PgRow;

const ENVIRONMENT: &str = "SELECT * FROM environments WHERE id = $1";

fn environment_from(row: &PgRow) -> StoreResult<Environment> {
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

async fn environment_in(tx: &mut Tx<'_>, id: EnvironmentId) -> TxResult<Option<Environment>> {
    tx.optional(sql(ENVIRONMENT).bind(id.to_string()), environment_from)
        .await
}

impl EnvironmentRepo for PgStore {
    async fn insert_environment(&self, environment: &Environment) -> StoreResult<()> {
        with_retry!(self, "insert_environment", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO environments (id, created_at, updated_at, revision, key,
                        kind, private_space_id, state, size, last_used_at, backend, image_id)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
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
                )
                .await?;
            if changed == 0 {
                let stored = environment_in(tx, environment.id).await?;
                return Ok(End::Commit(repeated_insert(stored, environment)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn environment(&self, id: EnvironmentId) -> StoreResult<Option<Environment>> {
        self.fetch_opt(sql(ENVIRONMENT).bind(id.to_string()), environment_from)
            .await
    }

    async fn environment_by_key(&self, key: &str) -> StoreResult<Option<Environment>> {
        self.fetch_opt(
            sql("SELECT * FROM environments WHERE key = $1").bind(key),
            environment_from,
        )
        .await
    }

    async fn list_environments_in_state(
        &self,
        state: EnvironmentState,
    ) -> StoreResult<Vec<Environment>> {
        self.fetch_list(
            sql("SELECT * FROM environments WHERE state = $1 ORDER BY id").bind(state.as_str()),
            environment_from,
        )
        .await
    }

    async fn list_environments_unused_since(
        &self,
        cutoff: Millis,
    ) -> StoreResult<Vec<Environment>> {
        self.fetch_list(
            sql("SELECT * FROM environments
                 WHERE last_used_at < $1
                   AND NOT EXISTS
                       (SELECT 1 FROM versions WHERE versions.environment_id = environments.id)
                 ORDER BY last_used_at, id")
            .bind(cutoff),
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
        with_retry!(self, "set_environment_state", |tx| {
            let stored = tx
                .optional(
                    sql(
                        "UPDATE environments SET updated_at = $1, revision = revision + 1,
                        state = $2, size = $3
                     WHERE id = $4 AND revision = $5
                     RETURNING *",
                    )
                    .bind(now)
                    .bind(state.as_str())
                    .bind(size)
                    .bind(id.to_string())
                    .bind(revision),
                    environment_from,
                )
                .await?;
            match stored {
                Some(stored) => Ok(End::Commit(stored)),
                None => Err(unmatched(environment_in(tx, id).await?).into()),
            }
        })
    }

    async fn touch_environment(&self, id: EnvironmentId, now: Millis) -> StoreResult<()> {
        with_retry!(self, "touch_environment", |tx| {
            tx.execute(
                sql(
                    "UPDATE environments SET last_used_at = GREATEST(last_used_at, $1)
                     WHERE id = $2",
                )
                .bind(now)
                .bind(id.to_string()),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn delete_environment(&self, id: EnvironmentId, revision: i64) -> StoreResult<()> {
        with_retry!(self, "delete_environment", |tx| {
            let changed = tx
                .execute(
                    sql("DELETE FROM environments WHERE id = $1 AND revision = $2")
                        .bind(id.to_string())
                        .bind(revision),
                )
                .await?;
            if changed == 0 && environment_in(tx, id).await?.is_some() {
                return Err(StoreError::Conflict.into());
            }
            Ok(End::Commit(()))
        })
    }
}
