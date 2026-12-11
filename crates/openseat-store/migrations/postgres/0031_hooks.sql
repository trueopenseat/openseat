-- Migration 31 on PostgreSQL: the hooks of a space and its notification
-- (webhooks, W1; design `webhooks.md`, §10).
--
-- The twin of `migrations/sqlite/0031_hooks.sql`, translated: every text is
-- `text COLLATE "C"`, every integer `bigint` (the flags too, as in the
-- design), the ciphertexts `bytea`, the same `CHECK`s and the same
-- partial unique index. The test `migration_31_is_sqlite_s_translated`
-- compares the two files.
--
-- Only new tables, their indexes and columns that are nullable or have a
-- constant default are made here (C105): nothing is rewritten.

CREATE TABLE space_hooks (
    id text COLLATE "C" PRIMARY KEY NOT NULL,
    space_id text COLLATE "C" NOT NULL REFERENCES spaces (id) DEFERRABLE INITIALLY IMMEDIATE,
    kind text COLLATE "C" NOT NULL CHECK (kind IN ('run', 'git')),
    label text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    created_by text COLLATE "C" NOT NULL,
    expires_at bigint,
    secret_hash text COLLATE "C",
    secret_key_id text COLLATE "C",
    secret_ciphertext bytea,
    params text COLLATE "C",
    variant text COLLATE "C",
    window_hour bigint NOT NULL DEFAULT 0,
    window_count bigint NOT NULL DEFAULT 0,
    last_called_at bigint,
    last_outcome text COLLATE "C",
    expiring_told bigint NOT NULL DEFAULT 0,
    CHECK ((kind = 'run' AND secret_hash IS NOT NULL AND secret_ciphertext IS NULL)
        OR (kind = 'git' AND secret_hash IS NULL AND secret_ciphertext IS NOT NULL))
);
CREATE UNIQUE INDEX space_hooks_secret_hash ON space_hooks (secret_hash);
CREATE INDEX space_hooks_space_id ON space_hooks (space_id);
CREATE UNIQUE INDEX space_hooks_one_git ON space_hooks (space_id) WHERE kind = 'git';

ALTER TABLE runs ADD COLUMN hook_id text COLLATE "C";

ALTER TABLE sources ADD COLUMN poll_requested_at bigint;
ALTER TABLE sources ADD COLUMN early_polled_at bigint;

CREATE TABLE space_notify (
    space_id text COLLATE "C" PRIMARY KEY NOT NULL REFERENCES spaces (id) DEFERRABLE INITIALLY IMMEDIATE,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    host text COLLATE "C" NOT NULL,
    url_key_id text COLLATE "C" NOT NULL,
    url_ciphertext bytea NOT NULL,
    secret_key_id text COLLATE "C" NOT NULL,
    secret_ciphertext bytea NOT NULL,
    on_what text COLLATE "C" NOT NULL CHECK (on_what IN ('failure', 'always')),
    set_by text COLLATE "C",
    owner_id text COLLATE "C" NOT NULL,
    suspended text COLLATE "C",
    failures bigint NOT NULL DEFAULT 0,
    next_attempt_at bigint NOT NULL DEFAULT 0,
    dead bigint NOT NULL DEFAULT 0,
    delivered_once bigint NOT NULL DEFAULT 0,
    last_outcome text COLLATE "C",
    last_outcome_at bigint,
    given_up bigint NOT NULL DEFAULT 0,
    dropped bigint NOT NULL DEFAULT 0,
    told_hour bigint NOT NULL DEFAULT 0
);
CREATE INDEX space_notify_next_attempt_at ON space_notify (next_attempt_at);
CREATE INDEX space_notify_owner_id ON space_notify (owner_id);

CREATE TABLE notify_outbox (
    id text COLLATE "C" PRIMARY KEY NOT NULL,
    created_at bigint NOT NULL,
    space_id text COLLATE "C" NOT NULL REFERENCES spaces (id) DEFERRABLE INITIALLY IMMEDIATE,
    event text COLLATE "C" NOT NULL,
    payload text COLLATE "C" NOT NULL,
    attempts bigint NOT NULL
);
CREATE INDEX notify_outbox_space_id_created_at ON notify_outbox (space_id, created_at);
CREATE INDEX notify_outbox_created_at ON notify_outbox (created_at);
