-- Migration 24: the dashboard's token (D3a2; design `dashboard.md`, §4).
--
-- The number is provisional: order 032 holds 24 on its own branch, and the
-- next free number is taken at merge time. The Postgres twin of this file
-- has the same number and is its translation (the test
-- `migration_24_is_sqlite_s_translated`).
--
-- By the rules for migrations that run beside serving members (C105): only
-- new tables and their indexes are made here.

-- The one-time code of the exchange: the Hub gives it to a browser that
-- holds a sign-in session, with the digest (`challenge_hash`) of a secret
-- that never left the dashboard's page. It is good for a minute and for
-- one use. It dies with its session (deleting a session deletes it).
CREATE TABLE dashboard_codes (
    id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    code_hash TEXT NOT NULL,
    challenge_hash TEXT NOT NULL,
    session_id TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    used_at INTEGER,
    PRIMARY KEY (id),
    UNIQUE (code_hash)
) STRICT;
CREATE INDEX dashboard_codes_session_id ON dashboard_codes (session_id);

-- What binds a token of the form `dashboard` (a row of `tokens`) to the
-- sign-in session it was issued for. `replaced_at` is set when a renewal
-- replaced the token; a token with it set is never good again. The rows
-- of a session are deleted with the session, together with their tokens.
CREATE TABLE dashboard_tokens (
    token_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    replaced_at INTEGER,
    PRIMARY KEY (token_id)
) STRICT;
CREATE INDEX dashboard_tokens_session_id ON dashboard_tokens (session_id);
