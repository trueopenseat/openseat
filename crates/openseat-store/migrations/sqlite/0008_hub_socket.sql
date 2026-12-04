-- Migration 8: the Hub socket (stage 2b, milestone 2b.3).
--
-- Conventions as in migration 1. An attachment says how a space may use an
-- integration over its Hub socket: as its viewers, as the integration's
-- own service identity, or as its owner. A grant is a viewer's consent for
-- one space and one integration, with the account, the scopes and the
-- space's owner it was given for; it lapses when any of them changes.
-- `space_hub` holds what a space's own row does not: whether it may read
-- its own state, and the state its owner put in place or approved.
CREATE TABLE space_integrations (
    space_id TEXT NOT NULL REFERENCES spaces (id),
    integration_id TEXT NOT NULL REFERENCES integrations (id),
    attached_as TEXT NOT NULL,
    -- Not a reference: an attachment outlives the account that made it.
    attached_by TEXT NOT NULL,
    attached_at INTEGER NOT NULL,
    PRIMARY KEY (space_id, integration_id)
) STRICT;
CREATE INDEX space_integrations_integration_id ON space_integrations (integration_id);

CREATE TABLE grants (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    user_id TEXT NOT NULL REFERENCES users (id),
    space_id TEXT NOT NULL REFERENCES spaces (id),
    integration_id TEXT NOT NULL REFERENCES integrations (id),
    account_id TEXT NOT NULL,
    granted_scopes TEXT NOT NULL,
    -- The space's owner when the grant was given (B10).
    owner_id TEXT NOT NULL,
    granted_at INTEGER NOT NULL,
    last_used_at INTEGER,
    UNIQUE (user_id, space_id, integration_id)
) STRICT;
CREATE INDEX grants_space_id ON grants (space_id);
CREATE INDEX grants_integration_id ON grants (integration_id);

CREATE TABLE space_hub (
    space_id TEXT PRIMARY KEY NOT NULL REFERENCES spaces (id),
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    self_access INTEGER NOT NULL DEFAULT 0,
    -- The parts of the state the owner put in place or approved (B13):
    -- the active version, a digest of the settings, the secrets' revision,
    -- and when each part was last approved.
    approved_version_id TEXT,
    approved_settings TEXT,
    approved_secrets_revision INTEGER,
    approved_by TEXT,
    approved_version_at INTEGER,
    approved_settings_at INTEGER,
    approved_secrets_at INTEGER
) STRICT;

-- A unit the Hub stopped looking after while it may still be running: a
-- run given up, or ended, after its unit could not be stopped. Until the
-- unit is known to be gone or `until` (its start, its time limit, the
-- stop's grace and a margin) has passed, it counts as a unit of unknown
-- state of its space, which withholds the owner's token (B13). Not a
-- reference: the run's row may be pruned first.
CREATE TABLE stray_units (
    run_id TEXT PRIMARY KEY NOT NULL,
    space_id TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    until INTEGER NOT NULL
) STRICT;
CREATE INDEX stray_units_space_id ON stray_units (space_id);

-- A run's time limit in milliseconds, fixed when it starts: the bound of
-- its unit, which a later change of `run_timeout` does not move.
ALTER TABLE runs ADD COLUMN time_limit INTEGER;
