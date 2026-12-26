//! Variants that leave a space's settings and come back, and the refresh
//! runs an activation queues (stage 3d, piece 3d.2-A2).
//!
//! Every function here but the repository's runs in a transaction that
//! holds the space's guard (C36).

use super::runs::{insert_query, present_values};
use super::spaces::{LOCK_SPACE, SPACE, space_from};
use super::tx::{End, Tx, TxResult};
use super::{PgStore, corrupt, get, parsed, sql};
use crate::model::{
    GoneVariant, Millis, PurgedVariant, Run, Space, VARIANT_KEPT_MS, VARIANTS_GONE_KEPT,
};
use crate::repo::{StoreResult, VariantRepo};
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::error::ErrorCode;
use openseat_types::id::{OutputId, RunId, SpaceId};
use sqlx::postgres::PgRow;

/// What an activation did to the variants that left or came back.
#[derive(Default)]
pub(super) struct Moved {
    pub gone: Vec<String>,
    pub returned: Vec<String>,
    pub purged: Vec<PurgedVariant>,
    pub too_many: Vec<PurgedVariant>,
}

fn gone_from(row: &PgRow) -> StoreResult<GoneVariant> {
    let text: String = get(row, "params")?;
    Ok(GoneVariant {
        space_id: parsed(row, "space_id")?,
        variant: get(row, "variant")?,
        // The error does not repeat what it holds, which holds values.
        params: serde_json::from_str(&text).map_err(|_| corrupt("params"))?,
        gone_at: get(row, "gone_at")?,
    })
}

fn text_from(row: &PgRow) -> StoreResult<String> {
    get(row, 0)
}

fn optional_text_from(row: &PgRow) -> StoreResult<Option<String>> {
    get(row, 0)
}

/// Records the variants of `before` that `after` no longer has, with their
/// complete values then, and deals with the variants `after` brings back:
/// with the recorded values they keep what was kept of them; with others,
/// that is deleted (C30). In the update that writes `after`.
pub(super) async fn gone_and_returned(
    tx: &mut Tx<'_>,
    before: &Space,
    after: &Space,
) -> TxResult<Moved> {
    let mut moved = Moved {
        gone: record_gone(tx, before, after).await?,
        ..Moved::default()
    };
    // A variant that left by a write that kept no record, such as one of
    // an older Hub, is recorded now, before any comes back: kept rows
    // without a record would otherwise come back with any values.
    record_unrecorded(tx, before, after.updated_at).await?;
    let space = after.id.to_string();
    let active = after.active_version_id.map(|v| v.to_string());
    for name in after.settings.variants.keys() {
        if before.settings.variants.contains_key(name) {
            continue;
        }
        let recorded = tx
            .optional(
                sql("SELECT params FROM variants_gone WHERE space_id = $1 AND variant = $2")
                    .bind(&space)
                    .bind(name.as_str()),
                text_from,
            )
            .await?;
        let Some(recorded) = recorded else {
            continue;
        };
        let recorded = serde_json::from_str::<serde_json::Value>(&recorded).ok();
        let present = present_values(tx, &after.settings, active.as_deref(), name.as_str()).await?;
        if present.is_some() && present == recorded {
            forget(tx, &space, name.as_str()).await?;
            moved.returned.push(name.to_string());
        } else {
            let outputs = purge(tx, after.id, name.as_str()).await?;
            moved.purged.push(PurgedVariant {
                space_id: after.id,
                variant: name.to_string(),
                outputs,
            });
        }
    }
    moved.too_many = purge_too_many(tx, after.id).await?;
    Ok(moved)
}

/// Deletes what is kept of the variants of `space` that left its settings
/// longest ago, beyond the [`VARIANTS_GONE_KEPT`] most recent. Returns
/// them.
async fn purge_too_many(tx: &mut Tx<'_>, space: SpaceId) -> TxResult<Vec<PurgedVariant>> {
    let names = tx
        .all(
            sql("SELECT variant FROM variants_gone WHERE space_id = $1
                 ORDER BY gone_at DESC, variant DESC LIMIT ALL OFFSET $2")
            .bind(space.to_string())
            .bind(i64::from(VARIANTS_GONE_KEPT)),
            text_from,
        )
        .await?;
    let mut purged = Vec::new();
    for variant in names {
        let outputs = purge(tx, space, &variant).await?;
        purged.push(PurgedVariant {
            space_id: space,
            variant,
            outputs,
        });
    }
    Ok(purged)
}

/// Records the variants of `before` that `after` no longer has, with their
/// complete values then. Returns their names. In the update that writes
/// `after`, whatever writes it.
pub(super) async fn record_gone(
    tx: &mut Tx<'_>,
    before: &Space,
    after: &Space,
) -> TxResult<Vec<String>> {
    let mut gone = Vec::new();
    let space = after.id.to_string();
    let was_active = before.active_version_id.map(|v| v.to_string());
    for name in before.settings.variants.keys() {
        if after.settings.variants.contains_key(name) {
            continue;
        }
        let values = present_values(tx, &before.settings, was_active.as_deref(), name.as_str())
            .await?
            .unwrap_or(serde_json::Value::Null);
        tx.execute(
            sql(
                "INSERT INTO variants_gone (space_id, variant, params, gone_at)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (space_id, variant)
                 DO UPDATE SET params = EXCLUDED.params, gone_at = EXCLUDED.gone_at",
            )
            .bind(&space)
            .bind(name.as_str())
            .bind(values.to_string())
            .bind(after.updated_at),
        )
        .await?;
        gone.push(name.to_string());
    }
    Ok(gone)
}

/// The variants of a space that have outputs or mail settings, though
/// they are not in its settings and have no record of leaving them.
const UNRECORDED: &str = "SELECT variant FROM outputs WHERE space_id = $1 AND variant <> ''
     UNION SELECT variant FROM variant_outputs WHERE space_id = $1
     UNION SELECT variant FROM space_mail WHERE space_id = $1 AND variant <> ''
     EXCEPT SELECT variant FROM variants_gone WHERE space_id = $1
     ORDER BY variant";

/// Records as gone at `now` each variant that has outputs or mail
/// settings but is neither in the space's settings nor recorded: a Hub
/// before the seven days removed it without a record. Its values are
/// those its current output was rendered with, if it has one.
async fn record_unrecorded(tx: &mut Tx<'_>, space: &Space, now: Millis) -> TxResult<()> {
    let id = space.id.to_string();
    let names = tx.all(sql(UNRECORDED).bind(&id), text_from).await?;
    for name in names {
        if space
            .settings
            .variants
            .keys()
            .any(|known| known.as_str() == name)
        {
            continue;
        }
        let used = tx
            .optional(
                sql("SELECT runs.params FROM variant_outputs
                     JOIN outputs ON outputs.id = variant_outputs.output_id
                     JOIN runs ON runs.id = outputs.run_id
                     WHERE variant_outputs.space_id = $1 AND variant_outputs.variant = $2")
                .bind(&id)
                .bind(&name),
                optional_text_from,
            )
            .await?;
        let values = used
            .flatten()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or(serde_json::Value::Null);
        tx.execute(
            sql(
                "INSERT INTO variants_gone (space_id, variant, params, gone_at)
                 VALUES ($1, $2, $3, $4) ON CONFLICT (space_id, variant) DO NOTHING",
            )
            .bind(&id)
            .bind(name)
            .bind(values.to_string())
            .bind(now),
        )
        .await?;
    }
    Ok(())
}

/// Deletes the record of a variant that left.
async fn forget(tx: &mut Tx<'_>, space: &str, variant: &str) -> TxResult<()> {
    tx.execute(
        sql("DELETE FROM variants_gone WHERE space_id = $1 AND variant = $2")
            .bind(space.to_owned())
            .bind(variant.to_owned()),
    )
    .await?;
    Ok(())
}

/// Deletes what is kept of a variant: its current output, its outputs,
/// its mail settings and its record. Returns the outputs deleted.
async fn purge(tx: &mut Tx<'_>, space: SpaceId, variant: &str) -> TxResult<Vec<OutputId>> {
    let id = space.to_string();
    let outputs = tx
        .all(
            sql("SELECT id FROM outputs WHERE space_id = $1 AND variant = $2 ORDER BY id")
                .bind(&id)
                .bind(variant),
            text_from,
        )
        .await?;
    for text in [
        "DELETE FROM variant_outputs WHERE space_id = $1 AND variant = $2",
        "DELETE FROM outputs WHERE space_id = $1 AND variant = $2",
        "DELETE FROM space_mail WHERE space_id = $1 AND variant = $2",
    ] {
        tx.execute(sql(text).bind(id.clone()).bind(variant.to_owned()))
            .await?;
    }
    forget(tx, &id, variant).await?;
    Ok(outputs
        .iter()
        .map(|text| text.parse::<OutputId>().map_err(|_| corrupt("id")))
        .collect::<StoreResult<Vec<_>>>()?)
}

/// Cancels the queued refresh runs of the space of a version other than
/// its active one: they could never publish (C31). Returns them.
pub(super) async fn cancel_other_refresh(
    tx: &mut Tx<'_>,
    space: &Space,
    now: Millis,
) -> TxResult<Vec<RunId>> {
    let Some(active) = space.active_version_id else {
        return Ok(Vec::new());
    };
    let ids = tx
        .all(
            sql("SELECT id FROM runs
                 WHERE space_id = $1 AND trigger = $2 AND state = $3 AND version_id <> $4
                 ORDER BY id")
            .bind(space.id.to_string())
            .bind(RunTrigger::Refresh.as_str())
            .bind(RunState::Queued.as_str())
            .bind(active.to_string()),
            text_from,
        )
        .await?;
    let mut cancelled = Vec::new();
    for id in ids {
        // The revision moves, so that a scheduler that read the run as
        // queued cannot start it.
        let changed = tx
            .execute(
                sql(
                    "UPDATE runs SET updated_at = $1, revision = revision + 1, state = $2,
                        reason = $3, message = $4, finished_at = $1
                     WHERE id = $5 AND state = $6",
                )
                .bind(now)
                .bind(RunState::Cancelled.as_str())
                .bind(ErrorCode::RunCancelled.as_str())
                .bind(
                    "the run was cancelled before it started: another version became active, \
                     which renders the variant again",
                )
                .bind(&id)
                .bind(RunState::Queued.as_str()),
            )
            .await?;
        if changed == 1 {
            cancelled.push(id.parse::<RunId>().map_err(|_| corrupt("id"))?);
        }
    }
    Ok(cancelled)
}

/// Stores each refresh run, unless a queued run of its variant, version
/// and values is stored already that would start no later: one without a
/// time to wait for, such as a retry's (C18). Returns those stored.
pub(super) async fn insert_refresh(tx: &mut Tx<'_>, refresh: &[Run]) -> TxResult<Vec<Run>> {
    let mut stored = Vec::new();
    for run in refresh {
        let queued = tx
            .all(
                sql("SELECT params FROM runs
                     WHERE space_id = $1 AND variant = $2 AND version_id = $3 AND state = $4
                        AND (not_before IS NULL OR not_before <= $5)
                     ORDER BY id")
                .bind(run.space_id.to_string())
                .bind(&run.variant)
                .bind(run.version_id.to_string())
                .bind(RunState::Queued.as_str())
                .bind(run.created_at),
                optional_text_from,
            )
            .await?;
        let values = run.params.clone().map(serde_json::Value::Object);
        let waiting = queued.into_iter().any(|text| {
            text.and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) == values
        });
        if waiting {
            continue;
        }
        tx.execute(insert_query(run)).await?;
        stored.push(run.clone());
    }
    Ok(stored)
}

/// One space's part of [`VariantRepo::purge_gone_variants`], under its
/// guard.
async fn purge_space(
    tx: &mut Tx<'_>,
    space: &str,
    now: Millis,
    before: Millis,
) -> TxResult<Vec<PurgedVariant>> {
    let row = tx.optional(sql(SPACE).bind(space), space_from).await?;
    if let Some(row) = &row {
        record_unrecorded(tx, row, now).await?;
    }
    let due = tx
        .all(
            sql(
                "SELECT variant FROM variants_gone WHERE space_id = $1 AND gone_at <= $2
                 ORDER BY variant",
            )
            .bind(space)
            .bind(before),
            text_from,
        )
        .await?;
    let mut purged = Vec::new();
    for variant in due {
        let Some(row) = &row else {
            forget(tx, space, &variant).await?;
            continue;
        };
        // Back in the settings: what is kept is the variant's again, as
        // its return decided.
        if row
            .settings
            .variants
            .keys()
            .any(|name| name.as_str() == variant)
        {
            forget(tx, space, &variant).await?;
            continue;
        }
        let outputs = purge(tx, row.id, &variant).await?;
        purged.push(PurgedVariant {
            space_id: row.id,
            variant,
            outputs,
        });
    }
    Ok(purged)
}

impl VariantRepo for PgStore {
    async fn gone_variants(&self, space: SpaceId) -> StoreResult<Vec<GoneVariant>> {
        self.fetch_list(
            sql("SELECT * FROM variants_gone WHERE space_id = $1 ORDER BY variant")
                .bind(space.to_string()),
            gone_from,
        )
        .await
    }

    async fn purge_gone_variants(&self, now: Millis) -> StoreResult<Vec<PurgedVariant>> {
        let before = now.saturating_sub(VARIANT_KEPT_MS);
        // Kind B: the spaces to look at, listed in order, then one
        // transaction each under that space's guard (M-4). A space listed
        // that changed since is read again under its guard.
        let spaces = self
            .fetch_list(
                sql("SELECT space_id FROM outputs WHERE variant <> ''
                     UNION SELECT space_id FROM variant_outputs
                     UNION SELECT space_id FROM space_mail WHERE variant <> ''
                     UNION SELECT space_id FROM variants_gone WHERE gone_at <= $1
                     ORDER BY space_id")
                .bind(before),
                text_from,
            )
            .await?;
        let mut purged = Vec::new();
        let mut failed = None;
        for space in spaces {
            let done = with_retry!(self, "purge_gone_variants", |tx| {
                // Nothing of a space whose owner is not known is cleared up.
                if !tx.guard_if_known(sql(LOCK_SPACE).bind(&space)).await? {
                    return Ok(End::Rollback(Vec::new()));
                }
                Ok(End::Commit(purge_space(tx, &space, now, before).await?))
            });
            match done {
                Ok(mut of_space) => purged.append(&mut of_space),
                // Each space is committed by itself: what the spaces
                // before it purged is gone from the database, and its
                // files are the caller's to remove, so it is returned.
                // The space that failed is tried at the next clean-up
                // (B2-1 of the review of 5.1-B2).
                Err(e) => {
                    tracing::warn!("the gone variants of a space were not purged: {e}");
                    failed.get_or_insert(e);
                }
            }
        }
        match failed {
            Some(e) if purged.is_empty() => Err(e),
            _ => Ok(purged),
        }
    }
}
