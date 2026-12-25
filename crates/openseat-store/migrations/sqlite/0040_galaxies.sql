-- Migration 40: galaxies (design `galaxies.md`, section 11, piece GX1).
--
-- The PostgreSQL twin of this file has the same number and is its
-- translation, but for `spaces`, whose columns it changes in place.
--
-- `galaxies` holds each galaxy: a team, a project or a department that
-- owns spaces. `settings` and `bounds` are JSON. `control_revision` moves
-- with each change of who controls the galaxy.
--
-- `galaxy_members` holds who is in a galaxy: a user or a group
-- (`principal_kind`), with a galaxy role's key. `direct_owner` marks a
-- user who holds the role `owner`.
--
-- `galaxy_volumes` holds the volumes of a galaxy, `volume_mounts` which
-- space mounts one, where, and whether it may only read. `space_offers`
-- holds the offer of a space to another account.
--
-- A space is owned by an account (`owner_id`) or by a galaxy
-- (`galaxy_id`), by exactly one of the two. The table is made again,
-- because SQLite cannot make a column nullable; `galaxy_id` is last, where
-- PostgreSQL adds it, so that both databases have one order of columns.
-- `active_version_id` refers to a version without a declared reference, as
-- before.
--
-- `access_rules.galaxy_bound` marks a rule that counts only while its
-- account is a member of the galaxy. `grants.owner_kind` and
-- `space_notify.owner_kind` say what the recorded `owner_id` is: `user` or
-- `galaxy`. `grants.control_revision` is the galaxy's, as it was at the
-- consent. `roles.space_role` is the space role that a galaxy role gives
-- on every space of the galaxy.
--
-- The four galaxy roles are made here, so the access revision moves by
-- one. Every row of before stays as it is: every space, grant and
-- notification is an account's, and no rule is bound.

CREATE TABLE galaxies (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    settings TEXT NOT NULL,
    bounds TEXT NOT NULL,
    control_revision INTEGER NOT NULL
) STRICT;

CREATE TABLE galaxy_members (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    galaxy_id TEXT NOT NULL REFERENCES galaxies (id),
    principal_kind TEXT NOT NULL,
    principal_id TEXT NOT NULL,
    role TEXT NOT NULL,
    direct_owner INTEGER NOT NULL,
    UNIQUE (galaxy_id, principal_kind, principal_id)
) STRICT;
CREATE INDEX galaxy_members_principal ON galaxy_members (principal_kind, principal_id);

CREATE TABLE galaxy_volumes (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    galaxy_id TEXT NOT NULL REFERENCES galaxies (id),
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    backend TEXT,
    quota_bytes INTEGER NOT NULL,
    method TEXT NOT NULL,
    shared_writers INTEGER NOT NULL,
    state TEXT NOT NULL,
    group_id INTEGER,
    project_id INTEGER,
    used_bytes INTEGER,
    unshared_files INTEGER,
    measured_at INTEGER,
    delete_after INTEGER,
    UNIQUE (galaxy_id, name)
) STRICT;
CREATE INDEX galaxy_volumes_state ON galaxy_volumes (state);

CREATE TABLE volume_mounts (
    volume_id TEXT NOT NULL REFERENCES galaxy_volumes (id),
    space_id TEXT NOT NULL REFERENCES spaces (id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    path TEXT NOT NULL,
    read_only INTEGER NOT NULL,
    PRIMARY KEY (volume_id, space_id),
    UNIQUE (space_id, path)
) STRICT;
CREATE INDEX volume_mounts_space_id ON volume_mounts (space_id);

CREATE TABLE space_offers (
    space_id TEXT PRIMARY KEY NOT NULL REFERENCES spaces (id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    to_user TEXT NOT NULL REFERENCES users (id),
    by_user TEXT NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX space_offers_to_user ON space_offers (to_user);

CREATE TABLE spaces_new (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    type TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT,
    owner_id TEXT REFERENCES users (id),
    visibility TEXT NOT NULL,
    settings TEXT NOT NULL,
    active_version_id TEXT,
    secrets_revision INTEGER NOT NULL,
    node_id TEXT NOT NULL,
    current_output_id TEXT,
    external_name TEXT,
    external_id INTEGER,
    backend TEXT,
    galaxy_id TEXT REFERENCES galaxies (id),
    CHECK ((owner_id IS NULL) <> (galaxy_id IS NULL))
) STRICT;
INSERT INTO spaces_new (id, created_at, updated_at, revision, name, type, kind,
    title, owner_id, visibility, settings, active_version_id, secrets_revision,
    node_id, current_output_id, external_name, external_id, backend)
SELECT id, created_at, updated_at, revision, name, type, kind, title, owner_id,
    visibility, settings, active_version_id, secrets_revision, node_id,
    current_output_id, external_name, external_id, backend FROM spaces;
DROP TABLE spaces;
ALTER TABLE spaces_new RENAME TO spaces;
CREATE INDEX spaces_owner_id ON spaces (owner_id);
CREATE INDEX spaces_galaxy_id ON spaces (galaxy_id);
CREATE INDEX spaces_backend ON spaces (backend);
CREATE UNIQUE INDEX spaces_external_id ON spaces (external_id);
CREATE UNIQUE INDEX spaces_owner_external_name ON spaces (owner_id, external_name)
    WHERE external_name IS NOT NULL AND external_name <> '';
CREATE UNIQUE INDEX spaces_galaxy_external_name ON spaces (galaxy_id, external_name)
    WHERE galaxy_id IS NOT NULL AND external_name IS NOT NULL AND external_name <> '';

ALTER TABLE access_rules ADD COLUMN galaxy_bound INTEGER NOT NULL DEFAULT 0;
ALTER TABLE grants ADD COLUMN owner_kind TEXT NOT NULL DEFAULT 'user';
ALTER TABLE grants ADD COLUMN control_revision INTEGER;
ALTER TABLE space_notify ADD COLUMN owner_kind TEXT NOT NULL DEFAULT 'user';
CREATE INDEX space_notify_owner ON space_notify (owner_kind, owner_id);
ALTER TABLE roles ADD COLUMN space_role TEXT;

INSERT INTO roles (kind, key, name, description, permissions, space_role, locked, seeded, revision, created_at, updated_at)
SELECT 'galaxy', key, key, description, permissions, space_role, locked, 1, 1, now_ms, now_ms
FROM (
    SELECT CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER) AS now_ms
) AS t,
(
    SELECT 'owner' AS key, 'Everything in the galaxy.' AS description, '*' AS permissions, 'owner' AS space_role, 1 AS locked
    UNION ALL SELECT 'admin', 'Everything in the galaxy but its deletion.', 'galaxy.events.read galaxy.members.manage galaxy.open galaxy.settings.edit galaxy.spaces.create galaxy.spaces.transfer galaxy.volumes.manage', 'owner', 0
    UNION ALL SELECT 'publisher', 'Opens the spaces of the galaxy and creates new ones.', 'galaxy.open galaxy.spaces.create', 'viewer', 0
    UNION ALL SELECT 'member', 'Opens the spaces of the galaxy.', 'galaxy.open', 'viewer', 0
);

UPDATE access_revision SET value = value + 1 WHERE id = 1;
