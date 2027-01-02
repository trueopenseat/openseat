//! `sessions`, `content_sessions` and `auth_codes`.

use super::{
    Query, SqliteStore, built, execute, fetch_opt, get, map_error, parsed, parsed_opt,
    repeated_insert,
};
use crate::model::{AuthCode, ContentSession, Millis, Session, SessionAddress};
use crate::repo::{SessionRepo, StoreResult};
use openseat_types::id::{SessionId, SpaceId, UserId};
use sqlx::sqlite::SqliteRow;

fn session_from(row: &SqliteRow) -> StoreResult<Session> {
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

fn content_session_from(row: &SqliteRow) -> StoreResult<ContentSession> {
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

fn auth_code_from(row: &SqliteRow) -> StoreResult<AuthCode> {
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

/// The statement that inserts a session, unless its id is taken.
pub(super) fn insert_session(session: &Session) -> Query<'_> {
    sqlx::query(
        "INSERT INTO sessions (id, created_at, updated_at, revision, user_id, value_hash,
            expires_at, last_seen_at, signed_in_at, not_after)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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

/// Which sessions a delete removes.
enum Sessions {
    One(SessionId),
    OfUser(UserId, Option<SessionId>),
    Expired(Millis),
}

impl Sessions {
    /// The condition on `sessions` that selects them.
    fn condition(&self) -> &'static str {
        match self {
            Sessions::One(_) => "id = ?1",
            Sessions::OfUser(..) => "user_id = ?1 AND (?2 IS NULL OR id <> ?2)",
            Sessions::Expired(_) => "expires_at <= ?1",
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

impl SqliteStore {
    /// Deletes sessions with the rows that refer to them. Returns how many
    /// sessions.
    async fn delete_sessions(&self, which: Sessions) -> StoreResult<u64> {
        let condition = which.condition();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        // The dashboard's tokens end with their session, in the same step.
        for sql in [
            "DELETE FROM tokens WHERE id IN (SELECT token_id FROM dashboard_tokens
                WHERE session_id IN (SELECT id FROM sessions WHERE {condition}))",
            "DELETE FROM dashboard_tokens
                WHERE session_id IN (SELECT id FROM sessions WHERE {condition})",
        ] {
            let sql = built(sql, &[("{condition}", condition)]);
            execute(which.bind(sqlx::query(sql)), &mut *tx).await?;
        }
        for table in [
            "auth_codes",
            "content_sessions",
            "dashboard_codes",
            "reviews",
            "review_proofs",
        ] {
            let sql = built(
                "DELETE FROM {table}
                 WHERE session_id IN (SELECT id FROM sessions WHERE {condition})",
                &[("{table}", table), ("{condition}", condition)],
            );
            execute(which.bind(sqlx::query(sql)), &mut *tx).await?;
        }
        let sql = built(
            "DELETE FROM sessions WHERE {condition}",
            &[("{condition}", condition)],
        );
        let deleted = execute(which.bind(sqlx::query(sql)), &mut *tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(deleted)
    }

    async fn session_on(
        &self,
        pool: &sqlx::SqlitePool,
        id: SessionId,
    ) -> StoreResult<Option<Session>> {
        fetch_opt(
            sqlx::query("SELECT * FROM sessions WHERE id = ?").bind(id.to_string()),
            pool,
            session_from,
        )
        .await
    }
}

impl SessionRepo for SqliteStore {
    async fn insert_session(&self, session: &Session) -> StoreResult<()> {
        let changed = execute(insert_session(session), &self.writer).await?;
        if changed == 0 {
            return repeated_insert(self.session_on(&self.writer, session.id).await?, session);
        }
        Ok(())
    }

    async fn session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        self.session_on(&self.readers, id).await
    }

    async fn sessions_of_user(&self, user: UserId) -> StoreResult<Vec<Session>> {
        let rows = sqlx::query(
            "SELECT * FROM sessions WHERE user_id = ? ORDER BY created_at DESC, id DESC",
        )
        .bind(user.to_string())
        .fetch_all(&self.readers)
        .await
        .map_err(map_error)?;
        rows.iter().map(session_from).collect()
    }

    async fn session_by_hash(&self, value_hash: &str) -> StoreResult<Option<Session>> {
        fetch_opt(
            sqlx::query("SELECT * FROM sessions WHERE value_hash = ?").bind(value_hash),
            &self.readers,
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
        execute(
            sqlx::query(
                "UPDATE sessions SET last_seen_at = ?1, expires_at = ?2
                 WHERE id = ?3 AND last_seen_at <= ?1",
            )
            .bind(last_seen_at)
            .bind(expires_at)
            .bind(id.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn prove_session(&self, id: SessionId, user: UserId, at: Millis) -> StoreResult<bool> {
        // The time only moves forward: of two proofs that arrive out of
        // order, the later one stays.
        let matched = execute(
            sqlx::query(
                "UPDATE sessions SET signed_in_at = max(coalesce(signed_in_at, ?1), ?1)
                 WHERE id = ?2 AND user_id = ?3",
            )
            .bind(at)
            .bind(id.to_string())
            .bind(user.to_string()),
            &self.writer,
        )
        .await?;
        Ok(matched == 1)
    }

    async fn delete_session(&self, id: SessionId) -> StoreResult<()> {
        self.delete_sessions(Sessions::One(id)).await?;
        Ok(())
    }

    async fn delete_sessions_of_user(
        &self,
        user: UserId,
        keep: Option<SessionId>,
    ) -> StoreResult<u64> {
        self.delete_sessions(Sessions::OfUser(user, keep)).await
    }

    async fn delete_expired_sessions(&self, now: Millis) -> StoreResult<u64> {
        self.delete_sessions(Sessions::Expired(now)).await
    }

    async fn insert_content_session(&self, session: &ContentSession) -> StoreResult<()> {
        let changed = execute(
            sqlx::query(
                "INSERT INTO content_sessions (id, created_at, updated_at, revision, session_id,
                    space_id, address_id, value_hash, expires_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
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
            &self.writer,
        )
        .await?;
        if changed == 0 {
            let stored = fetch_opt(
                sqlx::query("SELECT * FROM content_sessions WHERE id = ?")
                    .bind(session.id.to_string()),
                &self.writer,
                content_session_from,
            )
            .await?;
            return repeated_insert(stored, session);
        }
        Ok(())
    }

    async fn content_session_by_hash(
        &self,
        value_hash: &str,
    ) -> StoreResult<Option<ContentSession>> {
        fetch_opt(
            sqlx::query("SELECT * FROM content_sessions WHERE value_hash = ?").bind(value_hash),
            &self.readers,
            content_session_from,
        )
        .await
    }

    async fn content_session(
        &self,
        id: crate::model::ContentSessionId,
    ) -> StoreResult<Option<ContentSession>> {
        fetch_opt(
            sqlx::query("SELECT * FROM content_sessions WHERE id = ?").bind(id.to_string()),
            &self.readers,
            content_session_from,
        )
        .await
    }

    async fn delete_content_sessions_of_space(&self, space: SpaceId) -> StoreResult<u64> {
        execute(
            sqlx::query("DELETE FROM content_sessions WHERE space_id = ?").bind(space.to_string()),
            &self.writer,
        )
        .await
    }

    async fn delete_expired_content_sessions(&self, now: Millis) -> StoreResult<u64> {
        execute(
            sqlx::query("DELETE FROM content_sessions WHERE expires_at <= ?").bind(now),
            &self.writer,
        )
        .await
    }

    async fn insert_auth_code(&self, code: &AuthCode) -> StoreResult<()> {
        let changed = execute(
            sqlx::query(
                "INSERT INTO auth_codes (id, created_at, updated_at, revision, code_hash,
                    state_hash, session_id, space_id, address_id, expires_at, used_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
            &self.writer,
        )
        .await?;
        if changed == 0 {
            let stored = fetch_opt(
                sqlx::query("SELECT * FROM auth_codes WHERE id = ?").bind(code.id.to_string()),
                &self.writer,
                auth_code_from,
            )
            .await?;
            return repeated_insert(stored, code);
        }
        Ok(())
    }

    async fn auth_code_by_hash(&self, code_hash: &str) -> StoreResult<Option<AuthCode>> {
        fetch_opt(
            sqlx::query("SELECT * FROM auth_codes WHERE code_hash = ?").bind(code_hash),
            &self.readers,
            auth_code_from,
        )
        .await
    }

    async fn use_auth_code(&self, code_hash: &str, now: Millis) -> StoreResult<Option<AuthCode>> {
        // One statement decides who uses the code: it changes the row only
        // while the code is unused, so a second caller changes nothing.
        fetch_opt(
            sqlx::query(
                "UPDATE auth_codes SET used_at = ?1, updated_at = ?1, revision = revision + 1
                 WHERE code_hash = ?2 AND used_at IS NULL AND expires_at > ?1
                 RETURNING *",
            )
            .bind(now)
            .bind(code_hash),
            &self.writer,
            auth_code_from,
        )
        .await
    }

    async fn delete_expired_auth_codes(&self, now: Millis) -> StoreResult<u64> {
        execute(
            sqlx::query("DELETE FROM auth_codes WHERE expires_at <= ?").bind(now),
            &self.writer,
        )
        .await
    }
}
