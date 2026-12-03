-- Migration 7: integrations and Git (stage 2b, milestone 2b.2).
--
-- Conventions as in migration 1. An integration is an OAuth 2.0 client of
-- one external service; a connection ties one user's account on it to
-- the integration; a source is the repository, ref and directory a space
-- is deployed from on request.
--
-- Every sealed value is bound to its table, row and column: a ciphertext
-- copied to another row does not open. A connection's two tokens are
-- sealed with the same key, named by `key_id`. `generation` increases
-- whenever the connection's tokens are replaced; a refresh writes its
-- tokens only if the generation is still the one it read.
CREATE TABLE integrations (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    template TEXT NOT NULL,
    kind TEXT NOT NULL,
    base_url TEXT,
    endpoints TEXT,
    client_id TEXT NOT NULL,
    client_secret_key_id TEXT NOT NULL,
    client_secret_ciphertext BLOB NOT NULL,
    scopes TEXT NOT NULL
) STRICT;

CREATE TABLE connections (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    user_id TEXT NOT NULL REFERENCES users (id),
    integration_id TEXT NOT NULL REFERENCES integrations (id),
    account_id TEXT NOT NULL,
    account_name TEXT NOT NULL,
    key_id TEXT NOT NULL,
    access_ciphertext BLOB NOT NULL,
    refresh_ciphertext BLOB,
    access_expires_at INTEGER,
    granted_scopes TEXT NOT NULL,
    state TEXT NOT NULL,
    generation INTEGER NOT NULL,
    connected_at INTEGER NOT NULL,
    UNIQUE (user_id, integration_id)
) STRICT;
CREATE INDEX connections_integration_id ON connections (integration_id);

CREATE TABLE sources (
    space_id TEXT PRIMARY KEY NOT NULL REFERENCES spaces (id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    integration_id TEXT NOT NULL REFERENCES integrations (id),
    repository TEXT NOT NULL,
    ref TEXT NOT NULL,
    path TEXT NOT NULL,
    set_by TEXT NOT NULL REFERENCES users (id),
    set_at INTEGER NOT NULL
) STRICT;
CREATE INDEX sources_integration_id ON sources (integration_id);
CREATE INDEX sources_set_by ON sources (set_by);

-- What a deployment from a source fetched. A version's source is read
-- from the deployment that made it.
ALTER TABLE deployments ADD COLUMN source_repository TEXT;
ALTER TABLE deployments ADD COLUMN source_ref TEXT;
ALTER TABLE deployments ADD COLUMN source_commit TEXT;

-- Tokens issued by `openseat login` to a person who signed in, and when.
-- Tokens issued before this migration are not interactive: their users
-- sign in again before an action that needs a recent sign-in.
ALTER TABLE tokens ADD COLUMN interactive INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tokens ADD COLUMN signed_in_at INTEGER;
-- When a device code was approved or denied: the approval is the sign-in
-- of the token the CLI then fetches.
ALTER TABLE device_codes ADD COLUMN decided_at INTEGER;
