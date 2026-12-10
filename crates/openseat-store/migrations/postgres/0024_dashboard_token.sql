-- Migration 24 on Postgres: the dashboard's token (D3a2; design
-- `dashboard.md`, §4).
--
-- The twin of `migrations/sqlite/0024_dashboard_token.sql`, which says what
-- the tables are for, translated by the rules of the baseline: texts are
-- `text COLLATE "C"`, integers are `bigint`, and there is no `STRICT`. The
-- number is provisional until merge time (order 032 holds 24 too).
--
-- By the rules for migrations that run beside serving members (C105): only
-- new tables and their indexes are made here.

-- The one-time code of the exchange: the Hub gives it to a browser that
-- holds a sign-in session, with the digest (`challenge_hash`) of a secret
-- that never left the dashboard's page. It is good for a minute and for
-- one use. It dies with its session (deleting a session deletes it).
CREATE TABLE dashboard_codes (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    code_hash text COLLATE "C" NOT NULL,
    challenge_hash text COLLATE "C" NOT NULL,
    session_id text COLLATE "C" NOT NULL,
    expires_at bigint NOT NULL,
    used_at bigint,
    PRIMARY KEY (id),
    UNIQUE (code_hash)
);
CREATE INDEX dashboard_codes_session_id ON dashboard_codes (session_id);

-- What binds a token of the form `dashboard` (a row of `tokens`) to the
-- sign-in session it was issued for. `replaced_at` is set when a renewal
-- replaced the token; a token with it set is never good again. The rows
-- of a session are deleted with the session, together with their tokens.
CREATE TABLE dashboard_tokens (
    token_id text COLLATE "C" NOT NULL,
    session_id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    replaced_at bigint,
    PRIMARY KEY (token_id)
);
CREATE INDEX dashboard_tokens_session_id ON dashboard_tokens (session_id);
