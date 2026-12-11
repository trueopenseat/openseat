//! `reviews`: changes prepared for a person to read and agree to.

use super::{SqliteStore, execute, fetch_opt, get, parsed};
use crate::model::{Millis, Review};
use crate::repo::{ReviewRepo, StoreResult};
use openseat_types::id::{SessionId, UserId};
use sqlx::sqlite::SqliteRow;

fn from_row(row: &SqliteRow) -> StoreResult<Review> {
    Ok(Review {
        id: get(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        session_id: parsed(row, "session_id")?,
        user_id: parsed(row, "user_id")?,
        space_id: parsed(row, "space_id")?,
        space_name: get(row, "space_name")?,
        space_revision: get(row, "space_revision")?,
        return_to: get(row, "return_to")?,
        changes: get(row, "changes")?,
        from_addr: get(row, "from_addr")?,
        expires_at: get(row, "expires_at")?,
        used_at: get(row, "used_at")?,
        outcome: get(row, "outcome")?,
    })
}

impl ReviewRepo for SqliteStore {
    async fn insert_review(
        &self,
        review: &Review,
        max_waiting: i64,
        now: Millis,
    ) -> StoreResult<bool> {
        // One statement counts and stores.
        let stored = execute(
            sqlx::query(
                "INSERT INTO reviews (id, created_at, updated_at, revision, session_id, user_id,
                    space_id, space_name, space_revision, return_to, changes, from_addr,
                    expires_at, used_at, outcome)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15
                 WHERE (SELECT count(*) FROM reviews
                        WHERE session_id = ?5 AND used_at IS NULL AND expires_at > ?16) < ?17",
            )
            .bind(&review.id)
            .bind(review.created_at)
            .bind(review.updated_at)
            .bind(review.revision)
            .bind(review.session_id.to_string())
            .bind(review.user_id.to_string())
            .bind(review.space_id.to_string())
            .bind(&review.space_name)
            .bind(review.space_revision)
            .bind(&review.return_to)
            .bind(&review.changes)
            .bind(&review.from_addr)
            .bind(review.expires_at)
            .bind(review.used_at)
            .bind(&review.outcome)
            .bind(now)
            .bind(max_waiting),
            &self.writer,
        )
        .await?;
        Ok(stored == 1)
    }

    async fn review(&self, id: &str) -> StoreResult<Option<Review>> {
        fetch_opt(
            sqlx::query("SELECT * FROM reviews WHERE id = ?").bind(id),
            &self.readers,
            from_row,
        )
        .await
    }

    async fn use_review(
        &self,
        id: &str,
        session: SessionId,
        now: Millis,
    ) -> StoreResult<Option<Review>> {
        // One statement decides who uses the review.
        fetch_opt(
            sqlx::query(
                "UPDATE reviews SET used_at = ?1, updated_at = ?1, revision = revision + 1
                 WHERE id = ?2 AND session_id = ?3 AND used_at IS NULL AND expires_at > ?1
                 RETURNING *",
            )
            .bind(now)
            .bind(id)
            .bind(session.to_string()),
            &self.writer,
            from_row,
        )
        .await
    }

    async fn finish_review(&self, id: &str, outcome: &str, now: Millis) -> StoreResult<()> {
        execute(
            sqlx::query(
                "UPDATE reviews SET outcome = ?1, changes = '[]', updated_at = ?2, revision = revision + 1
                 WHERE id = ?3",
            )
            .bind(outcome)
            .bind(now)
            .bind(id),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn prove_review(
        &self,
        id: &str,
        session: SessionId,
        user: UserId,
        now: Millis,
    ) -> StoreResult<bool> {
        // One statement: only a review that waits, of this session and this
        // user, takes a proof; a later proof replaces an earlier one.
        let made = execute(
            sqlx::query(
                "INSERT INTO review_proofs (review_id, session_id, user_id, proved_at)
                 SELECT id, session_id, user_id, ?1 FROM reviews
                 WHERE id = ?2 AND session_id = ?3 AND user_id = ?4
                   AND used_at IS NULL AND expires_at > ?1
                 ON CONFLICT (review_id) DO UPDATE SET proved_at = excluded.proved_at",
            )
            .bind(now)
            .bind(id)
            .bind(session.to_string())
            .bind(user.to_string()),
            &self.writer,
        )
        .await?;
        Ok(made == 1)
    }

    async fn review_proof(
        &self,
        id: &str,
        session: SessionId,
        user: UserId,
    ) -> StoreResult<Option<Millis>> {
        fetch_opt(
            sqlx::query(
                "SELECT proved_at FROM review_proofs
                 WHERE review_id = ? AND session_id = ? AND user_id = ?",
            )
            .bind(id)
            .bind(session.to_string())
            .bind(user.to_string()),
            &self.readers,
            |row| get(row, "proved_at"),
        )
        .await
    }

    async fn empty_expired_reviews(&self, now: Millis) -> StoreResult<u64> {
        execute(
            sqlx::query(
                "UPDATE reviews SET changes = '[]'
                 WHERE used_at IS NULL AND expires_at <= ? AND changes <> '[]'",
            )
            .bind(now),
            &self.writer,
        )
        .await
    }

    async fn empty_running_reviews(&self) -> StoreResult<u64> {
        execute(
            sqlx::query(
                "UPDATE reviews SET changes = '[]'
                 WHERE used_at IS NOT NULL AND outcome IS NULL AND changes <> '[]'",
            ),
            &self.writer,
        )
        .await
    }

    async fn delete_expired_reviews(&self, before: Millis) -> StoreResult<u64> {
        execute(
            sqlx::query(
                "DELETE FROM review_proofs
                 WHERE review_id IN (SELECT id FROM reviews WHERE expires_at <= ?1)
                    OR review_id NOT IN (SELECT id FROM reviews)",
            )
            .bind(before),
            &self.writer,
        )
        .await?;
        execute(
            sqlx::query("DELETE FROM reviews WHERE expires_at <= ?").bind(before),
            &self.writer,
        )
        .await
    }
}
