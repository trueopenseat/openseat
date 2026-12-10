//! `dashboard_codes` and `dashboard_tokens`: the dashboard's token.

use super::tx::End;
use super::{PgStore, get, parsed, sql};
use crate::model::{DashboardBinding, DashboardCode, DashboardIssue, Millis, Token};
use crate::repo::{DashboardRepo, MAX_UNUSED_DASHBOARD_CODES, StoreResult};
use openseat_types::id::{SessionId, TokenId};
use sqlx::postgres::PgRow;

fn code_from(row: &PgRow) -> StoreResult<DashboardCode> {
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

fn binding_from(row: &PgRow) -> StoreResult<DashboardBinding> {
    Ok(DashboardBinding {
        token_id: parsed(row, "token_id")?,
        session_id: parsed(row, "session_id")?,
        replaced_at: get(row, "replaced_at")?,
    })
}

/// The statement that decides `use_dashboard_code` (kind R).
pub(crate) const USE_DASHBOARD_CODE: &str =
    "UPDATE dashboard_codes SET used_at = $1, updated_at = $1, revision = revision + 1
     WHERE code_hash = $2 AND used_at IS NULL AND expires_at > $1
     RETURNING *";

/// The statement that decides a renewal (kind R): the old token is
/// replaced only while it is bound to the session and not yet replaced.
pub(crate) const REPLACE_DASHBOARD_TOKEN: &str = "UPDATE dashboard_tokens SET replaced_at = $1
     WHERE token_id = $2 AND session_id = $3 AND replaced_at IS NULL";

pub(super) const DELETE_DASHBOARD_TOKENS_OF: &str = "DELETE FROM tokens WHERE id IN
        (SELECT token_id FROM dashboard_tokens WHERE session_id = ANY($1))";
pub(super) const DELETE_DASHBOARD_BINDINGS_OF: &str =
    "DELETE FROM dashboard_tokens WHERE session_id = ANY($1)";
pub(super) const DELETE_DASHBOARD_CODES_OF: &str =
    "DELETE FROM dashboard_codes WHERE session_id = ANY($1)";

impl DashboardRepo for PgStore {
    async fn insert_dashboard_code(&self, code: &DashboardCode) -> StoreResult<()> {
        with_retry!(self, "insert_dashboard_code", |tx| {
            // The session's row first, as making and ending its tokens do
            // (DB-27 (4)): two codes made at once count each other, so that
            // the limit of unused codes holds under load.
            let locked = tx
                .guard_ids(sql(super::sessions::LOCK_SESSION).bind(code.session_id.to_string()))
                .await?;
            if locked.is_some_and(|ids| ids.is_empty()) {
                return Ok(End::Rollback(()));
            }
            tx.execute(
                sql(
                    "INSERT INTO dashboard_codes (id, created_at, updated_at, revision,
                        code_hash, challenge_hash, session_id, expires_at, used_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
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
            )
            .await?;
            // The session keeps the newest few unused codes; the oldest go.
            tx.execute(
                sql("DELETE FROM dashboard_codes
                     WHERE session_id = $1 AND used_at IS NULL AND id NOT IN
                       (SELECT id FROM dashboard_codes WHERE session_id = $1 AND used_at IS NULL
                        ORDER BY created_at DESC, id DESC LIMIT $2)")
                .bind(code.session_id.to_string())
                .bind(MAX_UNUSED_DASHBOARD_CODES),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn use_dashboard_code(
        &self,
        code_hash: &str,
        now: Millis,
    ) -> StoreResult<Option<DashboardCode>> {
        with_retry!(self, "use_dashboard_code", |tx| {
            let used = tx
                .optional(sql(USE_DASHBOARD_CODE).bind(now).bind(code_hash), code_from)
                .await?;
            Ok(End::Commit(used))
        })
    }

    async fn issue_dashboard_token(
        &self,
        token: &Token,
        session: SessionId,
        replaces: Option<TokenId>,
        now: Millis,
    ) -> StoreResult<DashboardIssue> {
        let scopes = serde_json::to_string(&token.scopes).expect("scopes serialise to JSON");
        with_retry!(self, "issue_dashboard_token", |tx| {
            // The session's row first, as ending its tokens takes it: a
            // token is made before the ending or not at all (DB-25 (2)).
            let locked = tx
                .guard_ids(sql(super::sessions::LOCK_SESSION).bind(session.to_string()))
                .await?;
            if locked.is_some_and(|ids| ids.is_empty()) {
                return Ok(End::Rollback(DashboardIssue::NotCurrent));
            }
            if let Some(old) = replaces {
                let replaced = tx
                    .execute(
                        sql(REPLACE_DASHBOARD_TOKEN)
                            .bind(now)
                            .bind(old.to_string())
                            .bind(session.to_string()),
                    )
                    .await?;
                if replaced == 0 {
                    return Ok(End::Rollback(DashboardIssue::NotCurrent));
                }
            }
            tx.execute(
                sql(
                    "INSERT INTO tokens (id, created_at, updated_at, revision, user_id, hash,
                        scopes, expires_at, last_used_at, label, interactive, signed_in_at, form)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
                )
                .bind(token.id.to_string())
                .bind(token.created_at)
                .bind(token.updated_at)
                .bind(token.revision)
                .bind(token.user_id.to_string())
                .bind(&token.hash)
                .bind(&scopes)
                .bind(token.expires_at)
                .bind(token.last_used_at)
                .bind(&token.label)
                .bind(token.interactive)
                .bind(token.signed_in_at)
                .bind(token.form.as_str()),
            )
            .await?;
            tx.execute(
                sql(
                    "INSERT INTO dashboard_tokens (token_id, session_id, created_at, replaced_at)
                     VALUES ($1, $2, $3, NULL)",
                )
                .bind(token.id.to_string())
                .bind(session.to_string())
                .bind(now),
            )
            .await?;
            Ok(End::Commit(DashboardIssue::Issued))
        })
    }

    async fn dashboard_binding(&self, token: TokenId) -> StoreResult<Option<DashboardBinding>> {
        self.fetch_opt(
            sql("SELECT * FROM dashboard_tokens WHERE token_id = $1").bind(token.to_string()),
            binding_from,
        )
        .await
    }

    async fn end_dashboard_tokens(&self, session: SessionId) -> StoreResult<u64> {
        let ids = vec![session.to_string()];
        with_retry!(self, "end_dashboard_tokens", |tx| {
            // The session's row first (DB-25 (2)): a token being made for
            // it finishes before this, or finds the session locked and
            // waits, and is not made if the session is gone.
            tx.guard_ids(sql(super::sessions::LOCK_SESSION).bind(session.to_string()))
                .await?;
            let ended = tx
                .execute(sql(DELETE_DASHBOARD_TOKENS_OF).bind(&ids))
                .await?;
            tx.execute(sql(DELETE_DASHBOARD_BINDINGS_OF).bind(&ids))
                .await?;
            Ok(End::Commit(ended))
        })
    }

    async fn delete_expired_dashboard(&self, now: Millis) -> StoreResult<u64> {
        with_retry!(self, "delete_expired_dashboard", |tx| {
            let codes = tx
                .execute(sql("DELETE FROM dashboard_codes WHERE expires_at <= $1").bind(now))
                .await?;
            let bindings = tx
                .execute(sql(
                    "DELETE FROM dashboard_tokens WHERE token_id NOT IN (SELECT id FROM tokens)",
                ))
                .await?;
            Ok(End::Commit(codes + bindings))
        })
    }
}
