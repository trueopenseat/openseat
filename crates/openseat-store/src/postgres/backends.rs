//! `backends`, `protection_checks`, and the backend of spaces, versions
//! and environments (stage 4).

use super::tx::{End, Tx, TxResult};
use super::{PgStore, corrupt, get, parsed, parsed_opt, sql, word};
use crate::model::{
    AtStart, BackendRow, BackendsAtStart, KindClash, Millis, ProtectionCheck, Space,
};
use crate::repo::{BackendRepo, StoreError, StoreResult};
use openseat_types::api::backends::BackendState;
use openseat_types::event::Event;
use openseat_types::id::{RunId, SpaceId, UserId, VersionId};
use sqlx::postgres::PgRow;
use std::collections::BTreeMap;

/// The queued runs of a space that wait for a version not on the move's
/// target take the version active there (C114).
pub const MOVE_QUEUED_RUNS: &str = "UPDATE runs SET version_id = $1, version_number = $2, \
     updated_at = $3, revision = revision + 1 \
     WHERE space_id = $4 AND state = 'queued' AND trigger <> 'deploy' \
       AND version_id IN (SELECT id FROM versions \
           WHERE space_id = $4 AND (backend IS NULL OR backend <> $5))";

/// The first statement of `sync_backends` for each backend: the key
/// decides (kind R); a backend recorded already is left as it is.
pub(crate) const ADD_BACKEND: &str = "INSERT INTO backends (name, kind, state, created_at,
        updated_at, revision, changed_by)
     VALUES ($1, $2, 'open', $3, $3, 1, NULL)
     ON CONFLICT (name) DO NOTHING";

fn backend_from(row: &PgRow) -> StoreResult<BackendRow> {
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

fn check_from(row: &PgRow) -> StoreResult<ProtectionCheck> {
    Ok(ProtectionCheck {
        backend: get(row, "backend")?,
        kind: get(row, "kind")?,
        checked_at: get(row, "checked_at")?,
        hub_version: get(row, "hub_version")?,
        kind_version: get(row, "kind_version")?,
        result: get(row, "result")?,
    })
}

fn optional_text_from(row: &PgRow) -> StoreResult<Option<String>> {
    get(row, 0)
}

fn text_from(row: &PgRow) -> StoreResult<String> {
    get(row, 0)
}

fn count_from(row: &PgRow) -> StoreResult<(String, i64)> {
    Ok((get(row, "backend")?, get(row, "count")?))
}

impl PgStore {
    /// A text column of one row, which may be absent or null.
    async fn one_text(&self, text: &'static str, arg: String) -> StoreResult<Option<String>> {
        let found = self
            .fetch_opt(sql(text).bind(arg), optional_text_from)
            .await?;
        Ok(found.flatten())
    }
}

/// The scope of the advisory guard of the first start (kind K): no row
/// owns "no backend is recorded yet", so two Hubs that start at once, or
/// a start and `backend assign`, take this key first, and one of them
/// makes the assignment.
pub(crate) const FIRST_START: (&str, &str) = ("backends", "first start");

fn number_from(row: &PgRow) -> StoreResult<i64> {
    get(row, "n")
}

/// Records the configured backends the store does not know, `open`, in
/// the caller's transaction. Returns the names recorded with another
/// kind; the caller then rolls back.
async fn sync_in(
    tx: &mut Tx<'_>,
    configured: &[(String, String)],
    now: Millis,
) -> TxResult<Vec<KindClash>> {
    let mut clashes = Vec::new();
    for (name, kind) in configured {
        tx.execute(sql(ADD_BACKEND).bind(name).bind(kind).bind(now))
            .await?;
        let recorded = tx
            .one(
                sql("SELECT kind FROM backends WHERE name = $1").bind(name),
                text_from,
            )
            .await?;
        if recorded != *kind {
            clashes.push(KindClash {
                name: name.clone(),
                recorded,
                configured: kind.clone(),
            });
        }
    }
    Ok(clashes)
}

/// The spaces of before the upgrade: with a deployment and no backend. A
/// space of a galaxy never waits, one that moved in neither: the step runs
/// at the start, which is refused while spaces wait, so a deployed space of
/// an account has its backend before it can move.
const SPACES_WAITING: &str = "SELECT COUNT(*) AS n FROM spaces
     WHERE backend IS NULL
       AND owner_id IS NOT NULL AND galaxy_id IS NULL
       AND EXISTS (SELECT 1 FROM deployments WHERE deployments.space_id = spaces.id)";
const ASSIGN_SPACES: &str = "UPDATE spaces SET backend = $1
     WHERE backend IS NULL
       AND owner_id IS NOT NULL AND galaxy_id IS NULL
       AND EXISTS (SELECT 1 FROM deployments WHERE deployments.space_id = spaces.id)";
/// The versions of an account's spaces.
const VERSIONS_WAITING: &str = "SELECT COUNT(*) AS n FROM versions
     WHERE backend IS NULL
       AND EXISTS (SELECT 1 FROM spaces WHERE spaces.id = versions.space_id
                     AND owner_id IS NOT NULL AND galaxy_id IS NULL)";
const ASSIGN_VERSIONS: &str = "UPDATE versions SET backend = $1
     WHERE backend IS NULL
       AND EXISTS (SELECT 1 FROM spaces WHERE spaces.id = versions.space_id
                     AND owner_id IS NOT NULL AND galaxy_id IS NULL)";
/// Every environment but one that is private to a space no account owns,
/// or that only versions of such spaces use.
const ENVIRONMENTS_WAITING: &str = "SELECT COUNT(*) AS n FROM environments
     WHERE backend IS NULL
       AND NOT EXISTS (SELECT 1 FROM spaces WHERE spaces.id = environments.private_space_id
                         AND (owner_id IS NULL OR galaxy_id IS NOT NULL))
       AND (NOT EXISTS (SELECT 1 FROM versions WHERE versions.environment_id = environments.id)
            OR EXISTS (SELECT 1 FROM versions JOIN spaces ON spaces.id = versions.space_id
                       WHERE versions.environment_id = environments.id
                         AND owner_id IS NOT NULL AND galaxy_id IS NULL))";
const ASSIGN_ENVIRONMENTS: &str = "UPDATE environments SET backend = $1
     WHERE backend IS NULL
       AND NOT EXISTS (SELECT 1 FROM spaces WHERE spaces.id = environments.private_space_id
                         AND (owner_id IS NULL OR galaxy_id IS NOT NULL))
       AND (NOT EXISTS (SELECT 1 FROM versions WHERE versions.environment_id = environments.id)
            OR EXISTS (SELECT 1 FROM versions JOIN spaces ON spaces.id = versions.space_id
                       WHERE versions.environment_id = environments.id
                         AND owner_id IS NOT NULL AND galaxy_id IS NULL))";

/// What waits for a backend after the upgrade: (spaces that have a
/// deployment and no backend, versions and environments with none).
async fn waiting_in(tx: &mut Tx<'_>) -> TxResult<(u64, u64)> {
    let spaces = tx.one(sql(SPACES_WAITING), number_from).await?;
    let others = tx.one(sql(VERSIONS_WAITING), number_from).await?
        + tx.one(sql(ENVIRONMENTS_WAITING), number_from).await?;
    Ok((
        u64::try_from(spaces).unwrap_or(0),
        u64::try_from(others).unwrap_or(0),
    ))
}

/// Whether any backend is recorded.
async fn any_backend_in(tx: &mut Tx<'_>) -> TxResult<bool> {
    Ok(tx
        .optional(sql("SELECT 1 AS n FROM backends LIMIT 1"), |_| Ok(()))
        .await?
        .is_some())
}

/// Gives the rows of before the upgrade to `name`, in the caller's
/// transaction, as SQLite does. Returns how many spaces it assigned.
async fn assign_in(tx: &mut Tx<'_>, name: &str) -> TxResult<u64> {
    let spaces = tx.execute(sql(ASSIGN_SPACES).bind(name)).await?;
    tx.execute(sql(ASSIGN_VERSIONS).bind(name)).await?;
    tx.execute(sql(ASSIGN_ENVIRONMENTS).bind(name)).await?;
    // The owner's approval takes the backend the space is now on, so that
    // nothing differs after the upgrade.
    tx.execute(
        sql("UPDATE space_hub SET approved_backend = $1
             WHERE approved_backend IS NULL
               AND approved_by IS NOT NULL
               AND EXISTS (SELECT 1 FROM spaces
                           WHERE spaces.id = space_hub.space_id
                             AND spaces.owner_id = space_hub.approved_by
                             AND galaxy_id IS NULL
                             AND spaces.backend = $1)")
        .bind(name),
    )
    .await?;
    Ok(spaces)
}

/// Assigns, and stores the event `backend.assigned`, in the caller's
/// transaction.
async fn assign_with_event_in(
    tx: &mut Tx<'_>,
    name: &str,
    by: Option<&str>,
    now: Millis,
) -> TxResult<u64> {
    let spaces = assign_in(tx, name).await?;
    let mut detail = serde_json::json!({ "backend": name, "spaces": spaces });
    if let Some(by) = by {
        detail["by"] = serde_json::json!(by);
    }
    let event = Event::new("backend.assigned", now).detail(detail);
    tx.execute(
        sql(
            "INSERT INTO events (id, created_at, space_id, actor_id, kind, reason, detail,
                source_addr)
             VALUES ($1, $2, NULL, NULL, $3, NULL, $4, NULL)",
        )
        .bind(event.id.to_string())
        .bind(event.created_at)
        .bind(event.kind.clone())
        .bind(event.detail.to_string()),
    )
    .await?;
    Ok(spaces)
}

impl BackendRepo for PgStore {
    async fn record_backends_at_start(&self, start: BackendsAtStart<'_>) -> StoreResult<AtStart> {
        with_retry!(self, "record_backends_at_start", |tx| {
            tx.guard_keys(&[FIRST_START]).await?;
            // A refusal rolls back: nothing is changed.
            let state = tx
                .optional(
                    sql("SELECT state FROM backends WHERE name = $1").bind(start.default),
                    text_from,
                )
                .await?;
            if state.as_deref() == Some(BackendState::Closed.as_str()) {
                return Ok(End::Rollback(AtStart::DefaultClosed));
            }
            let mut assigned = None;
            if !any_backend_in(tx).await? {
                let (spaces, others) = waiting_in(tx).await?;
                if spaces > 0 && !start.default_takes_spaces {
                    return Ok(End::Rollback(AtStart::SpacesWait(spaces)));
                }
                if spaces > 0 || others > 0 {
                    assigned =
                        Some(assign_with_event_in(tx, start.default, None, start.now).await?);
                }
            }
            let clashes = sync_in(tx, start.configured, start.now).await?;
            if let Some(clash) = clashes.into_iter().next() {
                return Ok(End::Rollback(AtStart::Clash(clash)));
            }
            // An environment that has no backend still is given the
            // default at every start, so that what is asked of its backend
            // is never left unanswered (C124(4)), and the event says so
            // (C129(4)).
            let environments = tx
                .execute(sql(ASSIGN_ENVIRONMENTS).bind(start.default))
                .await?;
            if environments > 0 {
                let event = Event::new("backend.assigned", start.now).detail(serde_json::json!({
                    "backend": start.default,
                    "environments": environments,
                }));
                tx.execute(
                    sql(
                        "INSERT INTO events (id, created_at, space_id, actor_id, kind, reason,
                            detail, source_addr)
                         VALUES ($1, $2, NULL, NULL, $3, NULL, $4, NULL)",
                    )
                    .bind(event.id.to_string())
                    .bind(event.created_at)
                    .bind(event.kind.clone())
                    .bind(event.detail.to_string()),
                )
                .await?;
            }
            Ok(End::Commit(AtStart::Recorded {
                assigned,
                environments,
            }))
        })
    }

    async fn assign_before_first_start(
        &self,
        name: &str,
        by: Option<&str>,
        now: Millis,
    ) -> StoreResult<Option<u64>> {
        with_retry!(self, "assign_before_first_start", |tx| {
            tx.guard_keys(&[FIRST_START]).await?;
            if any_backend_in(tx).await? {
                return Ok(End::Rollback(None));
            }
            let (spaces, others) = waiting_in(tx).await?;
            if spaces == 0 && others == 0 {
                return Ok(End::Rollback(Some(0)));
            }
            let spaces = assign_with_event_in(tx, name, by, now).await?;
            Ok(End::Commit(Some(spaces)))
        })
    }

    async fn sync_backends(
        &self,
        configured: &[(String, String)],
        now: Millis,
    ) -> StoreResult<Vec<KindClash>> {
        with_retry!(self, "sync_backends", |tx| {
            let clashes = sync_in(tx, configured, now).await?;
            // A clash changes nothing: the caller refuses to start.
            Ok(if clashes.is_empty() {
                End::Commit(clashes)
            } else {
                End::Rollback(clashes)
            })
        })
    }

    async fn backends(&self) -> StoreResult<Vec<BackendRow>> {
        self.fetch_list(sql("SELECT * FROM backends ORDER BY name"), backend_from)
            .await
    }

    async fn backend_state(&self, name: &str) -> StoreResult<Option<BackendState>> {
        let text = self
            .one_text(
                "SELECT state FROM backends WHERE name = $1",
                name.to_owned(),
            )
            .await?;
        text.map(|text| BackendState::parse(&text).ok_or_else(|| corrupt("state")))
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
        with_retry!(self, "set_backend_state", |tx| {
            let row = tx
                .optional(
                    sql(
                        "UPDATE backends SET state = $1, changed_by = $2, updated_at = $3,
                            revision = revision + 1
                         WHERE name = $4
                         RETURNING *",
                    )
                    .bind(state.as_str())
                    .bind(by.map(|u| u.to_string()))
                    .bind(now)
                    .bind(name),
                    backend_from,
                )
                .await?;
            match row {
                Some(row) => Ok(End::Commit(row)),
                None => Err(StoreError::NotFound.into()),
            }
        })
    }

    async fn unassigned(&self) -> StoreResult<u64> {
        let count = self.fetch_one(sql(SPACES_WAITING), number_from).await?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    async fn assign_unassigned(&self, name: &str, _now: Millis) -> StoreResult<u64> {
        // Kind N: it runs offline, under the `hub` lease (C44); the
        // transaction only makes the four writes one.
        with_retry!(self, "assign_unassigned", |tx| {
            Ok(End::Commit(assign_in(tx, name).await?))
        })
    }

    async fn space_backend(&self, space: SpaceId) -> StoreResult<Option<String>> {
        self.one_text(
            "SELECT backend FROM spaces WHERE id = $1",
            space.to_string(),
        )
        .await
    }

    async fn version_backend(&self, version: VersionId) -> StoreResult<Option<String>> {
        self.one_text(
            "SELECT backend FROM versions WHERE id = $1",
            version.to_string(),
        )
        .await
    }

    async fn run_backend(&self, run: RunId) -> StoreResult<Option<String>> {
        self.one_text(
            "SELECT versions.backend FROM runs
             JOIN versions ON versions.id = runs.version_id
             WHERE runs.id = $1",
            run.to_string(),
        )
        .await
    }

    async fn environment_backend(&self, key: &str) -> StoreResult<Option<String>> {
        // A tree name `<key>.<claim>` is looked up by its key.
        let key = openseat_types::paths::parse_tree_name(key).map_or(key, |(k, _)| k);
        self.one_text(
            "SELECT backend FROM environments WHERE key = $1",
            key.to_owned(),
        )
        .await
    }

    async fn record_space_backend(&self, space: SpaceId, name: &str) -> StoreResult<String> {
        let space = space.to_string();
        with_retry!(self, "record_space_backend", |tx| {
            // The space's guard first, as every transaction that writes
            // what a spec is built from takes it before the placement row
            // (stage 5, piece 5.2c2). The row decides after it: the first
            // backend recorded stays.
            tx.guard_known(sql(super::spaces::LOCK_SPACE).bind(&space))
                .await?;
            let written = tx
                .execute(
                    sql("UPDATE spaces SET backend = $1 WHERE id = $2 AND backend IS NULL")
                        .bind(name)
                        .bind(&space),
                )
                .await?;
            let recorded = tx
                .optional(
                    sql("SELECT backend FROM spaces WHERE id = $1").bind(&space),
                    optional_text_from,
                )
                .await?
                .ok_or(StoreError::NotFound)?
                .ok_or_else(|| {
                    StoreError::Unavailable("the backend of a space was not written".to_owned())
                })?;
            if written > 0 {
                // A backend assigned (stage 5, piece 5.2c2). One that
                // was there already changes nothing.
                super::placement::raise_in(tx, &space).await?;
            }
            Ok(End::Commit(recorded))
        })
    }

    async fn set_space_backend(&self, space: SpaceId, from: &str, to: &str) -> StoreResult<()> {
        let space = space.to_string();
        with_retry!(self, "set_space_backend", |tx| {
            // The space's guard first, as every transaction that writes
            // what a spec is built from takes it before the placement row
            // (stage 5, piece 5.2c2).
            tx.guard_known(sql(super::spaces::LOCK_SPACE).bind(&space))
                .await?;
            let changed = tx
                .execute(
                    sql("UPDATE spaces SET backend = $1 WHERE id = $2 AND backend = $3")
                        .bind(to)
                        .bind(&space)
                        .bind(from),
                )
                .await?;
            if changed == 0 {
                return Err(if super::spaces::space_exists(tx, &space).await? {
                    StoreError::Conflict
                } else {
                    StoreError::NotFound
                }
                .into());
            }
            super::volumes::refuse_mounts_elsewhere(tx, &space, to).await?;
            // A backend assigned (stage 5, piece 5.2c2).
            super::placement::raise_in(tx, &space).await?;
            Ok(End::Commit(()))
        })
    }

    async fn update_space_moved(&self, space: &Space, from: &str, to: &str) -> StoreResult<Space> {
        let id = space.id.to_string();
        with_retry!(self, "update_space_moved", |tx| {
            // The space's guard, as every activation and every write of the
            // space's settings takes it: a deployment's activation, a
            // second move and a delete of the space (which locks the row
            // `FOR UPDATE`) wait for this move, or it for them.
            tx.guard_known(sql(super::spaces::LOCK_SPACE).bind(&id))
                .await?;
            let changed = tx
                .execute(
                    sql("UPDATE spaces SET backend = $1 WHERE id = $2 AND backend = $3")
                        .bind(to)
                        .bind(&id)
                        .bind(from),
                )
                .await?;
            if changed == 0 {
                return Err(if super::spaces::space_exists(tx, &id).await? {
                    StoreError::Conflict
                } else {
                    StoreError::NotFound
                }
                .into());
            }
            // A refusal rolls back the backend's change too.
            super::volumes::refuse_mounts_elsewhere(tx, &id, to).await?;
            let stored = super::spaces::update_space_in(tx, space).await?;
            // The activation and the backend's change in one write: the
            // space's number moves with it (stage 5, piece 5.2c2).
            super::placement::raise_in(tx, &id).await?;
            Ok(End::Commit(stored))
        })
    }

    async fn move_queued_runs(
        &self,
        space: SpaceId,
        to: &str,
        version: VersionId,
        number: i64,
        now: Millis,
    ) -> StoreResult<u64> {
        let (space, version) = (space.to_string(), version.to_string());
        with_retry!(self, "move_queued_runs", |tx| {
            // One statement whose condition is on the rows it changes: a
            // run that left `queued` meanwhile is not changed. A version's
            // backend is written once, with the version.
            let changed = tx
                .execute(
                    sql(MOVE_QUEUED_RUNS)
                        .bind(&version)
                        .bind(number)
                        .bind(now)
                        .bind(&space)
                        .bind(to),
                )
                .await?;
            Ok(End::Commit(changed))
        })
    }

    async fn spaces_on(&self, name: &str) -> StoreResult<Vec<SpaceId>> {
        self.fetch_list(
            sql("SELECT id FROM spaces WHERE backend = $1 ORDER BY id").bind(name),
            |row| parsed(row, "id"),
        )
        .await
    }

    async fn space_counts(&self) -> StoreResult<BTreeMap<String, u64>> {
        let rows = self
            .fetch_list(
                sql(
                    "SELECT backend, COUNT(*) AS count FROM spaces WHERE backend IS NOT NULL
                     GROUP BY backend ORDER BY backend",
                ),
                count_from,
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|(name, count)| (name, u64::try_from(count).unwrap_or(0)))
            .collect())
    }

    async fn record_protections(&self, check: &ProtectionCheck) -> StoreResult<()> {
        with_retry!(self, "record_protections", |tx| {
            tx.execute(
                sql(
                    "INSERT INTO protection_checks (backend, kind, checked_at, hub_version,
                        kind_version, result)
                     VALUES ($1, $2, $3, $4, $5, $6)
                     ON CONFLICT (backend) DO UPDATE SET kind = EXCLUDED.kind,
                        checked_at = EXCLUDED.checked_at, hub_version = EXCLUDED.hub_version,
                        kind_version = EXCLUDED.kind_version, result = EXCLUDED.result",
                )
                .bind(&check.backend)
                .bind(&check.kind)
                .bind(check.checked_at)
                .bind(&check.hub_version)
                .bind(&check.kind_version)
                .bind(&check.result),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn protections(&self, name: &str) -> StoreResult<Option<ProtectionCheck>> {
        self.fetch_opt(
            sql("SELECT * FROM protection_checks WHERE backend = $1").bind(name),
            check_from,
        )
        .await
    }
}
