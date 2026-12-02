-- Migration 2: sign-in through a provider (stage 2a, milestone 2a.1).
--
-- Conventions as in migration 1. Later milestones of stage 2a add their
-- tables in migrations of their own.
--
-- Two tables are rebuilt, because SQLite cannot change a column in place.
-- The Hub applies a migration with foreign-key enforcement switched off and
-- checks every reference before it commits, so the tables that refer to
-- `users` and `groups` keep referring to them.

-- `users.password_hash` becomes optional: an account that signs in only
-- through a provider has none.
CREATE TABLE users_new (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    email TEXT,
    role TEXT NOT NULL,
    password_hash TEXT,
    must_change_password INTEGER NOT NULL,
    otp_expires_at INTEGER,
    disabled INTEGER NOT NULL
) STRICT;
INSERT INTO users_new (id, created_at, updated_at, revision, name, email, role,
    password_hash, must_change_password, otp_expires_at, disabled)
SELECT id, created_at, updated_at, revision, name, email, role,
    password_hash, must_change_password, otp_expires_at, disabled
FROM users;
DROP TABLE users;
ALTER TABLE users_new RENAME TO users;

-- `groups.source`: `local`, or the id of the provider the group belongs to.
-- Every group of stage 1 is local.
CREATE TABLE groups_new (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    source TEXT NOT NULL
) STRICT;
INSERT INTO groups_new (id, created_at, updated_at, revision, name, source)
SELECT id, created_at, updated_at, revision, name, 'local' FROM groups;
DROP TABLE groups;
ALTER TABLE groups_new RENAME TO groups;
CREATE INDEX groups_source ON groups (source);

-- `identities.provider` holds a provider's id. The column exists since
-- migration 1 and stage 1 wrote no row, so nothing changes.

-- What identifies each provider besides its id, recorded the first time
-- the provider is used: the issuer, or for `oauth2` the token address.
CREATE TABLE providers (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    provider_id TEXT NOT NULL UNIQUE,
    issuer TEXT NOT NULL
) STRICT;

-- The device authorisation grant of `openseat login`. Only hashes of the
-- two codes are stored. `user_id` is unset until someone decides.
CREATE TABLE device_codes (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    device_code_hash TEXT NOT NULL UNIQUE,
    user_code_hash TEXT NOT NULL UNIQUE,
    label TEXT NOT NULL,
    client_addr TEXT NOT NULL,
    -- What the address is counted as when starts are limited.
    client_net TEXT NOT NULL,
    scopes TEXT NOT NULL,
    user_id TEXT REFERENCES users (id),
    state TEXT NOT NULL,
    last_polled_at INTEGER,
    expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX device_codes_user_id ON device_codes (user_id);
CREATE INDEX device_codes_client_net ON device_codes (client_net, created_at);
CREATE INDEX device_codes_expires_at ON device_codes (expires_at);

-- The value `run` is added to token scopes. Scopes are JSON text in
-- `tokens.scopes`, so the schema does not change.
