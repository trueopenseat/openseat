//! `backends`, `protection_checks`, and the backend of spaces, versions
//! and environments (stage 4).

use super::{
    SqliteStore, corrupt, execute, fetch_list, fetch_opt, get, map_error, parsed, parsed_opt, word,
};
use crate::model::{
    AtStart, BackendRow, BackendsAtStart, KindClash, Millis, ProtectionCheck, Space,
};
use crate::repo::{BackendRepo, StoreError, StoreResult};
use openseat_types::api::backends::BackendState;
use openseat_types::event::Event;
use openseat_types::id::{RunId, SpaceId, UserId, VersionId};
use sqlx::SqliteConnection;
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

/// Records the configured backends the store does not know, `open`.
/// Returns the names recorded with another kind; the caller then rolls
/// back.
async fn sync_in(
    conn: &mut SqliteConnection,
    configured: &[(String, String)],
    now: Millis,
) -> StoreResult<Vec<KindClash>> {
    let mut clashes = Vec::new();
    for (name, kind) in configured {
        let recorded: Option<String> =
            sqlx::query_scalar("SELECT kind FROM backends WHERE name = ?")
                .bind(name)
                .fetch_optional(&mut *conn)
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
                    &mut *conn,
                )
                .await?;
            }
        }
    }
    Ok(clashes)
}

/// The ids of the spaces that no account owns, as a JSON list. None of a
/// galaxy waits for a backend, one that moved in neither: the step runs at
/// the start, which is refused while spaces wait, so a deployed space of an
/// account has its backend before it can move. The step leaves their
/// versions and environments too.
async fn elsewhere_in(conn: &mut SqliteConnection) -> StoreResult<String> {
    let owners = fetch_list(sqlx::query("SELECT * FROM spaces"), &mut *conn, |row| {
        Ok((get::<String>(row, "id")?, super::spaces::owner_from(row)?))
    })
    .await?;
    let ids: Vec<String> = owners
        .into_iter()
        .filter(|(_, owner)| owner.user().is_none())
        .map(|(id, _)| id)
        .collect();
    Ok(serde_json::json!(ids).to_string())
}

/// How many spaces have a deployment and no backend.
async fn spaces_waiting_in(conn: &mut SqliteConnection, elsewhere: &str) -> StoreResult<u64> {
    let spaces: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM spaces
         WHERE backend IS NULL AND id NOT IN (SELECT value FROM json_each(?1))
           AND EXISTS (SELECT 1 FROM deployments WHERE deployments.space_id = spaces.id)",
    )
    .bind(elsewhere)
    .fetch_one(&mut *conn)
    .await
    .map_err(map_error)?;
    Ok(u64::try_from(spaces).unwrap_or(0))
}

/// What waits for a backend after the upgrade: (spaces that have a
/// deployment and no backend, versions and environments with none).
async fn waiting_in(conn: &mut SqliteConnection) -> StoreResult<(u64, u64)> {
    let elsewhere = elsewhere_in(&mut *conn).await?;
    let spaces = spaces_waiting_in(&mut *conn, &elsewhere).await?;
    let others: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM versions
                 WHERE backend IS NULL AND space_id NOT IN (SELECT value FROM json_each(?1)))
              + (SELECT COUNT(*) FROM environments
                 WHERE backend IS NULL
                   AND (private_space_id IS NULL
                        OR private_space_id NOT IN (SELECT value FROM json_each(?1)))
                   AND (NOT EXISTS (SELECT 1 FROM versions
                                    WHERE versions.environment_id = environments.id)
                        OR EXISTS (SELECT 1 FROM versions
                                   WHERE versions.environment_id = environments.id
                                     AND space_id NOT IN (SELECT value FROM json_each(?1)))))",
    )
    .bind(&elsewhere)
    .fetch_one(&mut *conn)
    .await
    .map_err(map_error)?;
    Ok((spaces, u64::try_from(others).unwrap_or(0)))
}

/// Whether any backend is recorded.
async fn any_backend_in(conn: &mut SqliteConnection) -> StoreResult<bool> {
    let any: Option<i64> = sqlx::query_scalar("SELECT 1 FROM backends LIMIT 1")
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_error)?;
    Ok(any.is_some())
}

/// Gives `name` to every environment without a backend, but not to one
/// that is private to a space no account owns, or that only versions of
/// such spaces use. Returns how many.
async fn assign_environments_in(
    conn: &mut SqliteConnection,
    name: &str,
    elsewhere: &str,
) -> StoreResult<u64> {
    execute(
        sqlx::query(
            "UPDATE environments SET backend = ?1
             WHERE backend IS NULL
               AND (private_space_id IS NULL
                    OR private_space_id NOT IN (SELECT value FROM json_each(?2)))
               AND (NOT EXISTS (SELECT 1 FROM versions
                                WHERE versions.environment_id = environments.id)
                    OR EXISTS (SELECT 1 FROM versions
                               WHERE versions.environment_id = environments.id
                                 AND space_id NOT IN (SELECT value FROM json_each(?2))))",
        )
        .bind(name.to_owned())
        .bind(elsewhere.to_owned()),
        &mut *conn,
    )
    .await
}

/// Gives the rows of before the upgrade to `name`, in the caller's
/// transaction. Returns how many spaces it assigned.
async fn assign_in(conn: &mut SqliteConnection, name: &str) -> StoreResult<u64> {
    let elsewhere = elsewhere_in(&mut *conn).await?;
    let spaces = execute(
        sqlx::query(
            "UPDATE spaces SET backend = ?1
             WHERE backend IS NULL AND id NOT IN (SELECT value FROM json_each(?2))
               AND EXISTS (SELECT 1 FROM deployments WHERE deployments.space_id = spaces.id)",
        )
        .bind(name.to_owned())
        .bind(elsewhere.clone()),
        &mut *conn,
    )
    .await?;
    execute(
        sqlx::query(
            "UPDATE versions SET backend = ?1
             WHERE backend IS NULL AND space_id NOT IN (SELECT value FROM json_each(?2))",
        )
        .bind(name.to_owned())
        .bind(elsewhere.clone()),
        &mut *conn,
    )
    .await?;
    assign_environments_in(&mut *conn, name, &elsewhere).await?;
    // The owner's approval takes the backend the space is now on, so
    // that nothing differs after the upgrade.
    execute(
        sqlx::query(
            "UPDATE space_hub SET approved_backend = ?1
             WHERE approved_backend IS NULL
               AND approved_by IS NOT NULL
               AND space_id NOT IN (SELECT value FROM json_each(?2))
               AND EXISTS (SELECT 1 FROM spaces
                           WHERE spaces.id = space_hub.space_id
                             AND spaces.owner_id = space_hub.approved_by
                             AND spaces.backend = ?1)",
        )
        .bind(name.to_owned())
        .bind(elsewhere),
        &mut *conn,
    )
    .await?;
    Ok(spaces)
}

/// Stores the event `backend.assigned`, in the caller's transaction.
async fn assigned_event_in(
    conn: &mut SqliteConnection,
    name: &str,
    spaces: u64,
    by: Option<&str>,
    now: Millis,
) -> StoreResult<()> {
    let mut detail = serde_json::json!({ "backend": name, "spaces": spaces });
    if let Some(by) = by {
        detail["by"] = serde_json::json!(by);
    }
    let event = Event::new("backend.assigned", now).detail(detail);
    execute(
        sqlx::query(
            "INSERT INTO events (id, created_at, space_id, actor_id, kind, reason, detail,
                source_addr)
             VALUES (?, ?, NULL, NULL, ?, NULL, ?, NULL)",
        )
        .bind(event.id.to_string())
        .bind(event.created_at)
        .bind(&event.kind)
        .bind(event.detail.to_string()),
        &mut *conn,
    )
    .await?;
    Ok(())
}

/// Stores the event `backend.assigned` for environments given the default
/// at a start, in the caller's transaction.
async fn environments_assigned_event_in(
    conn: &mut SqliteConnection,
    name: &str,
    environments: u64,
    now: Millis,
) -> StoreResult<()> {
    let detail = serde_json::json!({ "backend": name, "environments": environments });
    let event = Event::new("backend.assigned", now).detail(detail);
    execute(
        sqlx::query(
            "INSERT INTO events (id, created_at, space_id, actor_id, kind, reason, detail,
                source_addr)
             VALUES (?, ?, NULL, NULL, ?, NULL, ?, NULL)",
        )
        .bind(event.id.to_string())
        .bind(event.created_at)
        .bind(&event.kind)
        .bind(event.detail.to_string()),
        &mut *conn,
    )
    .await?;
    Ok(())
}

/// Assigns and records the event, in the caller's transaction.
async fn assign_with_event_in(
    conn: &mut SqliteConnection,
    name: &str,
    by: Option<&str>,
    now: Millis,
) -> StoreResult<u64> {
    let spaces = assign_in(&mut *conn, name).await?;
    assigned_event_in(conn, name, spaces, by, now).await?;
    Ok(spaces)
}

impl BackendRepo for SqliteStore {
    async fn record_backends_at_start(&self, start: BackendsAtStart<'_>) -> StoreResult<AtStart> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        // A refusal returns before the commit: the transaction is rolled
        // back and nothing is changed.
        let closed: Option<String> =
            sqlx::query_scalar("SELECT state FROM backends WHERE name = ?")
                .bind(start.default.to_owned())
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        if closed.as_deref() == Some(BackendState::Closed.as_str()) {
            return Ok(AtStart::DefaultClosed);
        }
        let mut assigned = None;
        if !any_backend_in(&mut tx).await? {
            let (spaces, others) = waiting_in(&mut tx).await?;
            if spaces > 0 && !start.default_takes_spaces {
                return Ok(AtStart::SpacesWait(spaces));
            }
            if spaces > 0 || others > 0 {
                assigned =
                    Some(assign_with_event_in(&mut tx, start.default, None, start.now).await?);
            }
        }
        let clashes = sync_in(&mut tx, start.configured, start.now).await?;
        if let Some(clash) = clashes.into_iter().next() {
            return Ok(AtStart::Clash(clash));
        }
        // An environment that has no backend still is given the default
        // at every start, so that what is asked of its backend is never
        // left unanswered (C124(4)), and the event says so (C129(4)).
        let elsewhere = elsewhere_in(&mut tx).await?;
        let environments = assign_environments_in(&mut tx, start.default, &elsewhere).await?;
        if environments > 0 {
            environments_assigned_event_in(&mut tx, start.default, environments, start.now).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(AtStart::Recorded {
            assigned,
            environments,
        })
    }

    async fn assign_before_first_start(
        &self,
        name: &str,
        by: Option<&str>,
        now: Millis,
    ) -> StoreResult<Option<u64>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if any_backend_in(&mut tx).await? {
            return Ok(None);
        }
        let (spaces, others) = waiting_in(&mut tx).await?;
        if spaces == 0 && others == 0 {
            return Ok(Some(0));
        }
        let spaces = assign_with_event_in(&mut tx, name, by, now).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Some(spaces))
    }

    async fn sync_backends(
        &self,
        configured: &[(String, String)],
        now: Millis,
    ) -> StoreResult<Vec<KindClash>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let clashes = sync_in(&mut tx, configured, now).await?;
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
        let mut tx = self.readers.begin().await.map_err(map_error)?;
        let elsewhere = elsewhere_in(&mut tx).await?;
        spaces_waiting_in(&mut tx, &elsewhere).await
    }

    async fn assign_unassigned(&self, name: &str, _now: Millis) -> StoreResult<u64> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let spaces = assign_in(&mut tx, name).await?;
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
        // A tree name `<key>.<claim>` is looked up by its key.
        let key = openseat_types::paths::parse_tree_name(key).map_or(key, |(k, _)| k);
        one_text(
            self,
            "SELECT backend FROM environments WHERE key = ?",
            key.to_owned(),
        )
        .await
    }

    async fn record_space_backend(&self, space: SpaceId, name: &str) -> StoreResult<String> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space.to_string()).await?;
        let written = execute(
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
        if written > 0 {
            // A backend assigned (stage 5, piece 5.2c2). One that was
            // there already changes nothing.
            super::placement::raise_in(&mut tx, &space.to_string()).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(recorded)
    }

    async fn set_space_backend(&self, space: SpaceId, from: &str, to: &str) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space.to_string()).await?;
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
        super::volumes::refuse_mounts_elsewhere(&mut tx, &space.to_string(), to).await?;
        // A backend assigned (stage 5, piece 5.2c2).
        super::placement::raise_in(&mut tx, &space.to_string()).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn update_space_moved(&self, space: &Space, from: &str, to: &str) -> StoreResult<Space> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space.id.to_string()).await?;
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
        super::volumes::refuse_mounts_elsewhere(&mut tx, &space.id.to_string(), to).await?;
        let stored = self.update_space_on(&mut tx, space).await?;
        // The activation and the backend's change in one write: the
        // space's number moves with it (stage 5, piece 5.2c2).
        super::placement::raise_in(&mut tx, &space.id.to_string()).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn move_queued_runs(
        &self,
        space: SpaceId,
        to: &str,
        version: VersionId,
        number: i64,
        now: Millis,
    ) -> StoreResult<u64> {
        execute(
            sqlx::query(
                "UPDATE runs SET version_id = ?, version_number = ?, updated_at = ?,
                    revision = revision + 1
                 WHERE space_id = ? AND state = 'queued' AND trigger <> 'deploy'
                   AND version_id IN (SELECT id FROM versions
                       WHERE space_id = ? AND (backend IS NULL OR backend <> ?))",
            )
            .bind(version.to_string())
            .bind(number)
            .bind(now)
            .bind(space.to_string())
            .bind(space.to_string())
            .bind(to.to_owned()),
            &self.writer,
        )
        .await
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
