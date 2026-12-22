//! `environments`.

use super::tx::{End, Tx, TxResult};
use super::{PgStore, get, parsed, parsed_opt, repeated_insert, sql, unmatched, word};
use crate::model::{
    CacheClaim, ClaimEnd, Environment, EnvironmentClaim, EnvironmentClaimed, EnvironmentKind,
    EnvironmentState, Millis, NodeId, OldTree,
};
use crate::repo::{EnvironmentRepo, StoreError, StoreResult};
use openseat_types::id::EnvironmentId;
use sqlx::postgres::PgRow;

const ENVIRONMENT: &str = "SELECT * FROM environments WHERE id = $1";

/// The guard of the claims' methods (kind O): the environment's row.
pub(crate) const LOCK_ENVIRONMENT: &str = "SELECT id FROM environments WHERE id = $1 FOR UPDATE";

const CLAIM: &str =
    "SELECT c.environment_id, c.last_number, b.claimed_by, b.claim_number, c.tree, c.proved_tree
    FROM environment_claims c
    LEFT JOIN environment_builds b ON b.environment_id = c.environment_id
    WHERE c.environment_id = $1";

const MAKE_CLAIM_ROW: &str = "INSERT INTO environment_claims (environment_id, last_number)
    VALUES ($1, 0) ON CONFLICT (environment_id) DO NOTHING";

const NEXT_NUMBER: &str = "UPDATE environment_claims SET last_number = last_number + 1
    WHERE environment_id = $1
    RETURNING last_number";

const START_BUILD: &str =
    "INSERT INTO environment_builds (environment_id, claimed_by, claim_number)
    VALUES ($1, $2, $3)";

const END_BUILD: &str = "DELETE FROM environment_builds
    WHERE environment_id = $1 AND claimed_by = $2 AND claim_number = $3
      AND (claimed_by = $4
           OR NOT EXISTS (SELECT 1 FROM nodes
                          WHERE nodes.id = claimed_by AND nodes.ended_at IS NULL))";

const SET_TREE: &str = "UPDATE environment_claims SET tree = $2 WHERE environment_id = $1";

const READ_TREE: &str = "SELECT tree FROM environment_claims WHERE environment_id = $1";

const FORGET_OLD_OF_NAME: &str = "DELETE FROM old_trees WHERE name = $1";

const MAKE_OLD: &str = "INSERT INTO old_trees (name, environment_id, became_old_at)
    VALUES ($1, $2, $3) ON CONFLICT (name) DO NOTHING";

/// The tree that is replaced is proved until a newer one is.
const PROVE_REPLACED: &str = "UPDATE environment_claims SET proved_tree = $2
    WHERE environment_id = $1 AND proved_tree IS NULL";

const SET_STATE: &str = "UPDATE environments
    SET updated_at = $2, revision = revision + 1, state = $3, size = COALESCE($4, size)
    WHERE id = $1
    RETURNING *";

const RECORDED: &str = "SELECT COALESCE(c.tree, e.key) AS name
    FROM environments e LEFT JOIN environment_claims c ON c.environment_id = e.id
    UNION
    SELECT e.key || '.' || b.claim_number::text
    FROM environment_builds b JOIN environments e ON e.id = b.environment_id
    UNION
    SELECT proved_tree FROM environment_claims WHERE proved_tree IS NOT NULL
    UNION
    SELECT name FROM old_trees";

const REMOVABLE_OLD: &str = "SELECT o.name, o.environment_id, o.became_old_at FROM old_trees o
    WHERE o.became_old_at < $1
      AND NOT EXISTS (SELECT 1 FROM placement_entries pe
                      JOIN versions v ON v.id = pe.version_id
                      JOIN nodes n ON n.id = pe.owner_id AND n.ended_at IS NULL
                      WHERE v.environment_id = o.environment_id)
      AND NOT EXISTS (SELECT 1 FROM runs r
                      JOIN versions v ON v.id = r.version_id
                      WHERE v.environment_id = o.environment_id
                        AND r.state IN ('queued', 'running'))
      AND NOT EXISTS (SELECT 1 FROM environment_builds b
                      JOIN nodes n ON n.id = b.claimed_by AND n.ended_at IS NULL
                      WHERE b.environment_id = o.environment_id)
      AND NOT EXISTS (SELECT 1 FROM environment_claims c
                      WHERE c.environment_id = o.environment_id AND c.proved_tree = o.name)
    ORDER BY o.became_old_at, o.name";

const CACHE: &str = "SELECT cache, claimed_by, claimed_at FROM cache_claims WHERE cache = $1";

fn claim_from(row: &PgRow) -> StoreResult<EnvironmentClaim> {
    let by: Option<String> = get(row, "claimed_by")?;
    let number: Option<i64> = get(row, "claim_number")?;
    Ok(EnvironmentClaim {
        environment_id: parsed(row, "environment_id")?,
        last_number: get(row, "last_number")?,
        held_by: by.zip(number).map(|(by, number)| (NodeId(by), number)),
        tree: get(row, "tree")?,
        proved: get(row, "proved_tree")?,
    })
}

fn cache_from(row: &PgRow) -> StoreResult<CacheClaim> {
    Ok(CacheClaim {
        cache: get(row, "cache")?,
        claimed_by: NodeId(get(row, "claimed_by")?),
        claimed_at: get(row, "claimed_at")?,
    })
}

fn environment_from(row: &PgRow) -> StoreResult<Environment> {
    Ok(Environment {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        key: get(row, "key")?,
        kind: EnvironmentKind::from_stored(&{
            let text: String = get(row, "kind")?;
            text
        }),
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
        let kind = environment
            .kind
            .as_stored()
            .ok_or(StoreError::Invalid(crate::model::UNKNOWN_KIND_NOT_WRITTEN))?;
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
                    .bind(kind)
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
        let text = format!(
            "SELECT * FROM environments
                 WHERE last_used_at < $1
                   AND kind IN ({})
                   AND NOT EXISTS
                       (SELECT 1 FROM versions WHERE versions.environment_id = environments.id)
                 ORDER BY last_used_at, id",
            EnvironmentKind::known_sql_list()
        );
        self.fetch_list(sqlx::query(&text).bind(cutoff), environment_from)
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
            if changed > 0 {
                for statement in [
                    "DELETE FROM environment_claims WHERE environment_id = $1",
                    "DELETE FROM environment_builds WHERE environment_id = $1",
                ] {
                    tx.execute(sql(statement).bind(id.to_string())).await?;
                }
            }
            Ok(End::Commit(()))
        })
    }

    async fn environment_claim(&self, id: EnvironmentId) -> StoreResult<Option<EnvironmentClaim>> {
        self.fetch_opt(sql(CLAIM).bind(id.to_string()), claim_from)
            .await
    }

    async fn claim_environment(
        &self,
        id: EnvironmentId,
        member: &NodeId,
        _now: Millis,
    ) -> StoreResult<EnvironmentClaimed> {
        with_retry!(self, "claim_environment", |tx| {
            tx.guard_row(sql(LOCK_ENVIRONMENT).bind(id.to_string()))
                .await?;
            if environment_in(tx, id).await?.is_none() {
                return Ok(End::Rollback(Err(StoreError::NotFound)));
            }
            tx.execute(sql(MAKE_CLAIM_ROW).bind(id.to_string())).await?;
            let claim = tx.one(sql(CLAIM).bind(id.to_string()), claim_from).await?;
            if let Some((by, number)) = claim.held_by {
                return Ok(End::Rollback(Ok(EnvironmentClaimed::Held(by, number))));
            }
            let number: i64 = tx
                .one(sql(NEXT_NUMBER).bind(id.to_string()), |row| {
                    get(row, "last_number")
                })
                .await?;
            tx.execute(
                sql(START_BUILD)
                    .bind(id.to_string())
                    .bind(member.as_str())
                    .bind(number),
            )
            .await?;
            Ok(End::Commit(Ok(EnvironmentClaimed::Yes(number))))
        })?
    }

    async fn finish_environment_claim(
        &self,
        id: EnvironmentId,
        end: &ClaimEnd<'_>,
        now: Millis,
    ) -> StoreResult<Environment> {
        let ClaimEnd {
            number,
            member,
            tree,
            replaced,
            size,
        } = *end;
        with_retry!(self, "finish_environment_claim", |tx| {
            tx.guard_row(sql(LOCK_ENVIRONMENT).bind(id.to_string()))
                .await?;
            let ended = tx
                .execute(
                    sql(END_BUILD)
                        .bind(id.to_string())
                        .bind(member.as_str())
                        .bind(number)
                        .bind(member.as_str()),
                )
                .await?;
            if ended == 0 {
                return Ok(End::Rollback(Err(StoreError::Conflict)));
            }
            // The tree the row records now is the one this build replaces:
            // read in the transaction, under the row's lock, so that a
            // tree another member recorded meanwhile is not lost (C145).
            // The caller's name serves for a row that records none (the
            // key of earlier releases).
            let recorded: Option<Option<String>> = tx
                .optional(sql(READ_TREE).bind(id.to_string()), |row| {
                    get::<Option<String>, _>(row, "tree")
                })
                .await?;
            let recorded = recorded.flatten();
            let replaced = recorded.as_deref().or(replaced);
            tx.execute(sql(SET_TREE).bind(id.to_string()).bind(tree))
                .await?;
            // A name that an earlier row of the same key left as old is
            // the tree's own now: a number may be given again to a new row.
            tx.execute(sql(FORGET_OLD_OF_NAME).bind(tree)).await?;
            if let Some(replaced) = replaced.filter(|name| *name != tree) {
                tx.execute(sql(MAKE_OLD).bind(replaced).bind(id.to_string()).bind(now))
                    .await?;
                tx.execute(sql(PROVE_REPLACED).bind(id.to_string()).bind(replaced))
                    .await?;
            }
            let row = tx
                .optional(
                    sql(SET_STATE)
                        .bind(id.to_string())
                        .bind(now)
                        .bind(EnvironmentState::Ready.as_str())
                        .bind(size),
                    environment_from,
                )
                .await?;
            Ok(match row {
                Some(row) => End::Commit(Ok(row)),
                None => End::Rollback(Err(StoreError::NotFound)),
            })
        })?
    }

    async fn release_environment_claim(
        &self,
        id: EnvironmentId,
        number: i64,
        member: &NodeId,
        caller: &NodeId,
        state: EnvironmentState,
        now: Millis,
    ) -> StoreResult<bool> {
        with_retry!(self, "release_environment_claim", |tx| {
            tx.guard_row(sql(LOCK_ENVIRONMENT).bind(id.to_string()))
                .await?;
            let ended = tx
                .execute(
                    sql(END_BUILD)
                        .bind(id.to_string())
                        .bind(member.as_str())
                        .bind(number)
                        .bind(caller.as_str()),
                )
                .await?;
            if ended == 0 {
                return Ok(End::Rollback(false));
            }
            tx.execute(
                sql(
                    "UPDATE environments SET updated_at = $2, revision = revision + 1, state = $3
                     WHERE id = $1",
                )
                .bind(id.to_string())
                .bind(now)
                .bind(state.as_str()),
            )
            .await?;
            Ok(End::Commit(true))
        })
    }

    async fn claims_of(&self, member: &NodeId) -> StoreResult<Vec<(EnvironmentId, i64)>> {
        self.fetch_list(
            sql("SELECT environment_id, claim_number FROM environment_builds
                 WHERE claimed_by = $1 ORDER BY environment_id")
            .bind(member.as_str()),
            |row| Ok((parsed(row, "environment_id")?, get(row, "claim_number")?)),
        )
        .await
    }

    async fn held_builds(&self) -> StoreResult<Vec<(EnvironmentId, NodeId, i64)>> {
        self.fetch_list(
            sql(
                "SELECT environment_id, claimed_by, claim_number FROM environment_builds
                 ORDER BY environment_id",
            ),
            |row| {
                Ok((
                    parsed(row, "environment_id")?,
                    NodeId(get(row, "claimed_by")?),
                    get(row, "claim_number")?,
                ))
            },
        )
        .await
    }

    async fn recorded_trees(&self) -> StoreResult<Vec<String>> {
        self.fetch_list(sql(RECORDED), |row| get(row, "name")).await
    }

    async fn removable_old_trees(&self, cutoff: Millis) -> StoreResult<Vec<OldTree>> {
        self.fetch_list(sql(REMOVABLE_OLD).bind(cutoff), |row| {
            Ok(OldTree {
                name: get(row, "name")?,
                environment_id: parsed(row, "environment_id")?,
                became_old_at: get(row, "became_old_at")?,
            })
        })
        .await
    }

    async fn forget_old_tree(&self, name: &str) -> StoreResult<()> {
        with_retry!(self, "forget_old_tree", |tx| {
            tx.execute(sql("DELETE FROM old_trees WHERE name = $1").bind(name))
                .await?;
            Ok(End::Commit(()))
        })
    }

    async fn claim_cache(
        &self,
        cache: &str,
        member: &NodeId,
        now: Millis,
    ) -> StoreResult<Result<CacheClaim, CacheClaim>> {
        with_retry!(self, "claim_cache", |tx| {
            let made = tx
                .execute(
                    sql("INSERT INTO cache_claims (cache, claimed_by, claimed_at)
                         VALUES ($1, $2, $3) ON CONFLICT (cache) DO NOTHING")
                    .bind(cache)
                    .bind(member.as_str())
                    .bind(now),
                )
                .await?;
            let row = tx.one(sql(CACHE).bind(cache), cache_from).await?;
            Ok(End::Commit(if made > 0 { Ok(row) } else { Err(row) }))
        })
    }

    async fn release_cache(&self, cache: &str, member: &NodeId) -> StoreResult<bool> {
        with_retry!(self, "release_cache", |tx| {
            let gone = tx
                .execute(
                    sql("DELETE FROM cache_claims WHERE cache = $1 AND claimed_by = $2")
                        .bind(cache)
                        .bind(member.as_str()),
                )
                .await?;
            Ok(End::Commit(gone > 0))
        })
    }

    async fn cache_claim(&self, cache: &str) -> StoreResult<Option<CacheClaim>> {
        self.fetch_opt(sql(CACHE).bind(cache), cache_from).await
    }
}
