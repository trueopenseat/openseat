//! Variants that leave a space's settings and come back, and the refresh
//! runs an activation queues (stage 3d, piece 3d.2-A2).

use super::runs::{insert_query, present_values};
use super::{SqliteStore, execute, fetch_list, fetch_opt, get, map_error, parsed};
use crate::model::{GoneVariant, Millis, PurgedVariant, Run, Space, VARIANT_KEPT_MS};
use crate::repo::{StoreResult, VariantRepo};
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::error::ErrorCode;
use openseat_types::id::{OutputId, RunId, SpaceId};
use sqlx::sqlite::SqliteRow;

/// What an activation did to the variants that left or came back.
#[derive(Default)]
pub(super) struct Moved {
    pub gone: Vec<String>,
    pub returned: Vec<String>,
    pub purged: Vec<PurgedVariant>,
}

fn gone_from(row: &SqliteRow) -> StoreResult<GoneVariant> {
    let text: String = get(row, "params")?;
    Ok(GoneVariant {
        space_id: parsed(row, "space_id")?,
        variant: get(row, "variant")?,
        // The message does not repeat what it holds, which holds values.
        params: serde_json::from_str(&text).map_err(|_| super::corrupt("params", "(not JSON)"))?,
        gone_at: get(row, "gone_at")?,
    })
}

/// Records the variants of `before` that `after` no longer has, with their
/// complete values then, and deals with the variants `after` brings back:
/// with the recorded values they keep what was kept of them; with others,
/// that is deleted (C30). In the update that writes `after`.
pub(super) async fn gone_and_returned(
    tx: &mut sqlx::SqliteConnection,
    before: &Space,
    after: &Space,
) -> StoreResult<Moved> {
    let mut moved = Moved::default();
    let space = after.id.to_string();
    let was_active = before.active_version_id.map(|v| v.to_string());
    for name in before.settings.variants.keys() {
        if after.settings.variants.contains_key(name) {
            continue;
        }
        let values = present_values(
            &mut *tx,
            &before.settings,
            was_active.as_deref(),
            name.as_str(),
        )
        .await?
        .unwrap_or(serde_json::Value::Null);
        execute(
            sqlx::query(
                "INSERT INTO variants_gone (space_id, variant, params, gone_at)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT (space_id, variant)
                 DO UPDATE SET params = excluded.params, gone_at = excluded.gone_at",
            )
            .bind(&space)
            .bind(name.as_str())
            .bind(values.to_string())
            .bind(after.updated_at),
            &mut *tx,
        )
        .await?;
        moved.gone.push(name.to_string());
    }
    let active = after.active_version_id.map(|v| v.to_string());
    for name in after.settings.variants.keys() {
        if before.settings.variants.contains_key(name) {
            continue;
        }
        let recorded: Option<String> = sqlx::query_scalar(
            "SELECT params FROM variants_gone WHERE space_id = ? AND variant = ?",
        )
        .bind(&space)
        .bind(name.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_error)?;
        let Some(recorded) = recorded else {
            continue;
        };
        let recorded = serde_json::from_str::<serde_json::Value>(&recorded).ok();
        let present =
            present_values(&mut *tx, &after.settings, active.as_deref(), name.as_str()).await?;
        if present.is_some() && present == recorded {
            forget(&mut *tx, &space, name.as_str()).await?;
            moved.returned.push(name.to_string());
        } else {
            let outputs = purge(&mut *tx, after.id, name.as_str()).await?;
            moved.purged.push(PurgedVariant {
                space_id: after.id,
                variant: name.to_string(),
                outputs,
            });
        }
    }
    record_unrecorded(&mut *tx, after, after.updated_at).await?;
    Ok(moved)
}

/// The variants of a space that have outputs or mail settings, though
/// they are not in its settings and have no record of leaving them.
const UNRECORDED: &str = "SELECT variant FROM outputs WHERE space_id = ?1 AND variant <> ''
     UNION SELECT variant FROM variant_outputs WHERE space_id = ?1
     UNION SELECT variant FROM space_mail WHERE space_id = ?1 AND variant <> ''
     EXCEPT SELECT variant FROM variants_gone WHERE space_id = ?1";

/// Records as gone at `now` each variant that has outputs or mail
/// settings but is neither in the space's settings nor recorded: a Hub
/// before the seven days removed it without a record. Its values are
/// those its current output was rendered with, if it has one.
async fn record_unrecorded(
    tx: &mut sqlx::SqliteConnection,
    space: &Space,
    now: Millis,
) -> StoreResult<()> {
    let id = space.id.to_string();
    let names: Vec<String> = sqlx::query_scalar(UNRECORDED)
        .bind(&id)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_error)?;
    for name in names {
        if space
            .settings
            .variants
            .keys()
            .any(|known| known.as_str() == name)
        {
            continue;
        }
        let used: Option<Option<String>> = sqlx::query_scalar(
            "SELECT runs.params FROM variant_outputs
             JOIN outputs ON outputs.id = variant_outputs.output_id
             JOIN runs ON runs.id = outputs.run_id
             WHERE variant_outputs.space_id = ? AND variant_outputs.variant = ?",
        )
        .bind(&id)
        .bind(&name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_error)?;
        let values = used
            .flatten()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or(serde_json::Value::Null);
        execute(
            sqlx::query(
                "INSERT INTO variants_gone (space_id, variant, params, gone_at)
                 VALUES (?, ?, ?, ?) ON CONFLICT (space_id, variant) DO NOTHING",
            )
            .bind(id.clone())
            .bind(name)
            .bind(values.to_string())
            .bind(now),
            &mut *tx,
        )
        .await?;
    }
    Ok(())
}

/// Deletes the record of a variant that left.
async fn forget(tx: &mut sqlx::SqliteConnection, space: &str, variant: &str) -> StoreResult<()> {
    execute(
        sqlx::query("DELETE FROM variants_gone WHERE space_id = ? AND variant = ?")
            .bind(space.to_owned())
            .bind(variant.to_owned()),
        &mut *tx,
    )
    .await?;
    Ok(())
}

/// Deletes what is kept of a variant: its current output, its outputs,
/// its mail settings and its record. Returns the outputs deleted.
async fn purge(
    tx: &mut sqlx::SqliteConnection,
    space: SpaceId,
    variant: &str,
) -> StoreResult<Vec<OutputId>> {
    let id = space.to_string();
    let outputs: Vec<String> =
        sqlx::query_scalar("SELECT id FROM outputs WHERE space_id = ? AND variant = ?")
            .bind(&id)
            .bind(variant)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_error)?;
    for sql in [
        "DELETE FROM variant_outputs WHERE space_id = ? AND variant = ?",
        "DELETE FROM outputs WHERE space_id = ? AND variant = ?",
        "DELETE FROM space_mail WHERE space_id = ? AND variant = ?",
    ] {
        execute(
            sqlx::query(sql).bind(id.clone()).bind(variant.to_owned()),
            &mut *tx,
        )
        .await?;
    }
    forget(&mut *tx, &id, variant).await?;
    outputs
        .iter()
        .map(|text| {
            text.parse::<OutputId>()
                .map_err(|_| super::corrupt("id", text))
        })
        .collect()
}

/// Cancels the queued refresh runs of the space of a version other than
/// its active one: they could never publish (C31). Returns them.
pub(super) async fn cancel_other_refresh(
    tx: &mut sqlx::SqliteConnection,
    space: &Space,
    now: Millis,
) -> StoreResult<Vec<RunId>> {
    let Some(active) = space.active_version_id else {
        return Ok(Vec::new());
    };
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM runs
         WHERE space_id = ? AND trigger = ? AND state = ? AND version_id <> ?
         ORDER BY id",
    )
    .bind(space.id.to_string())
    .bind(RunTrigger::Refresh.as_str())
    .bind(RunState::Queued.as_str())
    .bind(active.to_string())
    .fetch_all(&mut *tx)
    .await
    .map_err(map_error)?;
    let mut cancelled = Vec::new();
    for id in ids {
        // The revision moves, so that a scheduler that read the run as
        // queued cannot start it.
        let changed = execute(
            sqlx::query(
                "UPDATE runs SET updated_at = ?, revision = revision + 1, state = ?,
                    reason = ?, message = ?, finished_at = ?
                 WHERE id = ? AND state = ?",
            )
            .bind(now)
            .bind(RunState::Cancelled.as_str())
            .bind(ErrorCode::RunCancelled.as_str())
            .bind(
                "the run was cancelled before it started: another version became active, \
                 which renders the variant again",
            )
            .bind(now)
            .bind(&id)
            .bind(RunState::Queued.as_str()),
            &mut *tx,
        )
        .await?;
        if changed == 1 {
            cancelled.push(id.parse::<RunId>().map_err(|_| super::corrupt("id", &id))?);
        }
    }
    Ok(cancelled)
}

/// Stores each refresh run, unless a queued run of its variant, version
/// and values is stored already (C18). Returns those stored.
pub(super) async fn insert_refresh(
    tx: &mut sqlx::SqliteConnection,
    refresh: &[Run],
) -> StoreResult<Vec<Run>> {
    let mut stored = Vec::new();
    for run in refresh {
        let queued: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT params FROM runs
             WHERE space_id = ? AND variant = ? AND version_id = ? AND state = ?",
        )
        .bind(run.space_id.to_string())
        .bind(&run.variant)
        .bind(run.version_id.to_string())
        .bind(RunState::Queued.as_str())
        .fetch_all(&mut *tx)
        .await
        .map_err(map_error)?;
        let values = run.params.clone().map(serde_json::Value::Object);
        let waiting = queued.into_iter().any(|text| {
            text.and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) == values
        });
        if waiting {
            continue;
        }
        execute(insert_query(run), &mut *tx).await?;
        stored.push(run.clone());
    }
    Ok(stored)
}

impl VariantRepo for SqliteStore {
    async fn gone_variants(&self, space: SpaceId) -> StoreResult<Vec<GoneVariant>> {
        fetch_list(
            sqlx::query("SELECT * FROM variants_gone WHERE space_id = ? ORDER BY variant")
                .bind(space.to_string()),
            &self.readers,
            gone_from,
        )
        .await
    }

    async fn purge_gone_variants(&self, now: Millis) -> StoreResult<Vec<PurgedVariant>> {
        let before = now.saturating_sub(VARIANT_KEPT_MS);
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let spaces: Vec<String> = sqlx::query_scalar(
            "SELECT space_id FROM outputs WHERE variant <> ''
             UNION SELECT space_id FROM variant_outputs
             UNION SELECT space_id FROM space_mail WHERE variant <> ''",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(map_error)?;
        for space in spaces {
            if let Some(row) = fetch_opt(
                sqlx::query("SELECT * FROM spaces WHERE id = ?").bind(&space),
                &mut *tx,
                super::spaces::space_from,
            )
            .await?
            {
                record_unrecorded(&mut tx, &row, now).await?;
            }
        }
        let due: Vec<(String, String)> = sqlx::query_as(
            "SELECT space_id, variant FROM variants_gone WHERE gone_at <= ?
             ORDER BY space_id, variant",
        )
        .bind(before)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_error)?;
        let mut purged = Vec::new();
        for (space, variant) in due {
            let Some(row) = fetch_opt(
                sqlx::query("SELECT * FROM spaces WHERE id = ?").bind(&space),
                &mut *tx,
                super::spaces::space_from,
            )
            .await?
            else {
                forget(&mut tx, &space, &variant).await?;
                continue;
            };
            // Back in the settings: what is kept is the variant's again,
            // as its return decided.
            if row
                .settings
                .variants
                .keys()
                .any(|name| name.as_str() == variant)
            {
                forget(&mut tx, &space, &variant).await?;
                continue;
            }
            let outputs = purge(&mut tx, row.id, &variant).await?;
            purged.push(PurgedVariant {
                space_id: row.id,
                variant,
                outputs,
            });
        }
        tx.commit().await.map_err(map_error)?;
        Ok(purged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::{bundle, space, user, version};
    use crate::model::SpaceKind;
    use crate::repo::{DeploymentRepo, RunRepo, SpaceRepo, UserRepo};
    use openseat_types::params::{ParamDecls, VariantName};
    use openseat_types::settings::VariantSettings;

    const T0: Millis = 1_800_000_000_000;

    async fn mail_rows(store: &SqliteStore, space: SpaceId) -> Vec<String> {
        sqlx::query_scalar("SELECT variant FROM space_mail WHERE space_id = ? ORDER BY variant")
            .bind(space.to_string())
            .fetch_all(&store.readers)
            .await
            .unwrap()
    }

    /// A variant's mail settings are kept while it is gone, come back with
    /// the same values, and are deleted with other values or after seven
    /// days; the default's are never touched (C30).
    #[tokio::test]
    async fn a_removed_variants_mail_settings_are_kept_seven_days() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("hub.db"), T0)
            .await
            .unwrap();
        let ada = user("ada");
        store.insert_user(&ada).await.unwrap();
        let mut report = space("report", &ada);
        report.kind = SpaceKind::Job;
        report.content_type = "quarto".to_owned();
        store.insert_space(&report).await.unwrap();
        let files = bundle(&report, "sha256:aaaa");
        store.insert_bundle(&files).await.unwrap();
        let mut one = version(&files);
        one.params = serde_json::from_value::<ParamDecls>(serde_json::json!({
            "region": { "type": "string", "default": "EMEA" }
        }))
        .unwrap();
        let one = store.insert_version(&one).await.unwrap();
        let apac = VariantName::parse("apac").unwrap();
        let with_region = |region: &str| VariantSettings {
            params: [("region".to_owned(), serde_json::json!(region))].into(),
            ..VariantSettings::default()
        };
        let mut next = report.clone();
        next.active_version_id = Some(one.id);
        next.settings
            .variants
            .insert(apac.clone(), with_region("APAC"));
        let mut current = store
            .activate_job_version_with(&next, None, &[])
            .await
            .unwrap()
            .space;
        for variant in ["", "apac"] {
            sqlx::query(
                "INSERT INTO space_mail (space_id, variant, created_at, updated_at, revision,
                    on_success, on_failure, set_by)
                 VALUES (?, ?, ?, ?, 1, '[\"readers@example.com\"]', '[]', NULL)",
            )
            .bind(report.id.to_string())
            .bind(variant)
            .bind(T0)
            .bind(T0)
            .execute(&store.writer)
            .await
            .unwrap();
        }
        let step = |current: &Space, settings: Option<VariantSettings>, at: Millis| {
            let mut next = current.clone();
            match settings {
                Some(s) => {
                    next.settings.variants.insert(apac.clone(), s);
                }
                None => {
                    next.settings.variants.clear();
                }
            }
            next.updated_at = at;
            next
        };
        let both = vec![String::new(), "apac".to_owned()];

        // Gone, then back with the same values: kept.
        current = store
            .activate_job_version_with(&step(&current, None, T0 + 1), None, &[])
            .await
            .unwrap()
            .space;
        assert_eq!(mail_rows(&store, report.id).await, both);
        current = store
            .activate_job_version_with(
                &step(&current, Some(with_region("APAC")), T0 + 2),
                None,
                &[],
            )
            .await
            .unwrap()
            .space;
        assert_eq!(mail_rows(&store, report.id).await, both);

        // Gone, then back with other values: deleted.
        current = store
            .activate_job_version_with(&step(&current, None, T0 + 3), None, &[])
            .await
            .unwrap()
            .space;
        current = store
            .activate_job_version_with(
                &step(&current, Some(with_region("AMER")), T0 + 4),
                None,
                &[],
            )
            .await
            .unwrap()
            .space;
        assert_eq!(mail_rows(&store, report.id).await, vec![String::new()]);

        // Set again, gone, and seven days pass: deleted.
        sqlx::query(
            "INSERT INTO space_mail (space_id, variant, created_at, updated_at, revision,
                on_success, on_failure, set_by)
             VALUES (?, 'apac', ?, ?, 1, '[]', '[\"owner\"]', NULL)",
        )
        .bind(report.id.to_string())
        .bind(T0)
        .bind(T0)
        .execute(&store.writer)
        .await
        .unwrap();
        store
            .activate_job_version_with(&step(&current, None, T0 + 5), None, &[])
            .await
            .unwrap();
        assert!(
            store
                .purge_gone_variants(T0 + 5 + VARIANT_KEPT_MS - 1)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(mail_rows(&store, report.id).await, both);
        let purged = store
            .purge_gone_variants(T0 + 5 + VARIANT_KEPT_MS)
            .await
            .unwrap();
        assert_eq!(purged.len(), 1);
        assert_eq!(mail_rows(&store, report.id).await, vec![String::new()]);
        // The default's output pointer is not a variant's.
        assert_eq!(store.current_output(report.id, "").await.unwrap(), None);
    }
}
