//! `space_hooks`, and the poll mark of `sources` (webhooks, §2, §3, §10).

use super::spaces::{LOCK_SPACE, space_exists};
use super::tx::End;
use super::{PgStore, corrupt, get, parsed, repeated_insert, sql, word};
use crate::model::{HookCounted, HookMade, HookRotation, Millis, PollMarked, SpaceHook};
use crate::repo::{HookRepo, StoreError, StoreResult};
use openseat_types::api::hooks::HookKind;
use openseat_types::id::{HookId, SpaceId, UserId};
use serde_json::{Map, Value as Json};
use sqlx::postgres::PgRow;

/// The creator's row, shared: a run hook is not written while the account
/// is deleted (`delete_user` locks the row `FOR UPDATE`), so none is left
/// behind (C21). The second statement of `insert_hook`, after the space's
/// guard.
pub(crate) const LOCK_CREATOR: &str = "SELECT 1 FROM users WHERE id = $1 FOR KEY SHARE";

/// `LOCK_SPACE` for a write that names a hook alone: the row of the hook's
/// space, which a hook keeps for its life.
pub(crate) const LOCK_SPACE_OF_HOOK: &str =
    "SELECT owner_id IS NOT NULL AND to_jsonb(spaces) ->> 'galaxy_id' IS NULL AS personal
     FROM spaces WHERE id = (SELECT space_id FROM space_hooks WHERE id = $1) FOR NO KEY UPDATE";

const HOOK: &str = "SELECT * FROM space_hooks WHERE id = $1";

pub(super) fn hook_from(row: &PgRow) -> StoreResult<SpaceHook> {
    let params: Option<String> = get(row, "params")?;
    let params = match params {
        None => None,
        Some(text) => match serde_json::from_str::<Json>(&text) {
            Ok(Json::Object(map)) => Some(map),
            _ => return Err(corrupt("params")),
        },
    };
    Ok(SpaceHook {
        id: parsed(row, "id")?,
        space_id: parsed(row, "space_id")?,
        kind: word(row, "kind", HookKind::parse)?,
        label: get(row, "label")?,
        created_at: get(row, "created_at")?,
        created_by: parsed(row, "created_by")?,
        expires_at: get(row, "expires_at")?,
        secret_hash: get(row, "secret_hash")?,
        secret_key_id: get(row, "secret_key_id")?,
        secret_ciphertext: get(row, "secret_ciphertext")?,
        params,
        variant: get(row, "variant")?,
        window_hour: get(row, "window_hour")?,
        window_count: get(row, "window_count")?,
        last_called_at: get(row, "last_called_at")?,
        last_outcome: get(row, "last_outcome")?,
        expiring_told: get::<i64, _>(row, "expiring_told")? != 0,
    })
}

fn params_text(params: &Option<Map<String, Json>>) -> Option<String> {
    params
        .as_ref()
        .map(|map| serde_json::to_string(map).expect("a map serialises to JSON"))
}

impl HookRepo for PgStore {
    async fn insert_hook(&self, hook: &SpaceHook, max_run_hooks: u32) -> StoreResult<HookMade> {
        let space = hook.space_id.to_string();
        let creator = hook.created_by.to_string();
        with_retry!(self, "insert_hook", |tx| {
            // The room is counted under the space's guard, so that two
            // hooks made at once do not both take the last place.
            tx.guard_personal(sql(LOCK_SPACE).bind(&space)).await?;
            if !space_exists(tx, &space).await? {
                return Err(StoreError::NotFound.into());
            }
            if tx
                .optional(sql(LOCK_CREATOR).bind(&creator), |_| Ok(()))
                .await?
                .is_none()
            {
                return Err(StoreError::NotFound.into());
            }
            if let Some(stored) = tx
                .optional(sql(HOOK).bind(hook.id.to_string()), hook_from)
                .await?
            {
                repeated_insert(Some(stored), hook)?;
                return Ok(End::Commit(HookMade::Made));
            }
            let held = tx
                .one(
                    sql("SELECT count(*) AS n FROM space_hooks WHERE space_id = $1 AND kind = $2")
                        .bind(&space)
                        .bind(hook.kind.as_str()),
                    |row| get::<i64, _>(row, "n"),
                )
                .await?;
            let room = match hook.kind {
                HookKind::Run => held < i64::from(max_run_hooks),
                _ => held == 0,
            };
            if !room {
                return Ok(End::Rollback(HookMade::TooMany));
            }
            tx.execute(
                sql(
                    "INSERT INTO space_hooks (id, space_id, kind, label, created_at, created_by,
                        expires_at, secret_hash, secret_key_id, secret_ciphertext, params,
                        variant, window_hour, window_count, last_called_at, last_outcome,
                        expiring_told)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                        $16, $17)",
                )
                .bind(hook.id.to_string())
                .bind(&space)
                .bind(hook.kind.as_str())
                .bind(&hook.label)
                .bind(hook.created_at)
                .bind(&creator)
                .bind(hook.expires_at)
                .bind(&hook.secret_hash)
                .bind(&hook.secret_key_id)
                .bind(&hook.secret_ciphertext)
                .bind(params_text(&hook.params))
                .bind(&hook.variant)
                .bind(hook.window_hour)
                .bind(hook.window_count)
                .bind(hook.last_called_at)
                .bind(&hook.last_outcome)
                .bind(i64::from(hook.expiring_told)),
            )
            .await?;
            Ok(End::Commit(HookMade::Made))
        })
    }

    async fn hook(&self, id: HookId) -> StoreResult<Option<SpaceHook>> {
        self.fetch_opt(sql(HOOK).bind(id.to_string()), hook_from)
            .await
    }

    async fn hook_by_secret_hash(&self, hash: &str) -> StoreResult<Option<SpaceHook>> {
        self.fetch_opt(
            sql("SELECT * FROM space_hooks WHERE secret_hash = $1").bind(hash),
            hook_from,
        )
        .await
    }

    async fn hooks_of_space(&self, space: SpaceId) -> StoreResult<Vec<SpaceHook>> {
        self.fetch_list(
            sql("SELECT * FROM space_hooks WHERE space_id = $1 ORDER BY created_at, id")
                .bind(space.to_string()),
            hook_from,
        )
        .await
    }

    async fn run_hooks_of_user(&self, user: UserId) -> StoreResult<Vec<SpaceHook>> {
        self.fetch_list(
            sql(
                "SELECT * FROM space_hooks WHERE created_by = $1 AND kind = 'run'
                 ORDER BY space_id, label, id",
            )
            .bind(user.to_string()),
            hook_from,
        )
        .await
    }

    async fn rotate_hook(
        &self,
        id: HookId,
        rotation: &HookRotation,
    ) -> StoreResult<Option<SpaceHook>> {
        with_retry!(self, "rotate_hook", |tx| {
            tx.guard_personal(sql(LOCK_SPACE_OF_HOOK).bind(id.to_string()))
                .await?;
            // The row decides: one statement, on the row it changes.
            let stored = tx
                .optional(
                    sql("UPDATE space_hooks SET created_by = $1, secret_hash = $2,
                            secret_key_id = $3, secret_ciphertext = $4, expires_at = $5,
                            expiring_told = 0
                         WHERE id = $6
                           AND ((kind = 'run' AND $2::text IS NOT NULL AND $4::bytea IS NULL)
                             OR (kind = 'git' AND $2::text IS NULL AND $4::bytea IS NOT NULL))
                         RETURNING *")
                    .bind(rotation.created_by.to_string())
                    .bind(&rotation.secret_hash)
                    .bind(&rotation.secret_key_id)
                    .bind(&rotation.secret_ciphertext)
                    .bind(rotation.expires_at)
                    .bind(id.to_string()),
                    hook_from,
                )
                .await?;
            Ok(End::Commit(stored))
        })
    }

    async fn delete_hook(&self, id: HookId) -> StoreResult<Option<SpaceHook>> {
        with_retry!(self, "delete_hook", |tx| {
            tx.guard_personal(sql(LOCK_SPACE_OF_HOOK).bind(id.to_string()))
                .await?;
            let stored = tx
                .optional(
                    sql("DELETE FROM space_hooks WHERE id = $1 RETURNING *").bind(id.to_string()),
                    hook_from,
                )
                .await?;
            Ok(End::Commit(stored))
        })
    }

    async fn count_hook_call(
        &self,
        id: HookId,
        hour: Millis,
        limit: u32,
    ) -> StoreResult<HookCounted> {
        with_retry!(self, "count_hook_call", |tx| {
            tx.guard_personal(sql(LOCK_SPACE_OF_HOOK).bind(id.to_string()))
                .await?;
            // One conditional update of the hook's row: of any number of
            // calls at once, on any node, the row's own lock lets no more
            // than the limit through.
            let counted = tx
                .optional(
                    sql("UPDATE space_hooks SET
                            window_count = CASE WHEN window_hour < $1 THEN 1
                                           ELSE window_count + 1 END,
                            window_hour = GREATEST(window_hour, $1::bigint)
                         WHERE id = $2 AND $3 > 0 AND (window_hour < $1 OR window_count < $3)
                         RETURNING window_count")
                    .bind(hour)
                    .bind(id.to_string())
                    .bind(i64::from(limit)),
                    |row| get::<i64, _>(row, "window_count"),
                )
                .await?;
            if let Some(count) = counted {
                return Ok(End::Commit(HookCounted::Counted { count }));
            }
            let exists = tx
                .optional(
                    sql("SELECT 1 AS found FROM space_hooks WHERE id = $1").bind(id.to_string()),
                    |_| Ok(()),
                )
                .await?;
            Ok(End::Commit(if exists.is_some() {
                HookCounted::AtLimit
            } else {
                HookCounted::NoHook
            }))
        })
    }

    async fn record_hook_outcome(
        &self,
        id: HookId,
        outcome: &str,
        now: Millis,
    ) -> StoreResult<bool> {
        with_retry!(self, "record_hook_outcome", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE space_hooks SET last_called_at = $1, last_outcome = $2
                         WHERE id = $3
                           AND (last_called_at IS NULL OR last_called_at <= $1 - 1000)",
                    )
                    .bind(now)
                    .bind(outcome)
                    .bind(id.to_string()),
                )
                .await?;
            Ok(End::Commit(changed > 0))
        })
    }

    async fn run_hooks_expiring(&self, until: Millis) -> StoreResult<Vec<SpaceHook>> {
        self.fetch_list(
            sql("SELECT * FROM space_hooks
                 WHERE kind = 'run' AND expiring_told = 0 AND expires_at <= $1
                 ORDER BY expires_at, id")
            .bind(until),
            hook_from,
        )
        .await
    }

    async fn tell_hook_expiring(&self, id: HookId) -> StoreResult<bool> {
        with_retry!(self, "tell_hook_expiring", |tx| {
            let changed = tx
                .execute(
                    sql("UPDATE space_hooks SET expiring_told = 1
                         WHERE id = $1 AND expiring_told = 0")
                    .bind(id.to_string()),
                )
                .await?;
            Ok(End::Commit(changed > 0))
        })
    }

    async fn request_poll(&self, space: SpaceId, now: Millis) -> StoreResult<PollMarked> {
        with_retry!(self, "request_poll", |tx| {
            tx.guard_personal(sql(LOCK_SPACE).bind(space.to_string()))
                .await?;
            // The mark is set by an update that changes it only when it is
            // empty, and never writes `sources.revision` (C23).
            let changed = tx
                .execute(
                    sql(
                        "UPDATE sources SET poll_requested_at = $1 WHERE space_id = $2
                         AND poll_requested_at IS NULL",
                    )
                    .bind(now)
                    .bind(space.to_string()),
                )
                .await?;
            if changed > 0 {
                return Ok(End::Commit(PollMarked::Requested));
            }
            let exists = tx
                .optional(
                    sql("SELECT 1 AS found FROM sources WHERE space_id = $1")
                        .bind(space.to_string()),
                    |_| Ok(()),
                )
                .await?;
            Ok(End::Commit(if exists.is_some() {
                PollMarked::Coalesced
            } else {
                PollMarked::NoSource
            }))
        })
    }

    async fn claim_early_poll(
        &self,
        space: SpaceId,
        now: Millis,
        gap: Millis,
    ) -> StoreResult<bool> {
        with_retry!(self, "claim_early_poll", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE sources SET poll_requested_at = NULL, early_polled_at = $1::bigint
                         WHERE space_id = $2 AND poll_requested_at IS NOT NULL
                           AND (early_polled_at IS NULL OR early_polled_at <= $1::bigint - $3::bigint)",
                    )
                    .bind(now)
                    .bind(space.to_string())
                    .bind(gap),
                )
                .await?;
            Ok(End::Commit(changed > 0))
        })
    }

    async fn sealed_hooks(&self) -> StoreResult<Vec<SpaceHook>> {
        self.fetch_list(
            sql("SELECT * FROM space_hooks WHERE kind = 'git' ORDER BY id"),
            hook_from,
        )
        .await
    }

    async fn reseal_hook(
        &self,
        id: HookId,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> StoreResult<bool> {
        with_retry!(self, "reseal_hook", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE space_hooks SET secret_key_id = $1, secret_ciphertext = $2
                         WHERE id = $3 AND kind = 'git' AND secret_key_id = $4",
                    )
                    .bind(key_id)
                    .bind(ciphertext)
                    .bind(id.to_string())
                    .bind(old_key_id),
                )
                .await?;
            Ok(End::Commit(changed > 0))
        })
    }
}
