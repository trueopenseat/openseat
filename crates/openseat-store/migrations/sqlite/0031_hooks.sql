-- Migration 31: the hooks of a space and its notification (webhooks, W1;
-- design `webhooks.md`, §10).
--
-- Number 30 is taken by another piece that is not merged yet; the numbers
-- only have to rise, so this one is 31. The PostgreSQL twin of this file has
-- the same number and is its translation (the test
-- `migration_31_is_sqlite_s_translated`).
--
-- By the rules for migrations that run beside serving members (C105): new
-- tables and their indexes, and columns that are nullable or have a
-- constant default, which are added without rewriting a table. Nothing is
-- rebuilt. A member of the release before, writing beside this migration,
-- leaves the new columns as they are: NULL says "no hook", "no mark".

-- A space's hooks: `run` (a token in the address) or `git` (a push hook).
-- `created_by` is not a reference: the hook outlives the account, and a
-- call is refused while its creator may not start runs (C4).
-- A run hook stores the SHA-256 of its secret only; a push hook stores
-- its secret sealed, bound to this row, because an HMAC needs it.
-- `window_hour` and `window_count` are the hourly count of calls (C6),
-- `expiring_told` whether `hook.expiring` was recorded (C33).
CREATE TABLE space_hooks (
    id TEXT PRIMARY KEY NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    kind TEXT NOT NULL CHECK (kind IN ('run', 'git')),
    label TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    created_by TEXT NOT NULL,
    expires_at INTEGER,
    secret_hash TEXT,
    secret_key_id TEXT,
    secret_ciphertext BLOB,
    params TEXT,
    variant TEXT,
    window_hour INTEGER NOT NULL DEFAULT 0,
    window_count INTEGER NOT NULL DEFAULT 0,
    last_called_at INTEGER,
    last_outcome TEXT,
    expiring_told INTEGER NOT NULL DEFAULT 0,
    CHECK ((kind = 'run' AND secret_hash IS NOT NULL AND secret_ciphertext IS NULL)
        OR (kind = 'git' AND secret_hash IS NULL AND secret_ciphertext IS NOT NULL))
) STRICT;
CREATE UNIQUE INDEX space_hooks_secret_hash ON space_hooks (secret_hash);
CREATE INDEX space_hooks_space_id ON space_hooks (space_id);
CREATE UNIQUE INDEX space_hooks_one_git ON space_hooks (space_id) WHERE kind = 'git';

-- The hook a run came through. Not a reference: the hook may be removed
-- before the run's record is pruned.
ALTER TABLE runs ADD COLUMN hook_id TEXT;

-- A push hook's request for an early poll, and when the last one was
-- made: an early poll at most once a minute per source (C7, C26).
-- Neither is part of what `sources.revision` covers: the statements that
-- write them never change it (C23).
ALTER TABLE sources ADD COLUMN poll_requested_at INTEGER;
ALTER TABLE sources ADD COLUMN early_polled_at INTEGER;

-- A space's notification. The address and the signing secret are sealed,
-- each bound to this row and its column. `host` is kept in the clear to
-- be shown. `set_by` is not a reference.
CREATE TABLE space_notify (
    space_id TEXT PRIMARY KEY NOT NULL REFERENCES spaces (id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    host TEXT NOT NULL,
    url_key_id TEXT NOT NULL,
    url_ciphertext BLOB NOT NULL,
    secret_key_id TEXT NOT NULL,
    secret_ciphertext BLOB NOT NULL,
    on_what TEXT NOT NULL CHECK (on_what IN ('failure', 'always')),
    set_by TEXT,
    owner_id TEXT NOT NULL,
    suspended TEXT,
    failures INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL DEFAULT 0,
    dead INTEGER NOT NULL DEFAULT 0,
    delivered_once INTEGER NOT NULL DEFAULT 0,
    last_outcome TEXT,
    last_outcome_at INTEGER,
    given_up INTEGER NOT NULL DEFAULT 0,
    dropped INTEGER NOT NULL DEFAULT 0,
    told_hour INTEGER NOT NULL DEFAULT 0
) STRICT;
-- `owner_id` is the space's owner when the row was set, kept to count the
-- owner's cap (C29); a change of owner suspends the row (C30) and
-- `suspended` holds the reason. `failures`, `next_attempt_at` and `dead`
-- are the space's wait: retries are by space, not by row (C15, C29).
-- `delivered_once` is 1 once the receiver has answered `2xx`: the space is
-- then proven while `failures` is 0.
CREATE INDEX space_notify_next_attempt_at ON space_notify (next_attempt_at);
CREATE INDEX space_notify_owner_id ON space_notify (owner_id);

-- Notifications still to be sent, written in the same update as the end
-- they report. `payload` is the body, made then (C13). The row's id is the
-- delivery id. Rows are deleted when delivered or given up.
CREATE TABLE notify_outbox (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    event TEXT NOT NULL,
    payload TEXT NOT NULL,
    attempts INTEGER NOT NULL
) STRICT;
CREATE INDEX notify_outbox_space_id_created_at ON notify_outbox (space_id, created_at);
CREATE INDEX notify_outbox_created_at ON notify_outbox (created_at);
