-- Migration 23: where the instances of a space are placed among the
-- members of a cluster (stage 5, piece 5.2c1; C8, C15, C84, C99, C126).
--
-- Conventions as in migration 1. Every statement is SQL that both SQLite
-- and Postgres accept, but for `STRICT`, which is SQLite's; the Postgres
-- twin of this file has the same number (C45). The number 22 belongs to
-- piece 5.2d1; this migration needs nothing of it.

-- One row for the instances that one owner has of one version of a
-- space, started for one `wanted` number of the space (C99). `count`
-- includes the instances that are starting. The owner is a member
-- (`owner_kind` is `node`, and `owner_id` a row of `nodes`). No key is
-- declared: the rows of a member are removed when the member is cleaned,
-- or move to its successor, and the rows of a space are removed with the
-- space. Every change of a space's rows is made under the lock of the
-- space's row in `space_placement` (C84).
CREATE TABLE placement_entries (
    space_id TEXT NOT NULL,
    owner_kind TEXT NOT NULL,       -- node
    owner_id TEXT NOT NULL,
    version_id TEXT NOT NULL,
    wanted INTEGER NOT NULL,
    count INTEGER NOT NULL,
    PRIMARY KEY (space_id, owner_kind, owner_id, version_id, wanted)
) STRICT;
CREATE INDEX placement_entries_owner ON placement_entries (owner_id);

-- The member that has a user's own instance of a space (one instance
-- per user): one row for a user and a space. Removed as the rows above.
CREATE TABLE bound_instances (
    space_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    PRIMARY KEY (space_id, user_id)
) STRICT;
CREATE INDEX bound_instances_node ON bound_instances (node_id);
