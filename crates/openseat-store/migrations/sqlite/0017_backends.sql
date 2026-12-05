-- Migration 17: backends (stage 4, piece 4.0-B). Stage 4.3 adds its own
-- migration for images.
--
-- Conventions as in migration 1. A space, a version and an environment
-- name their backend by its name, without a declared key to `backends`:
-- a row whose entry left the configuration is kept, and shown as missing.
-- Every row that exists when this migration runs has no backend; the Hub
-- assigns them at its first start after it.

-- The backends the Hub has known, with their state.
CREATE TABLE backends (
    name TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL,
    state TEXT NOT NULL,            -- open, closed, stopped
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    -- No key to `users`: an account that changed a state can be deleted
    -- (`delete_user` fails while a key refers to it). Events keep the audit.
    changed_by TEXT
) STRICT;

-- Written before anything is prepared for the space on its backend; in a
-- database from before this migration, at the first start after it.
ALTER TABLE spaces ADD COLUMN backend TEXT;
CREATE INDEX spaces_backend ON spaces (backend);
ALTER TABLE versions ADD COLUMN backend TEXT;
ALTER TABLE environments ADD COLUMN backend TEXT;
-- The backend the space's owner approved.
ALTER TABLE space_hub ADD COLUMN approved_backend TEXT;

-- What a backend established of its protections, the last time.
CREATE TABLE protection_checks (
    backend TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL,
    checked_at INTEGER NOT NULL,
    hub_version TEXT NOT NULL,
    kind_version TEXT NOT NULL,
    result TEXT NOT NULL            -- the declarations, as JSON
) STRICT;

-- Rebuilds of spaces by an administrator, one at a time.
CREATE TABLE rebuilds (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    requested_by TEXT,              -- no key to `users`, as `changed_by`
    state TEXT NOT NULL,            -- running, finished, cancelled
    to_backend TEXT,
    allow_weaker INTEGER NOT NULL,
    include_owner_integrations INTEGER NOT NULL
) STRICT;
-- At most one running rebuild.
CREATE UNIQUE INDEX rebuilds_running ON rebuilds (state) WHERE state = 'running';

-- One space of a rebuild. No key to `spaces` or `deployments`: a space
-- deleted during a rebuild, or after it, keeps its row, with its name as it
-- was, so that the rebuild's record stays whole.
CREATE TABLE rebuild_spaces (
    rebuild_id TEXT NOT NULL REFERENCES rebuilds (id),
    space_id TEXT NOT NULL,
    space_name TEXT NOT NULL,
    position INTEGER NOT NULL,
    state TEXT NOT NULL,            -- waiting, deploying, succeeded, failed, skipped
    -- A move's phase; checked in code, so that phases changed later need
    -- no new migration. Empty for a rebuild in place.
    phase TEXT,
    deployment_id TEXT,
    reason TEXT,
    PRIMARY KEY (rebuild_id, space_id),
    UNIQUE (rebuild_id, position)
) STRICT;
CREATE INDEX rebuild_spaces_space_id ON rebuild_spaces (space_id);
