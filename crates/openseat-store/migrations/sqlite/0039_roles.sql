-- Migration 39: roles and permissions (design `roles.md`, piece AC2; AC-6,
-- AC-7, AC-14).
--
-- The PostgreSQL twin of this file has the same number and is its
-- translation.
--
-- `roles` holds every role of the Hub, of two kinds: `server` and `space`.
-- A role has a key (what other tables store), a name (what people see), a
-- description, and its permissions as sorted names separated by one space,
-- or `*` for every permission of its kind. A server role also has `reach`
-- (`*` or a space role's key: the space permissions it may use) and
-- `every_space` (a space role's key it gives in every space). `locked` and
-- `seeded` mark the roles the release makes. `revision` moves with each
-- change of the role.
--
-- `access_revision` has one row. Its value moves with every change that can
-- change what someone may do: a role, or the server role of a group.
--
-- `groups.server_role` is the key of the server role a group holds, or
-- NULL.
--
-- `users.role`, `access_rules.role` and `tokens.scopes` keep their columns.
-- Their values are now role keys (AC-7). This migration changes no row of
-- them. `roles` and `access_revision` are copied by `db copy`, over the
-- rows this migration made in the target.

CREATE TABLE roles (
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    permissions TEXT NOT NULL,
    reach TEXT,
    every_space TEXT,
    locked INTEGER NOT NULL,
    seeded INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (kind, key),
    UNIQUE (kind, name)
) STRICT;

CREATE TABLE access_revision (
    id INTEGER NOT NULL CHECK (id = 1),
    value INTEGER NOT NULL,
    PRIMARY KEY (id)
) STRICT;

ALTER TABLE groups ADD COLUMN server_role TEXT;

INSERT INTO roles (kind, key, name, description, permissions, reach, every_space, locked, seeded, revision, created_at, updated_at)
SELECT kind, key, key, description, permissions, reach, every_space, locked, 1, 1, now_ms, now_ms
FROM (
    SELECT CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER) AS now_ms
) AS t,
(
    SELECT 'server' AS kind, 'viewer' AS key, 'Signs in and opens the spaces shared with it.' AS description, '' AS permissions, 'viewer' AS reach, NULL AS every_space, 0 AS locked
    UNION ALL SELECT 'server', 'publisher', 'Creates spaces.', 'server.spaces.create', '*', NULL, 0
    UNION ALL SELECT 'server', 'admin', 'Everything on the Hub.', '*', '*', 'owner', 1
    UNION ALL SELECT 'space', 'viewer', 'Opens the space and reads its runs.', 'space.open space.runs.read', NULL, NULL, 0
    UNION ALL SELECT 'space', 'collaborator', 'Deploys and changes the space, its schedule and its secrets.', 'space.deploy space.deployments.read space.logs.read space.open space.outputs.read space.runs.read space.runs.start space.schedule.edit space.secrets.edit space.settings.edit space.settings.read', NULL, NULL, 0
    UNION ALL SELECT 'space', 'owner', 'Everything in the space.', '*', NULL, NULL, 1
);

INSERT INTO access_revision (id, value) VALUES (1, 1);
