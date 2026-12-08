-- Migration 21 on Postgres: the members of a cluster (stage 5, piece
-- 5.2a1; C81, C82, C93, C94, C99, C109).
--
-- The twin of `migrations/sqlite/0021_members.sql`, translated by the
-- rules of the baseline: texts are `text COLLATE "C"`, integers are
-- `bigint`, and there is no `STRICT`. The test
-- `migration_21_is_sqlite_s_translated` compares the two files statement
-- by statement.
--
-- By the rules for migrations that run beside serving members (C105):
-- only new tables and their indexes are made here, so no statement waits
-- for a table that a member uses.

-- One row for each time a node started. `id` is what the `node_id`
-- columns of earlier tables and a lease's `holder` hold; no key is
-- declared from them, since an ended row is removed after a day. A row is
-- ended when `ended_at` is set: its state is then `gone` or `left`. The
-- lock file's numbers and the process's start time do not fit a signed
-- integer and are decimal text; they are compared for equality only.
-- `last_beat_at` is copied from `node_beats` when the member is ended and
-- never written otherwise. `drain_deadline` is here so that no later
-- migration alters this table (C109).
CREATE TABLE nodes (
    id text COLLATE "C" NOT NULL,
    name text COLLATE "C" NOT NULL,
    state text COLLATE "C" NOT NULL,            -- joining, active, draining, gone, left
    release text COLLATE "C" NOT NULL,
    release_serial bigint NOT NULL,
    platform text COLLATE "C" NOT NULL,
    fingerprints text COLLATE "C" NOT NULL,     -- JSON: an object of texts
    boot_id text COLLATE "C" NOT NULL,
    lock_dev text COLLATE "C" NOT NULL,
    lock_ino text COLLATE "C" NOT NULL,
    pid bigint NOT NULL,
    process_started text COLLATE "C" NOT NULL,
    proof text COLLATE "C" NOT NULL,
    seen_by text COLLATE "C",
    created_at bigint NOT NULL,
    ended_at bigint,
    ended_why text COLLATE "C",                 -- silent, succeeded, stopped, stopped_running
    last_beat_at bigint,
    cleaned_at bigint,
    drain_deadline bigint,
    PRIMARY KEY (id)
);
-- One row of a name that is not ended.
CREATE UNIQUE INDEX nodes_name_not_ended ON nodes (name) WHERE ended_at IS NULL;
CREATE INDEX nodes_state ON nodes (state);

-- The heartbeat of a member that is not ended, in a table of its own: a
-- heartbeat must not wait for the member's writers, which lock the
-- member's row in `nodes` for sharing (C82). On SQLite it has no row.
CREATE TABLE node_beats (
    node_id text COLLATE "C" NOT NULL,
    beat_at bigint NOT NULL,
    published text COLLATE "C",
    PRIMARY KEY (node_id)
);

-- One row per space, made when first needed: the lock of the space's
-- decisions over several nodes, the number that says its spec changed,
-- its minimum, and the node that holds it alone (C84, C86, C99). No
-- declared key to `spaces`: a piece that writes these rows removes them
-- with the space.
CREATE TABLE space_placement (
    space_id text COLLATE "C" NOT NULL,
    revision bigint NOT NULL,
    wanted bigint NOT NULL,
    minimum bigint NOT NULL,
    holder text COLLATE "C",
    PRIMARY KEY (space_id)
);
