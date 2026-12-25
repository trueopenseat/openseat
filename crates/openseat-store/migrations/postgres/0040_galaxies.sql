-- Migration 40: galaxies (design `galaxies.md`, section 11, piece GX1).
--
-- The SQLite twin of this file has the same number and is its translation,
-- but for `spaces`, which SQLite makes again.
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
-- (`galaxy_id`), by exactly one of the two. SQLite makes the table again
-- with `galaxy_id` last, so that both databases have one order of columns.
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
    id text COLLATE "C" PRIMARY KEY NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    name text COLLATE "C" NOT NULL UNIQUE,
    title text COLLATE "C" NOT NULL,
    description text COLLATE "C" NOT NULL,
    settings text COLLATE "C" NOT NULL,
    bounds text COLLATE "C" NOT NULL,
    control_revision bigint NOT NULL
);

-- `spaces` is changed before any table that refers to it is made: a table
-- that refers to it takes a weaker lock on it, and a member that has a space
-- locked and then writes it would wait for this migration, which waits for
-- the member.
ALTER TABLE spaces ALTER COLUMN owner_id DROP NOT NULL;
ALTER TABLE spaces ADD COLUMN galaxy_id text COLLATE "C" REFERENCES galaxies (id) DEFERRABLE INITIALLY IMMEDIATE;
ALTER TABLE spaces ADD CONSTRAINT spaces_one_owner
    CHECK ((owner_id IS NULL) <> (galaxy_id IS NULL));
CREATE INDEX spaces_galaxy_id ON spaces (galaxy_id);
CREATE UNIQUE INDEX spaces_galaxy_external_name ON spaces (galaxy_id, external_name)
    WHERE galaxy_id IS NOT NULL AND external_name IS NOT NULL AND external_name <> '';

CREATE TABLE galaxy_members (
    id text COLLATE "C" PRIMARY KEY NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    galaxy_id text COLLATE "C" NOT NULL REFERENCES galaxies (id) DEFERRABLE INITIALLY IMMEDIATE,
    principal_kind text COLLATE "C" NOT NULL,
    principal_id text COLLATE "C" NOT NULL,
    role text COLLATE "C" NOT NULL,
    direct_owner boolean NOT NULL,
    UNIQUE (galaxy_id, principal_kind, principal_id)
);
CREATE INDEX galaxy_members_principal ON galaxy_members (principal_kind, principal_id);

CREATE TABLE galaxy_volumes (
    id text COLLATE "C" PRIMARY KEY NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    galaxy_id text COLLATE "C" NOT NULL REFERENCES galaxies (id) DEFERRABLE INITIALLY IMMEDIATE,
    name text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    backend text COLLATE "C",
    quota_bytes bigint NOT NULL,
    method text COLLATE "C" NOT NULL,
    shared_writers boolean NOT NULL,
    state text COLLATE "C" NOT NULL,
    group_id bigint,
    project_id bigint,
    used_bytes bigint,
    unshared_files bigint,
    measured_at bigint,
    delete_after bigint,
    UNIQUE (galaxy_id, name)
);
CREATE INDEX galaxy_volumes_state ON galaxy_volumes (state);

CREATE TABLE volume_mounts (
    volume_id text COLLATE "C" NOT NULL REFERENCES galaxy_volumes (id) DEFERRABLE INITIALLY IMMEDIATE,
    space_id text COLLATE "C" NOT NULL REFERENCES spaces (id) DEFERRABLE INITIALLY IMMEDIATE,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    path text COLLATE "C" NOT NULL,
    read_only boolean NOT NULL,
    PRIMARY KEY (volume_id, space_id),
    UNIQUE (space_id, path)
);
CREATE INDEX volume_mounts_space_id ON volume_mounts (space_id);

CREATE TABLE space_offers (
    space_id text COLLATE "C" PRIMARY KEY NOT NULL REFERENCES spaces (id) DEFERRABLE INITIALLY IMMEDIATE,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    to_user text COLLATE "C" NOT NULL REFERENCES users (id) DEFERRABLE INITIALLY IMMEDIATE,
    by_user text COLLATE "C" NOT NULL,
    expires_at bigint NOT NULL
);
CREATE INDEX space_offers_to_user ON space_offers (to_user);

ALTER TABLE access_rules ADD COLUMN galaxy_bound boolean NOT NULL DEFAULT false;
ALTER TABLE grants ADD COLUMN owner_kind text COLLATE "C" NOT NULL DEFAULT 'user';
ALTER TABLE grants ADD COLUMN control_revision bigint;
ALTER TABLE space_notify ADD COLUMN owner_kind text COLLATE "C" NOT NULL DEFAULT 'user';
CREATE INDEX space_notify_owner ON space_notify (owner_kind, owner_id);
ALTER TABLE roles ADD COLUMN space_role text COLLATE "C";

INSERT INTO roles (kind, key, name, description, permissions, space_role, locked, seeded, revision, created_at, updated_at)
SELECT 'galaxy', key, key, description, permissions, space_role, locked, true, 1, now_ms, now_ms
FROM (
    SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS now_ms
) AS t,
(
    VALUES
    ('owner', 'Everything in the galaxy.', '*', 'owner', true),
    ('admin', 'Everything in the galaxy but its deletion.', 'galaxy.events.read galaxy.members.manage galaxy.open galaxy.settings.edit galaxy.spaces.create galaxy.spaces.transfer galaxy.volumes.manage', 'owner', false),
    ('publisher', 'Opens the spaces of the galaxy and creates new ones.', 'galaxy.open galaxy.spaces.create', 'viewer', false),
    ('member', 'Opens the spaces of the galaxy.', 'galaxy.open', 'viewer', false)
) AS v (key, description, permissions, space_role, locked);

UPDATE access_revision SET value = value + 1 WHERE id = 1;
