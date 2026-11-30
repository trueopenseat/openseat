-- Migration 1: the schema of stage 1.
--
-- Conventions: `id` is a UUIDv7 as text. Timestamps are integers,
-- milliseconds since the Unix epoch, UTC, written by the Hub. Mutable tables
-- have `revision` and `updated_at`. Structured values are JSON text and are
-- never queried by field. There are no defaults, triggers or cascades.

CREATE TABLE users (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    email TEXT,
    role TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    must_change_password INTEGER NOT NULL,
    otp_expires_at INTEGER,
    disabled INTEGER NOT NULL
) STRICT;

CREATE TABLE groups (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE
) STRICT;

CREATE TABLE group_members (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    group_id TEXT NOT NULL REFERENCES groups (id),
    user_id TEXT NOT NULL REFERENCES users (id),
    UNIQUE (group_id, user_id)
) STRICT;
CREATE INDEX group_members_user_id ON group_members (user_id);

-- Unused until sign-in providers are added; created now so that adding them
-- needs no change to `users`.
CREATE TABLE identities (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    user_id TEXT NOT NULL REFERENCES users (id),
    provider TEXT NOT NULL,
    subject TEXT NOT NULL,
    UNIQUE (provider, subject)
) STRICT;
CREATE INDEX identities_user_id ON identities (user_id);

CREATE TABLE tokens (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    user_id TEXT NOT NULL REFERENCES users (id),
    hash TEXT NOT NULL UNIQUE,
    scopes TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    last_used_at INTEGER,
    label TEXT NOT NULL
) STRICT;
CREATE INDEX tokens_user_id ON tokens (user_id);

CREATE TABLE sessions (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    user_id TEXT NOT NULL REFERENCES users (id),
    value_hash TEXT NOT NULL UNIQUE,
    expires_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL
) STRICT;
CREATE INDEX sessions_user_id ON sessions (user_id);

CREATE TABLE spaces (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    type TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT,
    owner_id TEXT NOT NULL REFERENCES users (id),
    visibility TEXT NOT NULL,
    settings TEXT NOT NULL,
    -- Refers to `versions`; not declared, because the two tables refer to
    -- each other.
    active_version_id TEXT,
    secrets_revision INTEGER NOT NULL,
    node_id TEXT NOT NULL
) STRICT;
CREATE INDEX spaces_owner_id ON spaces (owner_id);

CREATE TABLE content_sessions (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions (id),
    space_id TEXT NOT NULL REFERENCES spaces (id),
    value_hash TEXT NOT NULL UNIQUE,
    expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX content_sessions_session_id ON content_sessions (session_id);
CREATE INDEX content_sessions_space_id ON content_sessions (space_id);

CREATE TABLE auth_codes (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    code_hash TEXT NOT NULL UNIQUE,
    state_hash TEXT NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions (id),
    space_id TEXT NOT NULL REFERENCES spaces (id),
    expires_at INTEGER NOT NULL,
    used_at INTEGER
) STRICT;
CREATE INDEX auth_codes_session_id ON auth_codes (session_id);
CREATE INDEX auth_codes_space_id ON auth_codes (space_id);

CREATE TABLE login_attempts (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    user_name TEXT NOT NULL,
    client_addr TEXT NOT NULL,
    failures INTEGER NOT NULL,
    next_allowed_at INTEGER NOT NULL,
    UNIQUE (user_name, client_addr)
) STRICT;

CREATE TABLE access_rules (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    principal_kind TEXT NOT NULL,
    principal_id TEXT NOT NULL,
    role TEXT NOT NULL,
    UNIQUE (space_id, principal_kind, principal_id)
) STRICT;
CREATE INDEX access_rules_principal_id ON access_rules (principal_id);

CREATE TABLE secrets (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    name TEXT NOT NULL,
    key_id TEXT NOT NULL,
    ciphertext BLOB NOT NULL,
    UNIQUE (space_id, name)
) STRICT;

CREATE TABLE bundles (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    content_hash TEXT NOT NULL,
    size INTEGER NOT NULL,
    file_count INTEGER NOT NULL,
    UNIQUE (space_id, content_hash)
) STRICT;

CREATE TABLE environments (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    key TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    private_space_id TEXT REFERENCES spaces (id),
    state TEXT NOT NULL,
    size INTEGER,
    last_used_at INTEGER NOT NULL
) STRICT;
CREATE INDEX environments_private_space_id ON environments (private_space_id);

CREATE TABLE versions (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    bundle_id TEXT NOT NULL REFERENCES bundles (id),
    number INTEGER NOT NULL,
    plan TEXT NOT NULL,
    plan_version INTEGER NOT NULL,
    definition_version TEXT NOT NULL,
    environment_id TEXT REFERENCES environments (id),
    interpreter_version TEXT,
    interpreter_path TEXT,
    settings TEXT NOT NULL,
    UNIQUE (space_id, number)
) STRICT;
CREATE INDEX versions_bundle_id ON versions (bundle_id);
CREATE INDEX versions_environment_id ON versions (environment_id);

CREATE TABLE deployments (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    bundle_id TEXT NOT NULL REFERENCES bundles (id),
    user_id TEXT NOT NULL REFERENCES users (id),
    state TEXT NOT NULL,
    error_code TEXT,
    fault TEXT,
    version_id TEXT REFERENCES versions (id),
    finished_at INTEGER,
    node_id TEXT NOT NULL
) STRICT;
CREATE INDEX deployments_space_id ON deployments (space_id);
CREATE INDEX deployments_bundle_id ON deployments (bundle_id);
CREATE INDEX deployments_user_id ON deployments (user_id);
CREATE INDEX deployments_version_id ON deployments (version_id);

CREATE TABLE changes (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    user_id TEXT NOT NULL REFERENCES users (id),
    kind TEXT NOT NULL,
    state TEXT NOT NULL,
    error_code TEXT,
    finished_at INTEGER
) STRICT;
CREATE INDEX changes_space_id ON changes (space_id);
CREATE INDEX changes_user_id ON changes (user_id);

CREATE TABLE leases (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    holder TEXT NOT NULL,
    fencing INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT;

CREATE TABLE events (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    space_id TEXT,
    actor_id TEXT,
    kind TEXT NOT NULL,
    reason TEXT,
    detail TEXT NOT NULL,
    source_addr TEXT
) STRICT;
CREATE INDEX events_space_id ON events (space_id, id);
CREATE INDEX events_created_at ON events (created_at);
