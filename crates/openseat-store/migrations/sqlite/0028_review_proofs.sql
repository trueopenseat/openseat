-- Migration 28: the proof of a strong review (D3a4; design `dashboard.md`, §5,
-- DB-5, DB-24, DB-26).
--
-- It follows migration 27 of the reviews (D3a3). The Postgres twin of this
-- file has the same number and is its translation (the test
-- `migration_28_is_sqlite_s_translated`).
--
-- By the rules for migrations that run beside serving members (C105): only
-- a new table is made here; the table of reviews is not altered.

-- A person signed in again at their provider for ONE review: the proof is
-- the review's, for the same session and the same user, five minutes old at
-- most, and it is not a sign-in of the session (DB-5): nothing about the
-- session or any token changes. A review that is deleted, or a session that
-- ends, takes its proof with it.
CREATE TABLE review_proofs (
    review_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    proved_at INTEGER NOT NULL,
    PRIMARY KEY (review_id)
) STRICT;
CREATE INDEX review_proofs_session_id ON review_proofs (session_id);
