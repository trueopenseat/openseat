//! `space_hooks`, and the poll mark of `sources` (webhooks, §2, §3, §10).

use super::{
    SqliteStore, execute, fetch_list, fetch_opt, get, map_error, parsed, repeated_insert, word,
};
use crate::model::{HookCounted, HookMade, HookRotation, Millis, PollMarked, SpaceHook};
use crate::repo::{HookRepo, StoreError, StoreResult};
use openseat_types::api::hooks::HookKind;
use openseat_types::id::{HookId, SpaceId, UserId};
use serde_json::{Map, Value as Json};
use sqlx::sqlite::SqliteRow;

pub(super) fn hook_from(row: &SqliteRow) -> StoreResult<SpaceHook> {
    let params: Option<String> = get(row, "params")?;
    let params = match params {
        None => None,
        Some(text) => match serde_json::from_str::<Json>(&text) {
            Ok(Json::Object(map)) => Some(map),
            _ => return Err(super::corrupt("params", &text)),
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
        expiring_told: get::<i64>(row, "expiring_told")? != 0,
    })
}

fn params_text(params: &Option<Map<String, Json>>) -> Option<String> {
    params
        .as_ref()
        .map(|map| serde_json::to_string(map).expect("a map serialises to JSON"))
}

const HOOK: &str = "SELECT * FROM space_hooks WHERE id = ?";

/// `refuse_elsewhere` for a write that names a hook alone: it reads whose
/// space the hook is of. A hook that is not there is the write's to answer.
async fn refuse_hook_elsewhere(conn: &mut sqlx::SqliteConnection, id: HookId) -> StoreResult<()> {
    let space: Option<String> = sqlx::query_scalar("SELECT space_id FROM space_hooks WHERE id = ?")
        .bind(id.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_error)?;
    match space {
        Some(space) => super::spaces::refuse_elsewhere(conn, &space).await,
        None => Ok(()),
    }
}

impl HookRepo for SqliteStore {
    async fn insert_hook(&self, hook: &SpaceHook, max_run_hooks: u32) -> StoreResult<HookMade> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let space = hook.space_id.to_string();
        super::spaces::refuse_elsewhere(&mut tx, &space).await?;
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM spaces WHERE id = ?")
            .bind(&space)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        let creator: Option<i64> = sqlx::query_scalar("SELECT 1 FROM users WHERE id = ?")
            .bind(hook.created_by.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        if exists.is_none() || creator.is_none() {
            return Err(StoreError::NotFound);
        }
        // A repeat of the insert: the same row is made already.
        if let Some(stored) = fetch_opt(
            sqlx::query(HOOK).bind(hook.id.to_string()),
            &mut *tx,
            hook_from,
        )
        .await?
        {
            repeated_insert(Some(stored), hook)?;
            return Ok(HookMade::Made);
        }
        let held: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM space_hooks WHERE space_id = ? AND kind = ?")
                .bind(&space)
                .bind(hook.kind.as_str())
                .fetch_one(&mut *tx)
                .await
                .map_err(map_error)?;
        let room = match hook.kind {
            HookKind::Run => held < i64::from(max_run_hooks),
            _ => held == 0,
        };
        if !room {
            return Ok(HookMade::TooMany);
        }
        execute(
            sqlx::query(
                "INSERT INTO space_hooks (id, space_id, kind, label, created_at, created_by,
                    expires_at, secret_hash, secret_key_id, secret_ciphertext, params, variant,
                    window_hour, window_count, last_called_at, last_outcome, expiring_told)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(hook.id.to_string())
            .bind(&space)
            .bind(hook.kind.as_str())
            .bind(&hook.label)
            .bind(hook.created_at)
            .bind(hook.created_by.to_string())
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
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(HookMade::Made)
    }

    async fn hook(&self, id: HookId) -> StoreResult<Option<SpaceHook>> {
        fetch_opt(
            sqlx::query(HOOK).bind(id.to_string()),
            &self.readers,
            hook_from,
        )
        .await
    }

    async fn hook_by_secret_hash(&self, hash: &str) -> StoreResult<Option<SpaceHook>> {
        fetch_opt(
            sqlx::query("SELECT * FROM space_hooks WHERE secret_hash = ?").bind(hash),
            &self.readers,
            hook_from,
        )
        .await
    }

    async fn hooks_of_space(&self, space: SpaceId) -> StoreResult<Vec<SpaceHook>> {
        fetch_list(
            sqlx::query("SELECT * FROM space_hooks WHERE space_id = ? ORDER BY created_at, id")
                .bind(space.to_string()),
            &self.readers,
            hook_from,
        )
        .await
    }

    async fn run_hooks_of_user(&self, user: UserId) -> StoreResult<Vec<SpaceHook>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM space_hooks WHERE created_by = ? AND kind = 'run'
                 ORDER BY space_id, label, id",
            )
            .bind(user.to_string()),
            &self.readers,
            hook_from,
        )
        .await
    }

    async fn rotate_hook(
        &self,
        id: HookId,
        rotation: &HookRotation,
    ) -> StoreResult<Option<SpaceHook>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_hook_elsewhere(&mut tx, id).await?;
        // A run hook's secret is a hash and a push hook's is sealed: the
        // rotation's own shape must be the hook's kind.
        let changed = execute(
            sqlx::query(
                "UPDATE space_hooks SET created_by = ?1, secret_hash = ?2, secret_key_id = ?3,
                    secret_ciphertext = ?4, expires_at = ?5, expiring_told = 0
                 WHERE id = ?6
                   AND ((kind = 'run' AND ?2 IS NOT NULL AND ?4 IS NULL)
                     OR (kind = 'git' AND ?2 IS NULL AND ?4 IS NOT NULL))",
            )
            .bind(rotation.created_by.to_string())
            .bind(&rotation.secret_hash)
            .bind(&rotation.secret_key_id)
            .bind(&rotation.secret_ciphertext)
            .bind(rotation.expires_at)
            .bind(id.to_string()),
            &mut *tx,
        )
        .await?;
        let stored = if changed == 0 {
            None
        } else {
            fetch_opt(sqlx::query(HOOK).bind(id.to_string()), &mut *tx, hook_from).await?
        };
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn delete_hook(&self, id: HookId) -> StoreResult<Option<SpaceHook>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_hook_elsewhere(&mut tx, id).await?;
        let stored = fetch_opt(sqlx::query(HOOK).bind(id.to_string()), &mut *tx, hook_from).await?;
        if stored.is_some() {
            execute(
                sqlx::query("DELETE FROM space_hooks WHERE id = ?").bind(id.to_string()),
                &mut *tx,
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn count_hook_call(
        &self,
        id: HookId,
        hour: Millis,
        limit: u32,
    ) -> StoreResult<HookCounted> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_hook_elsewhere(&mut tx, id).await?;
        let counted: Option<i64> = sqlx::query_scalar(
            "UPDATE space_hooks SET
                window_count = CASE WHEN window_hour < ?1 THEN 1 ELSE window_count + 1 END,
                window_hour = MAX(window_hour, ?1)
             WHERE id = ?2 AND ?3 > 0 AND (window_hour < ?1 OR window_count < ?3)
             RETURNING window_count",
        )
        .bind(hour)
        .bind(id.to_string())
        .bind(i64::from(limit))
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_error)?;
        if let Some(count) = counted {
            tx.commit().await.map_err(map_error)?;
            return Ok(HookCounted::Counted { count });
        }
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM space_hooks WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        Ok(if exists.is_some() {
            HookCounted::AtLimit
        } else {
            HookCounted::NoHook
        })
    }

    async fn record_hook_outcome(
        &self,
        id: HookId,
        outcome: &str,
        now: Millis,
    ) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE space_hooks SET last_called_at = ?1, last_outcome = ?2
                 WHERE id = ?3 AND (last_called_at IS NULL OR last_called_at <= ?1 - 1000)",
            )
            .bind(now)
            .bind(outcome)
            .bind(id.to_string()),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }

    async fn run_hooks_expiring(&self, until: Millis) -> StoreResult<Vec<SpaceHook>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM space_hooks
                 WHERE kind = 'run' AND expiring_told = 0 AND expires_at <= ?
                 ORDER BY expires_at, id",
            )
            .bind(until),
            &self.readers,
            hook_from,
        )
        .await
    }

    async fn tell_hook_expiring(&self, id: HookId) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE space_hooks SET expiring_told = 1 WHERE id = ? AND expiring_told = 0",
            )
            .bind(id.to_string()),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }

    async fn request_poll(&self, space: SpaceId, now: Millis) -> StoreResult<PollMarked> {
        self.refuse_elsewhere(space).await?;
        // Neither column is part of the source's revision (C23): this
        // statement never writes it.
        let changed = execute(
            sqlx::query(
                "UPDATE sources SET poll_requested_at = ? WHERE space_id = ?
                    AND poll_requested_at IS NULL",
            )
            .bind(now)
            .bind(space.to_string()),
            &self.writer,
        )
        .await?;
        if changed > 0 {
            return Ok(PollMarked::Requested);
        }
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM sources WHERE space_id = ?")
            .bind(space.to_string())
            .fetch_optional(&self.writer)
            .await
            .map_err(map_error)?;
        Ok(if exists.is_some() {
            PollMarked::Coalesced
        } else {
            PollMarked::NoSource
        })
    }

    async fn claim_early_poll(
        &self,
        space: SpaceId,
        now: Millis,
        gap: Millis,
    ) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE sources SET poll_requested_at = NULL, early_polled_at = ?1
                 WHERE space_id = ?2 AND poll_requested_at IS NOT NULL
                   AND (early_polled_at IS NULL OR early_polled_at <= ?1 - ?3)",
            )
            .bind(now)
            .bind(space.to_string())
            .bind(gap),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }

    async fn sealed_hooks(&self) -> StoreResult<Vec<SpaceHook>> {
        fetch_list(
            sqlx::query("SELECT * FROM space_hooks WHERE kind = 'git' ORDER BY id"),
            &self.readers,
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
        let changed = execute(
            sqlx::query(
                "UPDATE space_hooks SET secret_key_id = ?, secret_ciphertext = ?
                 WHERE id = ? AND kind = 'git' AND secret_key_id = ?",
            )
            .bind(key_id)
            .bind(ciphertext)
            .bind(id.to_string())
            .bind(old_key_id),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }
}
