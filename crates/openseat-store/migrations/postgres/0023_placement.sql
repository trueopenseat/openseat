-- Migration 23 on Postgres: where the instances of a space are placed
-- among the members of a cluster (stage 5, piece 5.2c1; C8, C15, C84,
-- C99, C126).
--
-- The twin of `migrations/sqlite/0023_placement.sql`, translated by the
-- rules of the baseline: texts are `text COLLATE "C"`, integers are
-- `bigint`, and there is no `STRICT`. The test
-- `migration_23_is_sqlite_s_translated` compares the two files statement
-- by statement. The number 22 belongs to piece 5.2d1; this migration
-- needs nothing of it.
--
-- By the rules for migrations that run beside serving members (C105):
-- only new tables and their indexes are made here, so no statement waits
-- for a table that a member uses.

-- One row for the instances that one owner has of one version of a
-- space, started for one `wanted` number of the space (C99). `count`
-- includes the instances that are starting. The owner is a member
-- (`owner_kind` is `node`, and `owner_id` a row of `nodes`). No key is
-- declared: the rows of a member are removed when the member is cleaned,
-- or move to its successor, and the rows of a space are removed with the
-- space. Every change of a space's rows is made under the lock of the
-- space's row in `space_placement` (C84).
CREATE TABLE placement_entries (
    space_id text COLLATE "C" NOT NULL,
    owner_kind text COLLATE "C" NOT NULL,       -- node
    owner_id text COLLATE "C" NOT NULL,
    version_id text COLLATE "C" NOT NULL,
    wanted bigint NOT NULL,
    count bigint NOT NULL,
    PRIMARY KEY (space_id, owner_kind, owner_id, version_id, wanted)
);
CREATE INDEX placement_entries_owner ON placement_entries (owner_id);

-- The member that has a user's own instance of a space (one instance
-- per user): one row for a user and a space. Removed as the rows above.
CREATE TABLE bound_instances (
    space_id text COLLATE "C" NOT NULL,
    user_id text COLLATE "C" NOT NULL,
    node_id text COLLATE "C" NOT NULL,
    PRIMARY KEY (space_id, user_id)
);
CREATE INDEX bound_instances_node ON bound_instances (node_id);
