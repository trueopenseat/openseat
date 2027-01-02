//! `environments`.

use super::{
    SqliteStore, built, execute, fetch_list, fetch_opt, get, map_error, parsed, parsed_opt,
    repeated_insert, unmatched, word,
};
use crate::model::{
    CacheClaim, ClaimEnd, Environment, EnvironmentClaim, EnvironmentClaimed, EnvironmentKind,
    EnvironmentState, Millis, NodeId, OldTree,
};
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
        kind: EnvironmentKind::from_stored(&get::<String>(row, "kind")?),
        private_space_id: parsed_opt(row, "private_space_id")?,
        state: word(row, "state", EnvironmentState::parse)?,
        size: get(row, "size")?,
        last_used_at: get(row, "last_used_at")?,
        backend: get(row, "backend")?,
        image_id: get(row, "image_id")?,
    })
}

const CLAIM: &str =
    "SELECT c.environment_id, c.last_number, b.claimed_by, b.claim_number, c.tree, c.proved_tree
    FROM environment_claims c
    LEFT JOIN environment_builds b ON b.environment_id = c.environment_id
    WHERE c.environment_id = ?";

const CACHE: &str = "SELECT cache, claimed_by, claimed_at FROM cache_claims WHERE cache = ?";

fn claim_from(row: &SqliteRow) -> StoreResult<EnvironmentClaim> {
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

fn cache_from(row: &SqliteRow) -> StoreResult<CacheClaim> {
    Ok(CacheClaim {
        cache: get(row, "cache")?,
        claimed_by: NodeId(get(row, "claimed_by")?),
        claimed_at: get(row, "claimed_at")?,
    })
}

impl SqliteStore {
    async fn environment_on_conn(
        &self,
        conn: &mut sqlx::SqliteConnection,
        id: EnvironmentId,
    ) -> StoreResult<Option<Environment>> {
        fetch_opt(
            sqlx::query("SELECT * FROM environments WHERE id = ?").bind(id.to_string()),
            conn,
            environment_from,
        )
        .await
    }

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
        let kind = environment
            .kind
            .as_stored()
            .ok_or(StoreError::Invalid(crate::model::UNKNOWN_KIND_NOT_WRITTEN))?;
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
            .bind(kind)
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
        // The words are fixed identifiers: no quoting beyond the marks.
        let known = format!("[\"{}\"]", EnvironmentKind::known_words().join("\",\""));
        fetch_list(
            sqlx::query(
                "SELECT * FROM environments
                 WHERE last_used_at < ?
                   AND kind IN (SELECT value FROM json_each(?))
                   AND NOT EXISTS
                       (SELECT 1 FROM versions WHERE versions.environment_id = environments.id)
                 ORDER BY last_used_at, id",
            )
            .bind(cutoff)
            .bind(known),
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
        if changed > 0 {
            for table in ["environment_claims", "environment_builds"] {
                execute(
                    sqlx::query(built(
                        "DELETE FROM {table} WHERE environment_id = ?",
                        &[("{table}", table)],
                    ))
                    .bind(id.to_string()),
                    &self.writer,
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn environment_claim(&self, id: EnvironmentId) -> StoreResult<Option<EnvironmentClaim>> {
        fetch_opt(
            sqlx::query(CLAIM).bind(id.to_string()),
            &self.readers,
            claim_from,
        )
        .await
    }

    async fn claim_environment(
        &self,
        id: EnvironmentId,
        member: &NodeId,
        _now: Millis,
    ) -> StoreResult<EnvironmentClaimed> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if self.environment_on_conn(&mut tx, id).await?.is_none() {
            return Err(StoreError::NotFound);
        }
        execute(
            sqlx::query(
                "INSERT INTO environment_claims (environment_id, last_number) VALUES (?, 0)
                 ON CONFLICT (environment_id) DO NOTHING",
            )
            .bind(id.to_string()),
            &mut *tx,
        )
        .await?;
        let claim = fetch_opt(
            sqlx::query(CLAIM).bind(id.to_string()),
            &mut *tx,
            claim_from,
        )
        .await?
        .ok_or(StoreError::Conflict)?;
        if let Some((by, number)) = claim.held_by {
            return Ok(EnvironmentClaimed::Held(by, number));
        }
        let number = fetch_opt(
            sqlx::query(
                "UPDATE environment_claims SET last_number = last_number + 1
                 WHERE environment_id = ?
                 RETURNING last_number",
            )
            .bind(id.to_string()),
            &mut *tx,
            |row| get::<i64>(row, "last_number"),
        )
        .await?
        .ok_or(StoreError::Conflict)?;
        execute(
            sqlx::query(
                "INSERT INTO environment_builds (environment_id, claimed_by, claim_number)
                 VALUES (?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(member.as_str())
            .bind(number),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(EnvironmentClaimed::Yes(number))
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
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let ended = execute(
            sqlx::query(
                "DELETE FROM environment_builds
                 WHERE environment_id = ? AND claimed_by = ? AND claim_number = ?",
            )
            .bind(id.to_string())
            .bind(member.as_str())
            .bind(number),
            &mut *tx,
        )
        .await?;
        if ended == 0 {
            return Err(StoreError::Conflict);
        }
        // The tree the row records now is the one this build replaces: read
        // here, in the transaction, so that a tree another member
        // recorded meanwhile is not lost (C145). The caller's name serves
        // for a row that records none (the key of earlier releases).
        let recorded = fetch_opt(
            sqlx::query("SELECT tree FROM environment_claims WHERE environment_id = ?")
                .bind(id.to_string()),
            &mut *tx,
            |row| get::<Option<String>>(row, "tree"),
        )
        .await?
        .flatten();
        let replaced = recorded.as_deref().or(replaced);
        execute(
            sqlx::query("UPDATE environment_claims SET tree = ? WHERE environment_id = ?")
                .bind(tree)
                .bind(id.to_string()),
            &mut *tx,
        )
        .await?;
        // A name that an earlier row of the same key left as old is the
        // tree's own now: a number may be given again to a new row (C145).
        execute(
            sqlx::query("DELETE FROM old_trees WHERE name = ?").bind(tree),
            &mut *tx,
        )
        .await?;
        if let Some(replaced) = replaced.filter(|name| *name != tree) {
            execute(
                sqlx::query(
                    "INSERT INTO old_trees (name, environment_id, became_old_at)
                     VALUES (?, ?, ?) ON CONFLICT (name) DO NOTHING",
                )
                .bind(replaced)
                .bind(id.to_string())
                .bind(now),
                &mut *tx,
            )
            .await?;
            // The tree that is replaced is the one the other spaces run from
            // until a newer one is proved; the minimum of the spaces is
            // raised when it is, not now (C149).
            execute(
                sqlx::query(
                    "UPDATE environment_claims SET proved_tree = ?
                     WHERE environment_id = ? AND proved_tree IS NULL",
                )
                .bind(replaced)
                .bind(id.to_string()),
                &mut *tx,
            )
            .await?;
        }
        let row = fetch_opt(
            sqlx::query(
                "UPDATE environments
                 SET updated_at = ?, revision = revision + 1, state = ?, size = COALESCE(?, size)
                 WHERE id = ?
                 RETURNING *",
            )
            .bind(now)
            .bind(EnvironmentState::Ready.as_str())
            .bind(size)
            .bind(id.to_string()),
            &mut *tx,
            environment_from,
        )
        .await?
        .ok_or(StoreError::NotFound)?;
        tx.commit().await.map_err(map_error)?;
        Ok(row)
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
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let ended = execute(
            sqlx::query(
                "DELETE FROM environment_builds
                 WHERE environment_id = ? AND claimed_by = ? AND claim_number = ?
                   AND (claimed_by = ?
                        OR NOT EXISTS (SELECT 1 FROM nodes
                                       WHERE nodes.id = claimed_by AND nodes.ended_at IS NULL))",
            )
            .bind(id.to_string())
            .bind(member.as_str())
            .bind(number)
            .bind(caller.as_str()),
            &mut *tx,
        )
        .await?;
        if ended == 0 {
            return Ok(false);
        }
        execute(
            sqlx::query(
                "UPDATE environments SET updated_at = ?, revision = revision + 1, state = ?
                 WHERE id = ?",
            )
            .bind(now)
            .bind(state.as_str())
            .bind(id.to_string()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn claims_of(&self, member: &NodeId) -> StoreResult<Vec<(EnvironmentId, i64)>> {
        fetch_list(
            sqlx::query(
                "SELECT environment_id, claim_number FROM environment_builds
                 WHERE claimed_by = ? ORDER BY environment_id",
            )
            .bind(member.as_str()),
            &self.readers,
            |row| Ok((parsed(row, "environment_id")?, get(row, "claim_number")?)),
        )
        .await
    }

    async fn held_builds(&self) -> StoreResult<Vec<(EnvironmentId, NodeId, i64)>> {
        fetch_list(
            sqlx::query(
                "SELECT environment_id, claimed_by, claim_number FROM environment_builds
                 ORDER BY environment_id",
            ),
            &self.readers,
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
        fetch_list(
            sqlx::query(
                "SELECT COALESCE(c.tree, e.key) AS name
                 FROM environments e LEFT JOIN environment_claims c ON c.environment_id = e.id
                 UNION
                 SELECT e.key || '.' || b.claim_number
                 FROM environment_builds b JOIN environments e ON e.id = b.environment_id
                 UNION
                 SELECT proved_tree FROM environment_claims WHERE proved_tree IS NOT NULL
                 UNION
                 SELECT name FROM old_trees",
            ),
            &self.readers,
            |row| get(row, "name"),
        )
        .await
    }

    async fn removable_old_trees(&self, cutoff: Millis) -> StoreResult<Vec<OldTree>> {
        fetch_list(
            sqlx::query(
                "SELECT o.name, o.environment_id, o.became_old_at FROM old_trees o
                 WHERE o.became_old_at < ?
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
                                   WHERE c.environment_id = o.environment_id
                                     AND c.proved_tree = o.name)
                 ORDER BY o.became_old_at, o.name",
            )
            .bind(cutoff),
            &self.readers,
            |row| {
                Ok(OldTree {
                    name: get(row, "name")?,
                    environment_id: parsed(row, "environment_id")?,
                    became_old_at: get(row, "became_old_at")?,
                })
            },
        )
        .await
    }

    async fn forget_old_tree(&self, name: &str) -> StoreResult<()> {
        execute(
            sqlx::query("DELETE FROM old_trees WHERE name = ?").bind(name),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn claim_cache(
        &self,
        cache: &str,
        member: &NodeId,
        now: Millis,
    ) -> StoreResult<Result<CacheClaim, CacheClaim>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let made = execute(
            sqlx::query(
                "INSERT INTO cache_claims (cache, claimed_by, claimed_at) VALUES (?, ?, ?)
                 ON CONFLICT (cache) DO NOTHING",
            )
            .bind(cache)
            .bind(member.as_str())
            .bind(now),
            &mut *tx,
        )
        .await?;
        let row = fetch_opt(sqlx::query(CACHE).bind(cache), &mut *tx, cache_from)
            .await?
            .ok_or(StoreError::Conflict)?;
        tx.commit().await.map_err(map_error)?;
        Ok(if made > 0 { Ok(row) } else { Err(row) })
    }

    async fn release_cache(&self, cache: &str, member: &NodeId) -> StoreResult<bool> {
        Ok(execute(
            sqlx::query("DELETE FROM cache_claims WHERE cache = ? AND claimed_by = ?")
                .bind(cache)
                .bind(member.as_str()),
            &self.writer,
        )
        .await?
            > 0)
    }

    async fn cache_claim(&self, cache: &str) -> StoreResult<Option<CacheClaim>> {
        fetch_opt(sqlx::query(CACHE).bind(cache), &self.readers, cache_from).await
    }
}
