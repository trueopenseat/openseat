//! `dashboard_codes` and `dashboard_tokens`: the dashboard's token.

use super::{SqliteStore, built, execute, fetch_opt, get, map_error, parsed};
use crate::model::{DashboardBinding, DashboardCode, DashboardIssue, Millis, Token};
use crate::repo::{DashboardRepo, MAX_UNUSED_DASHBOARD_CODES, StoreResult};
use openseat_types::id::{SessionId, TokenId};
use sqlx::sqlite::SqliteRow;

fn code_from(row: &SqliteRow) -> StoreResult<DashboardCode> {
    Ok(DashboardCode {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        code_hash: get(row, "code_hash")?,
        challenge_hash: get(row, "challenge_hash")?,
        session_id: parsed(row, "session_id")?,
        expires_at: get(row, "expires_at")?,
        used_at: get(row, "used_at")?,
    })
}

fn binding_from(row: &SqliteRow) -> StoreResult<DashboardBinding> {
    Ok(DashboardBinding {
        token_id: parsed(row, "token_id")?,
        session_id: parsed(row, "session_id")?,
        replaced_at: get(row, "replaced_at")?,
    })
}

impl DashboardRepo for SqliteStore {
    async fn insert_dashboard_code(&self, code: &DashboardCode) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        execute(
            sqlx::query(
                "INSERT INTO dashboard_codes (id, created_at, updated_at, revision, code_hash,
                    challenge_hash, session_id, expires_at, used_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(code.id.to_string())
            .bind(code.created_at)
            .bind(code.updated_at)
            .bind(code.revision)
            .bind(&code.code_hash)
            .bind(&code.challenge_hash)
            .bind(code.session_id.to_string())
            .bind(code.expires_at)
            .bind(code.used_at),
            &mut *tx,
        )
        .await?;
        // The session keeps the newest few unused codes; the oldest go.
        execute(
            sqlx::query(
                "DELETE FROM dashboard_codes
                 WHERE session_id = ?1 AND used_at IS NULL AND id NOT IN
                   (SELECT id FROM dashboard_codes WHERE session_id = ?1 AND used_at IS NULL
                    ORDER BY created_at DESC, id DESC LIMIT ?2)",
            )
            .bind(code.session_id.to_string())
            .bind(MAX_UNUSED_DASHBOARD_CODES),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(())
    }

    async fn use_dashboard_code(
        &self,
        code_hash: &str,
        now: Millis,
    ) -> StoreResult<Option<DashboardCode>> {
        // One statement decides who uses the code.
        fetch_opt(
            sqlx::query(
                "UPDATE dashboard_codes
                 SET used_at = ?1, updated_at = ?1, revision = revision + 1
                 WHERE code_hash = ?2 AND used_at IS NULL AND expires_at > ?1
                 RETURNING *",
            )
            .bind(now)
            .bind(code_hash),
            &self.writer,
            code_from,
        )
        .await
    }

    async fn issue_dashboard_token(
        &self,
        token: &Token,
        session: SessionId,
        replaces: Option<TokenId>,
        now: Millis,
    ) -> StoreResult<DashboardIssue> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if let Some(old) = replaces {
            let replaced = execute(
                sqlx::query(
                    "UPDATE dashboard_tokens SET replaced_at = ?1
                     WHERE token_id = ?2 AND session_id = ?3 AND replaced_at IS NULL",
                )
                .bind(now)
                .bind(old.to_string())
                .bind(session.to_string()),
                &mut *tx,
            )
            .await?;
            if replaced == 0 {
                return Ok(DashboardIssue::NotCurrent);
            }
        }
        execute(
            sqlx::query(
                "INSERT INTO tokens (id, created_at, updated_at, revision, user_id, hash, scopes,
                    expires_at, last_used_at, label, interactive, signed_in_at, form)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(token.id.to_string())
            .bind(token.created_at)
            .bind(token.updated_at)
            .bind(token.revision)
            .bind(token.user_id.to_string())
            .bind(&token.hash)
            .bind(serde_json::to_string(&token.scopes).expect("scopes serialise to JSON"))
            .bind(token.expires_at)
            .bind(token.last_used_at)
            .bind(&token.label)
            .bind(i64::from(token.interactive))
            .bind(token.signed_in_at)
            .bind(token.form.as_str()),
            &mut *tx,
        )
        .await?;
        execute(
            sqlx::query(
                "INSERT INTO dashboard_tokens (token_id, session_id, created_at, replaced_at)
                 VALUES (?, ?, ?, NULL)",
            )
            .bind(token.id.to_string())
            .bind(session.to_string())
            .bind(now),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(DashboardIssue::Issued)
    }

    async fn dashboard_binding(&self, token: TokenId) -> StoreResult<Option<DashboardBinding>> {
        fetch_opt(
            sqlx::query("SELECT * FROM dashboard_tokens WHERE token_id = ?")
                .bind(token.to_string()),
            &self.readers,
            binding_from,
        )
        .await
    }

    async fn end_dashboard_tokens(&self, session: SessionId) -> StoreResult<u64> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let ended = end_in(&mut tx, "= ?1", session).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(ended)
    }

    async fn delete_expired_dashboard(&self, now: Millis) -> StoreResult<u64> {
        let codes = execute(
            sqlx::query("DELETE FROM dashboard_codes WHERE expires_at <= ?").bind(now),
            &self.writer,
        )
        .await?;
        let bindings = execute(
            sqlx::query(
                "DELETE FROM dashboard_tokens
                 WHERE token_id NOT IN (SELECT id FROM tokens)",
            ),
            &self.writer,
        )
        .await?;
        Ok(codes + bindings)
    }
}

/// Deletes the dashboard tokens, their bindings and the codes of the
/// sessions `session_id <condition>` names; `?1` is the session. Returns
/// how many tokens.
pub(super) async fn end_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    condition: &'static str,
    session: SessionId,
) -> StoreResult<u64> {
    let condition = [("{condition}", condition)];
    let sql = built(
        "DELETE FROM tokens WHERE id IN
            (SELECT token_id FROM dashboard_tokens WHERE session_id {condition})",
        &condition,
    );
    let ended = execute(sqlx::query(sql).bind(session.to_string()), &mut **tx).await?;
    let sql = built(
        "DELETE FROM dashboard_tokens WHERE session_id {condition}",
        &condition,
    );
    execute(sqlx::query(sql).bind(session.to_string()), &mut **tx).await?;
    Ok(ended)
}
