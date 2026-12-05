//! `backends`, `protection_checks`, and the backend of spaces, versions
//! and environments (stage 4).

use super::{
    SqliteStore, corrupt, execute, fetch_list, fetch_opt, get, map_error, parsed, parsed_opt, word,
};
use crate::model::{BackendRow, KindClash, Millis, ProtectionCheck, Space};
use crate::repo::{BackendRepo, StoreError, StoreResult};
use openseat_types::api::backends::BackendState;
use openseat_types::id::{RunId, SpaceId, UserId, VersionId};
use sqlx::sqlite::SqliteRow;
use std::collections::BTreeMap;

fn backend_from(row: &SqliteRow) -> StoreResult<BackendRow> {
    Ok(BackendRow {
        name: get(row, "name")?,
        kind: get(row, "kind")?,
        state: word(row, "state", BackendState::parse)?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        changed_by: parsed_opt(row, "changed_by")?,
    })
}

fn check_from(row: &SqliteRow) -> StoreResult<ProtectionCheck> {
    Ok(ProtectionCheck {
        backend: get(row, "backend")?,
        kind: get(row, "kind")?,
        checked_at: get(row, "checked_at")?,
        hub_version: get(row, "hub_version")?,
        kind_version: get(row, "kind_version")?,
        result: get(row, "result")?,
    })
}

/// A text column of one row, which may be absent or null.
async fn one_text(
    store: &SqliteStore,
    sql: &'static str,
    arg: String,
) -> StoreResult<Option<String>> {
    let found: Option<Option<String>> = sqlx::query_scalar(sql)
        .bind(arg)
        .fetch_optional(&store.readers)
        .await
        .map_err(map_error)?;
    Ok(found.flatten())
}

impl BackendRepo for SqliteStore {
    async fn sync_backends(
        &self,
        configured: &[(String, String)],
        now: Millis,
    ) -> StoreResult<Vec<KindClash>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let mut clashes = Vec::new();
        for (name, kind) in configured {
            let recorded: Option<String> =
                sqlx::query_scalar("SELECT kind FROM backends WHERE name = ?")
                    .bind(name)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(map_error)?;
            match recorded {
                Some(recorded) if recorded != *kind => clashes.push(KindClash {
                    name: name.clone(),
                    recorded,
                    configured: kind.clone(),
                }),
                Some(_) => {}
                None => {
                    execute(
                        sqlx::query(
                            "INSERT INTO backends (name, kind, state, created_at, updated_at,
                                revision, changed_by)
                             VALUES (?, ?, 'open', ?, ?, 1, NULL)",
                        )
                        .bind(name)
                        .bind(kind)
                        .bind(now)
                        .bind(now),
                        &mut *tx,
                    )
                    .await?;
                }
            }
        }
        // A clash changes nothing: the caller refuses to start.
        if clashes.is_empty() {
            tx.commit().await.map_err(map_error)?;
        }
        Ok(clashes)
    }

    async fn backends(&self) -> StoreResult<Vec<BackendRow>> {
        fetch_list(
            sqlx::query("SELECT * FROM backends ORDER BY name"),
            &self.readers,
            backend_from,
        )
        .await
    }

    async fn backend_state(&self, name: &str) -> StoreResult<Option<BackendState>> {
        let text = one_text(
            self,
            "SELECT state FROM backends WHERE name = ?",
            name.to_owned(),
        )
        .await?;
        text.map(|text| BackendState::parse(&text).ok_or_else(|| corrupt("state", &text)))
            .transpose()
    }

    async fn set_backend_state(
        &self,
        name: &str,
        state: BackendState,
        by: Option<UserId>,
        now: Millis,
    ) -> StoreResult<BackendRow> {
        if matches!(state, BackendState::Missing | BackendState::Unknown) {
            return Err(StoreError::Invalid(
                "a backend's state `missing` is shown, never stored, and a state must be known",
            ));
        }
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE backends SET state = ?, changed_by = ?, updated_at = ?,
                    revision = revision + 1
                 WHERE name = ?",
            )
            .bind(state.as_str())
            .bind(by.map(|u| u.to_string()))
            .bind(now)
            .bind(name.to_owned()),
            &mut *tx,
        )
        .await?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        let row = fetch_opt(
            sqlx::query("SELECT * FROM backends WHERE name = ?").bind(name.to_owned()),
            &mut *tx,
            backend_from,
        )
        .await?
        .ok_or(StoreError::NotFound)?;
        tx.commit().await.map_err(map_error)?;
        Ok(row)
    }

    async fn unassigned(&self) -> StoreResult<u64> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM spaces
             WHERE backend IS NULL
               AND EXISTS (SELECT 1 FROM deployments WHERE deployments.space_id = spaces.id)",
        )
        .fetch_one(&self.readers)
        .await
        .map_err(map_error)?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    async fn assign_unassigned(&self, name: &str, _now: Millis) -> StoreResult<u64> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let spaces = execute(
            sqlx::query(
                "UPDATE spaces SET backend = ?
                 WHERE backend IS NULL
                   AND EXISTS (SELECT 1 FROM deployments WHERE deployments.space_id = spaces.id)",
            )
            .bind(name.to_owned()),
            &mut *tx,
        )
        .await?;
        for statement in [
            "UPDATE versions SET backend = ? WHERE backend IS NULL",
            "UPDATE environments SET backend = ? WHERE backend IS NULL",
        ] {
            execute(sqlx::query(statement).bind(name.to_owned()), &mut *tx).await?;
        }
        // The owner's approval takes the backend the space is now on, so
        // that nothing differs after the upgrade.
        execute(
            sqlx::query(
                "UPDATE space_hub SET approved_backend = ?
                 WHERE approved_backend IS NULL
                   AND approved_by IS NOT NULL
                   AND EXISTS (SELECT 1 FROM spaces
                               WHERE spaces.id = space_hub.space_id
                                 AND spaces.owner_id = space_hub.approved_by
                                 AND spaces.backend = ?)",
            )
            .bind(name.to_owned())
            .bind(name.to_owned()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(spaces)
    }

    async fn space_backend(&self, space: SpaceId) -> StoreResult<Option<String>> {
        one_text(
            self,
            "SELECT backend FROM spaces WHERE id = ?",
            space.to_string(),
        )
        .await
    }

    async fn version_backend(&self, version: VersionId) -> StoreResult<Option<String>> {
        one_text(
            self,
            "SELECT backend FROM versions WHERE id = ?",
            version.to_string(),
        )
        .await
    }

    async fn run_backend(&self, run: RunId) -> StoreResult<Option<String>> {
        one_text(
            self,
            "SELECT versions.backend FROM runs
                 JOIN versions ON versions.id = runs.version_id
                 WHERE runs.id = ?",
            run.to_string(),
        )
        .await
    }

    async fn environment_backend(&self, key: &str) -> StoreResult<Option<String>> {
        one_text(
            self,
            "SELECT backend FROM environments WHERE key = ?",
            key.to_owned(),
        )
        .await
    }

    async fn record_space_backend(&self, space: SpaceId, name: &str) -> StoreResult<String> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        execute(
            sqlx::query("UPDATE spaces SET backend = ? WHERE id = ? AND backend IS NULL")
                .bind(name.to_owned())
                .bind(space.to_string()),
            &mut *tx,
        )
        .await?;
        let recorded: Option<Option<String>> =
            sqlx::query_scalar("SELECT backend FROM spaces WHERE id = ?")
                .bind(space.to_string())
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        let recorded = recorded.ok_or(StoreError::NotFound)?;
        let recorded = recorded.ok_or_else(|| {
            StoreError::Unavailable("the backend of a space was not written".to_owned())
        })?;
        tx.commit().await.map_err(map_error)?;
        Ok(recorded)
    }

    async fn set_space_backend(&self, space: SpaceId, from: &str, to: &str) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query("UPDATE spaces SET backend = ? WHERE id = ? AND backend = ?")
                .bind(to.to_owned())
                .bind(space.to_string())
                .bind(from.to_owned()),
            &mut *tx,
        )
        .await?;
        if changed == 0 {
            let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM spaces WHERE id = ?")
                .bind(space.to_string())
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
            return Err(match exists {
                Some(_) => StoreError::Conflict,
                None => StoreError::NotFound,
            });
        }
        tx.commit().await.map_err(map_error)
    }

    async fn update_space_moved(&self, space: &Space, from: &str, to: &str) -> StoreResult<Space> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query("UPDATE spaces SET backend = ? WHERE id = ? AND backend = ?")
                .bind(to.to_owned())
                .bind(space.id.to_string())
                .bind(from.to_owned()),
            &mut *tx,
        )
        .await?;
        if changed == 0 {
            let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM spaces WHERE id = ?")
                .bind(space.id.to_string())
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
            return Err(match exists {
                Some(_) => StoreError::Conflict,
                None => StoreError::NotFound,
            });
        }
        // Dropped without a commit on a refusal: the backend stays.
        let stored = self.update_space_on(&mut tx, space).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn spaces_on(&self, name: &str) -> StoreResult<Vec<SpaceId>> {
        fetch_list(
            sqlx::query("SELECT id FROM spaces WHERE backend = ? ORDER BY id")
                .bind(name.to_owned()),
            &self.readers,
            |row| parsed(row, "id"),
        )
        .await
    }

    async fn space_counts(&self) -> StoreResult<BTreeMap<String, u64>> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT backend, COUNT(*) FROM spaces WHERE backend IS NOT NULL GROUP BY backend",
        )
        .fetch_all(&self.readers)
        .await
        .map_err(map_error)?;
        Ok(rows
            .into_iter()
            .map(|(name, count)| (name, u64::try_from(count).unwrap_or(0)))
            .collect())
    }

    async fn record_protections(&self, check: &ProtectionCheck) -> StoreResult<()> {
        execute(
            sqlx::query(
                "INSERT INTO protection_checks (backend, kind, checked_at, hub_version,
                    kind_version, result)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (backend) DO UPDATE SET kind = excluded.kind,
                    checked_at = excluded.checked_at, hub_version = excluded.hub_version,
                    kind_version = excluded.kind_version, result = excluded.result",
            )
            .bind(check.backend.clone())
            .bind(check.kind.clone())
            .bind(check.checked_at)
            .bind(check.hub_version.clone())
            .bind(check.kind_version.clone())
            .bind(check.result.clone()),
            &self.writer,
        )
        .await
        .map(|_| ())
    }

    async fn protections(&self, name: &str) -> StoreResult<Option<ProtectionCheck>> {
        fetch_opt(
            sqlx::query("SELECT * FROM protection_checks WHERE backend = ?").bind(name.to_owned()),
            &self.readers,
            check_from,
        )
        .await
    }
}
