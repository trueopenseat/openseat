//! `sessions`, `content_sessions` and `auth_codes`.

use super::tx::End;
use super::{PgStore, Query, get, parsed, parsed_opt, repeated_insert, sql};
use crate::model::{AuthCode, ContentSession, Millis, Session, SessionAddress};
use crate::repo::{SessionRepo, StoreResult};
use openseat_types::id::{SessionId, SpaceId, UserId};
use sqlx::postgres::PgRow;

/// The guards of the deletes of sessions: the sessions to delete, locked
/// in id order, so that no content session or code can be inserted for
/// one of them meanwhile (M-3). Only the sessions they lock are deleted.
pub(crate) const LOCK_SESSION: &str =
    "SELECT id FROM sessions WHERE id = $1 ORDER BY id FOR UPDATE";
pub(crate) const LOCK_SESSIONS_OF_USER: &str = "SELECT id FROM sessions
    WHERE user_id = $1 AND ($2::text IS NULL OR id <> $2) ORDER BY id FOR UPDATE";
pub(crate) const LOCK_EXPIRED_SESSIONS: &str =
    "SELECT id FROM sessions WHERE expires_at <= $1 ORDER BY id FOR UPDATE";

const ONE_SESSION: &str = "SELECT id FROM sessions WHERE id = $1";
const SESSIONS_OF_USER: &str =
    "SELECT id FROM sessions WHERE user_id = $1 AND ($2::text IS NULL OR id <> $2)";
const EXPIRED_SESSIONS: &str = "SELECT id FROM sessions WHERE expires_at <= $1";

const SESSION: &str = "SELECT * FROM sessions WHERE id = $1";

fn session_from(row: &PgRow) -> StoreResult<Session> {
    Ok(Session {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        user_id: parsed(row, "user_id")?,
        value_hash: get(row, "value_hash")?,
        expires_at: get(row, "expires_at")?,
        last_seen_at: get(row, "last_seen_at")?,
        signed_in_at: get(row, "signed_in_at")?,
        not_after: get(row, "not_after")?,
    })
}

fn content_session_from(row: &PgRow) -> StoreResult<ContentSession> {
    Ok(ContentSession {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        session_id: parsed(row, "session_id")?,
        at: match (parsed_opt(row, "space_id")?, parsed_opt(row, "address_id")?) {
            (Some(space_id), Some(address_id)) => Some(SessionAddress {
                space_id,
                address_id,
            }),
            _ => None,
        },
        value_hash: get(row, "value_hash")?,
        expires_at: get(row, "expires_at")?,
    })
}

fn auth_code_from(row: &PgRow) -> StoreResult<AuthCode> {
    Ok(AuthCode {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        code_hash: get(row, "code_hash")?,
        state_hash: get(row, "state_hash")?,
        session_id: parsed(row, "session_id")?,
        space_id: parsed(row, "space_id")?,
        address_id: parsed_opt(row, "address_id")?,
        expires_at: get(row, "expires_at")?,
        used_at: get(row, "used_at")?,
    })
}

fn id_from(row: &PgRow) -> StoreResult<String> {
    get(row, "id")
}

/// The statement that inserts a session, unless its id is taken.
pub(super) fn insert_session(session: &Session) -> Query<'_> {
    sql(
        "INSERT INTO sessions (id, created_at, updated_at, revision, user_id, value_hash,
            expires_at, last_seen_at, signed_in_at, not_after)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(session.id.to_string())
    .bind(session.created_at)
    .bind(session.updated_at)
    .bind(session.revision)
    .bind(session.user_id.to_string())
    .bind(&session.value_hash)
    .bind(session.expires_at)
    .bind(session.last_seen_at)
    .bind(session.signed_in_at)
    .bind(session.not_after)
}

pub(super) async fn session_in(
    tx: &mut super::tx::Tx<'_>,
    id: SessionId,
) -> super::tx::TxResult<Option<Session>> {
    tx.optional(sql(SESSION).bind(id.to_string()), session_from)
        .await
}

/// Which sessions a delete removes.
enum Sessions {
    One(SessionId),
    OfUser(UserId, Option<SessionId>),
    Expired(Millis),
}

impl Sessions {
    /// The statements that lock and that list the sessions.
    fn statements(&self) -> (&'static str, &'static str) {
        match self {
            Sessions::One(_) => (LOCK_SESSION, ONE_SESSION),
            Sessions::OfUser(..) => (LOCK_SESSIONS_OF_USER, SESSIONS_OF_USER),
            Sessions::Expired(_) => (LOCK_EXPIRED_SESSIONS, EXPIRED_SESSIONS),
        }
    }

    fn bind<'q>(&self, query: Query<'q>) -> Query<'q> {
        match self {
            Sessions::One(id) => query.bind(id.to_string()),
            Sessions::OfUser(user, keep) => query
                .bind(user.to_string())
                .bind(keep.map(|k| k.to_string())),
            Sessions::Expired(now) => query.bind(*now),
        }
    }
}

const DELETE_CODES_OF: &str = "DELETE FROM auth_codes WHERE session_id = ANY($1)";
const DELETE_CONTENT_SESSIONS_OF: &str = "DELETE FROM content_sessions WHERE session_id = ANY($1)";
const DELETE_SESSIONS: &str = "DELETE FROM sessions WHERE id = ANY($1)";

macro_rules! delete_sessions {
    ($store:expr, $method:literal, $which:expr) => {{
        let which = $which;
        let (lock, list) = which.statements();
        with_retry!($store, $method, |tx| {
            let locked = tx.guard_ids(which.bind(sql(lock))).await?;
            let mut ids: Vec<String> = tx.all(which.bind(sql(list)), id_from).await?;
            // A session the list sees but the guard did not lock came
            // after the guard, and stays: nothing holds it back from a
            // content session or a code being inserted for it.
            if let Some(locked) = locked {
                ids.retain(|id| locked.contains(id));
            }
            tx.execute(sql(DELETE_CODES_OF).bind(&ids)).await?;
            tx.execute(sql(DELETE_CONTENT_SESSIONS_OF).bind(&ids))
                .await?;
            // The dashboard's tokens end with their session. After the
            // statements the races of the tests pause between.
            tx.execute(sql(super::dashboard::DELETE_DASHBOARD_TOKENS_OF).bind(&ids))
                .await?;
            tx.execute(sql(super::dashboard::DELETE_DASHBOARD_BINDINGS_OF).bind(&ids))
                .await?;
            tx.execute(sql(super::dashboard::DELETE_DASHBOARD_CODES_OF).bind(&ids))
                .await?;
            tx.execute(sql(super::reviews::DELETE_REVIEWS_OF).bind(&ids))
                .await?;
            tx.execute(sql(super::reviews::DELETE_REVIEW_PROOFS_OF).bind(&ids))
                .await?;
            let deleted = tx.execute(sql(DELETE_SESSIONS).bind(&ids)).await?;
            Ok(End::Commit(deleted))
        })
    }};
}

impl SessionRepo for PgStore {
    async fn insert_session(&self, session: &Session) -> StoreResult<()> {
        with_retry!(self, "insert_session", |tx| {
            if tx.execute(insert_session(session)).await? == 0 {
                let stored = session_in(tx, session.id).await?;
                return Ok(End::Commit(repeated_insert(stored, session)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        self.fetch_opt(sql(SESSION).bind(id.to_string()), session_from)
            .await
    }

    async fn sessions_of_user(&self, user: UserId) -> StoreResult<Vec<Session>> {
        self.fetch_list(
            sql("SELECT * FROM sessions WHERE user_id = $1 ORDER BY created_at DESC, id DESC")
                .bind(user.to_string()),
            session_from,
        )
        .await
    }

    async fn session_by_hash(&self, value_hash: &str) -> StoreResult<Option<Session>> {
        self.fetch_opt(
            sql("SELECT * FROM sessions WHERE value_hash = $1").bind(value_hash),
            session_from,
        )
        .await
    }

    async fn touch_session(
        &self,
        id: SessionId,
        last_seen_at: Millis,
        expires_at: Millis,
    ) -> StoreResult<()> {
        // A touch that arrives late changes nothing, so that the row always
        // holds the last use and the expiry that belongs to it.
        with_retry!(self, "touch_session", |tx| {
            tx.execute(
                sql("UPDATE sessions SET last_seen_at = $1, expires_at = $2
                     WHERE id = $3 AND last_seen_at <= $1")
                .bind(last_seen_at)
                .bind(expires_at)
                .bind(id.to_string()),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn prove_session(&self, id: SessionId, user: UserId, at: Millis) -> StoreResult<bool> {
        // The time only moves forward: of two proofs that arrive out of
        // order, the later one stays.
        with_retry!(self, "prove_session", |tx| {
            let matched = tx
                .execute(
                    sql("UPDATE sessions SET signed_in_at = GREATEST(COALESCE(signed_in_at, $1), $1)
                         WHERE id = $2 AND user_id = $3")
                    .bind(at)
                    .bind(id.to_string())
                    .bind(user.to_string()),
                )
                .await?;
            Ok(End::Commit(matched == 1))
        })
    }

    async fn delete_session(&self, id: SessionId) -> StoreResult<()> {
        delete_sessions!(self, "delete_session", Sessions::One(id))?;
        Ok(())
    }

    async fn delete_sessions_of_user(
        &self,
        user: UserId,
        keep: Option<SessionId>,
    ) -> StoreResult<u64> {
        delete_sessions!(
            self,
            "delete_sessions_of_user",
            Sessions::OfUser(user, keep)
        )
    }

    async fn delete_expired_sessions(&self, now: Millis) -> StoreResult<u64> {
        delete_sessions!(self, "delete_expired_sessions", Sessions::Expired(now))
    }

    async fn insert_content_session(&self, session: &ContentSession) -> StoreResult<()> {
        with_retry!(self, "insert_content_session", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO content_sessions (id, created_at, updated_at, revision,
                        session_id, space_id, address_id, value_hash, expires_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                     ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(session.id.to_string())
                    .bind(session.created_at)
                    .bind(session.updated_at)
                    .bind(session.revision)
                    .bind(session.session_id.to_string())
                    .bind(session.at.map(|at| at.space_id.to_string()))
                    .bind(session.at.map(|at| at.address_id.to_string()))
                    .bind(&session.value_hash)
                    .bind(session.expires_at),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(
                        sql("SELECT * FROM content_sessions WHERE id = $1")
                            .bind(session.id.to_string()),
                        content_session_from,
                    )
                    .await?;
                return Ok(End::Commit(repeated_insert(stored, session)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn content_session_by_hash(
        &self,
        value_hash: &str,
    ) -> StoreResult<Option<ContentSession>> {
        self.fetch_opt(
            sql("SELECT * FROM content_sessions WHERE value_hash = $1").bind(value_hash),
            content_session_from,
        )
        .await
    }

    async fn content_session(
        &self,
        id: crate::model::ContentSessionId,
    ) -> StoreResult<Option<ContentSession>> {
        self.fetch_opt(
            sql("SELECT * FROM content_sessions WHERE id = $1").bind(id.to_string()),
            content_session_from,
        )
        .await
    }

    async fn delete_content_sessions_of_space(&self, space: SpaceId) -> StoreResult<u64> {
        with_retry!(self, "delete_content_sessions_of_space", |tx| {
            let n = tx
                .execute(
                    sql("DELETE FROM content_sessions WHERE space_id = $1").bind(space.to_string()),
                )
                .await?;
            Ok(End::Commit(n))
        })
    }

    async fn delete_expired_content_sessions(&self, now: Millis) -> StoreResult<u64> {
        with_retry!(self, "delete_expired_content_sessions", |tx| {
            let n = tx
                .execute(sql("DELETE FROM content_sessions WHERE expires_at <= $1").bind(now))
                .await?;
            Ok(End::Commit(n))
        })
    }

    async fn insert_auth_code(&self, code: &AuthCode) -> StoreResult<()> {
        with_retry!(self, "insert_auth_code", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO auth_codes (id, created_at, updated_at, revision, code_hash,
                        state_hash, session_id, space_id, address_id, expires_at, used_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                     ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(code.id.to_string())
                    .bind(code.created_at)
                    .bind(code.updated_at)
                    .bind(code.revision)
                    .bind(&code.code_hash)
                    .bind(&code.state_hash)
                    .bind(code.session_id.to_string())
                    .bind(code.space_id.to_string())
                    .bind(code.address_id.map(|a| a.to_string()))
                    .bind(code.expires_at)
                    .bind(code.used_at),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(
                        sql("SELECT * FROM auth_codes WHERE id = $1").bind(code.id.to_string()),
                        auth_code_from,
                    )
                    .await?;
                return Ok(End::Commit(repeated_insert(stored, code)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn auth_code_by_hash(&self, code_hash: &str) -> StoreResult<Option<AuthCode>> {
        self.fetch_opt(
            sql("SELECT * FROM auth_codes WHERE code_hash = $1").bind(code_hash),
            auth_code_from,
        )
        .await
    }

    async fn use_auth_code(&self, code_hash: &str, now: Millis) -> StoreResult<Option<AuthCode>> {
        // One statement decides who uses the code: it changes the row only
        // while the code is unused, so a second caller changes nothing.
        with_retry!(self, "use_auth_code", |tx| {
            let used = tx
                .optional(sql(USE_AUTH_CODE).bind(now).bind(code_hash), auth_code_from)
                .await?;
            Ok(End::Commit(used))
        })
    }

    async fn delete_expired_auth_codes(&self, now: Millis) -> StoreResult<u64> {
        with_retry!(self, "delete_expired_auth_codes", |tx| {
            let n = tx
                .execute(sql("DELETE FROM auth_codes WHERE expires_at <= $1").bind(now))
                .await?;
            Ok(End::Commit(n))
        })
    }
}

/// The statement that decides `use_auth_code` (kind R).
pub(crate) const USE_AUTH_CODE: &str =
    "UPDATE auth_codes SET used_at = $1, updated_at = $1, revision = revision + 1
     WHERE code_hash = $2 AND used_at IS NULL AND expires_at > $1
     RETURNING *";
