-- Migration 21: the members of a cluster (stage 5, piece 5.2a1; C81, C82,
-- C93, C94, C99, C109).
--
-- Conventions as in migration 1. Every statement is SQL that both SQLite
-- and Postgres accept, but for `STRICT`, which is SQLite's; the Postgres
-- twin of this file has the same number (C45).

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
    id TEXT NOT NULL,
    name TEXT NOT NULL,
    state TEXT NOT NULL,            -- joining, active, draining, gone, left
    release TEXT NOT NULL,
    release_serial INTEGER NOT NULL,
    platform TEXT NOT NULL,
    fingerprints TEXT NOT NULL,     -- JSON: an object of texts
    boot_id TEXT NOT NULL,
    lock_dev TEXT NOT NULL,
    lock_ino TEXT NOT NULL,
    pid INTEGER NOT NULL,
    process_started TEXT NOT NULL,
    proof TEXT NOT NULL,
    seen_by TEXT,
    created_at INTEGER NOT NULL,
    ended_at INTEGER,
    ended_why TEXT,                 -- silent, succeeded, stopped, stopped_running
    last_beat_at INTEGER,
    cleaned_at INTEGER,
    drain_deadline INTEGER,
    PRIMARY KEY (id)
) STRICT;
-- One row of a name that is not ended.
CREATE UNIQUE INDEX nodes_name_not_ended ON nodes (name) WHERE ended_at IS NULL;
CREATE INDEX nodes_state ON nodes (state);

-- The heartbeat of a member that is not ended, in a table of its own: a
-- heartbeat must not wait for the member's writers, which lock the
-- member's row in `nodes` for sharing (C82). On SQLite a Hub writes none.
CREATE TABLE node_beats (
    node_id TEXT NOT NULL,
    beat_at INTEGER NOT NULL,
    published TEXT,
    PRIMARY KEY (node_id)
) STRICT;

-- One row per space, made when first needed: the lock of the space's
-- decisions over several nodes, the number that says its spec changed,
-- its minimum, and the node that holds it alone (C84, C86, C99). No
-- declared key to `spaces`: a piece that writes these rows removes them
-- with the space.
CREATE TABLE space_placement (
    space_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    wanted INTEGER NOT NULL,
    minimum INTEGER NOT NULL,
    holder TEXT,
    PRIMARY KEY (space_id)
) STRICT;
