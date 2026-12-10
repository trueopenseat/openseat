//! `reviews`: changes prepared for a person to read and agree to.

use super::tx::End;
use super::{PgStore, get, parsed, sql};
use crate::model::{Millis, Review};
use crate::repo::{ReviewRepo, StoreResult};
use openseat_types::id::{SessionId, UserId};
use sqlx::postgres::PgRow;

fn from_row(row: &PgRow) -> StoreResult<Review> {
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

/// The statement that decides `use_review` (kind R).
pub(crate) const USE_REVIEW: &str =
    "UPDATE reviews SET used_at = $1, updated_at = $1, revision = revision + 1
     WHERE id = $2 AND session_id = $3 AND used_at IS NULL AND expires_at > $1
     RETURNING *";

pub(super) const DELETE_REVIEWS_OF: &str = "DELETE FROM reviews WHERE session_id = ANY($1)";
pub(super) const DELETE_REVIEW_PROOFS_OF: &str =
    "DELETE FROM review_proofs WHERE session_id = ANY($1)";

impl ReviewRepo for PgStore {
    async fn insert_review(
        &self,
        review: &Review,
        max_waiting: i64,
        now: Millis,
    ) -> StoreResult<bool> {
        with_retry!(self, "insert_review", |tx| {
            // Two sessions' reviews do not meet; one session's calls are
            // counted under one lock of the session.
            tx.execute(
                sql("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                    .bind(review.session_id.to_string()),
            )
            .await?;
            let stored = tx
                .execute(
                    sql(
                        "INSERT INTO reviews (id, created_at, updated_at, revision, session_id,
                            user_id, space_id, space_name, space_revision, return_to, changes,
                            from_addr, expires_at, used_at, outcome)
                         SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15
                         WHERE (SELECT count(*) FROM reviews
                                WHERE session_id = $5 AND used_at IS NULL AND expires_at > $16)
                               < $17",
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
                )
                .await?;
            Ok(End::Commit(stored == 1))
        })
    }

    async fn review(&self, id: &str) -> StoreResult<Option<Review>> {
        self.fetch_opt(
            sql("SELECT * FROM reviews WHERE id = $1").bind(id),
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
        with_retry!(self, "use_review", |tx| {
            let used = tx
                .optional(
                    sql(USE_REVIEW).bind(now).bind(id).bind(session.to_string()),
                    from_row,
                )
                .await?;
            Ok(End::Commit(used))
        })
    }

    async fn finish_review(&self, id: &str, outcome: &str, now: Millis) -> StoreResult<()> {
        with_retry!(self, "finish_review", |tx| {
            tx.execute(
                sql(
                    "UPDATE reviews SET outcome = $1, changes = '[]', updated_at = $2, revision = revision + 1
                     WHERE id = $3",
                )
                .bind(outcome)
                .bind(now)
                .bind(id),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn prove_review(
        &self,
        id: &str,
        session: SessionId,
        user: UserId,
        now: Millis,
    ) -> StoreResult<bool> {
        with_retry!(self, "prove_review", |tx| {
            let made = tx
                .execute(
                    sql(
                        "INSERT INTO review_proofs (review_id, session_id, user_id, proved_at)
                         SELECT id, session_id, user_id, $1 FROM reviews
                         WHERE id = $2 AND session_id = $3 AND user_id = $4
                           AND used_at IS NULL AND expires_at > $1
                         ON CONFLICT (review_id) DO UPDATE SET proved_at = excluded.proved_at",
                    )
                    .bind(now)
                    .bind(id)
                    .bind(session.to_string())
                    .bind(user.to_string()),
                )
                .await?;
            Ok(End::Commit(made == 1))
        })
    }

    async fn review_proof(
        &self,
        id: &str,
        session: SessionId,
        user: UserId,
    ) -> StoreResult<Option<Millis>> {
        self.fetch_opt(
            sql("SELECT proved_at FROM review_proofs
                 WHERE review_id = $1 AND session_id = $2 AND user_id = $3")
            .bind(id)
            .bind(session.to_string())
            .bind(user.to_string()),
            |row| get(row, "proved_at"),
        )
        .await
    }

    async fn empty_expired_reviews(&self, now: Millis) -> StoreResult<u64> {
        with_retry!(self, "empty_expired_reviews", |tx| {
            let n = tx
                .execute(
                    sql("UPDATE reviews SET changes = '[]'
                         WHERE used_at IS NULL AND expires_at <= $1 AND changes <> '[]'")
                    .bind(now),
                )
                .await?;
            Ok(End::Commit(n))
        })
    }

    async fn empty_running_reviews(&self) -> StoreResult<u64> {
        with_retry!(self, "empty_running_reviews", |tx| {
            let n = tx
                .execute(sql(
                    "UPDATE reviews SET changes = '[]'
                         WHERE used_at IS NOT NULL AND outcome IS NULL AND changes <> '[]'",
                ))
                .await?;
            Ok(End::Commit(n))
        })
    }

    async fn delete_expired_reviews(&self, before: Millis) -> StoreResult<u64> {
        with_retry!(self, "delete_expired_reviews", |tx| {
            tx.execute(
                sql("DELETE FROM review_proofs
                     WHERE review_id IN (SELECT id FROM reviews WHERE expires_at <= $1)
                        OR review_id NOT IN (SELECT id FROM reviews)")
                .bind(before),
            )
            .await?;
            let n = tx
                .execute(sql("DELETE FROM reviews WHERE expires_at <= $1").bind(before))
                .await?;
            Ok(End::Commit(n))
        })
    }
}
