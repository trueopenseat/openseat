-- Migration 25: reviews (D3a3; design `dashboard.md`, §5).
--
-- The number is provisional: it follows migration 24 of the dashboard's
-- token (D3a2), which itself waits for a free number at merge time. Both
-- are taken in order at merge time. The Postgres twin of this file has the
-- same number and is its translation (the test
-- `migration_25_is_sqlite_s_translated`).
--
-- By the rules for migrations that run beside serving members (C105): only
-- a new table and its indexes are made here.

-- A change the dashboard's token may not make, prepared for the person to
-- read and agree to on a page of the Hub's own. It belongs to one sign-in
-- session and dies with it (deleting a session deletes its reviews). It is
-- good for five minutes and used once. `changes` holds the changes as
-- JSON, with the value of each secret sealed. `space_revision` is the
-- revision of the space when the review was prepared: the change is made
-- only if the space still has it. `outcome` is `done` or the code of the
-- error that ended the review.
CREATE TABLE reviews (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    session_id text COLLATE "C" NOT NULL,
    user_id text COLLATE "C" NOT NULL,
    space_id text COLLATE "C" NOT NULL,
    space_name text COLLATE "C" NOT NULL,
    space_revision bigint NOT NULL,
    return_to text COLLATE "C" NOT NULL,
    changes text COLLATE "C" NOT NULL,
    from_addr text COLLATE "C" NOT NULL,
    expires_at bigint NOT NULL,
    used_at bigint,
    outcome text COLLATE "C",
    PRIMARY KEY (id)
);
CREATE INDEX reviews_session_id ON reviews (session_id);
