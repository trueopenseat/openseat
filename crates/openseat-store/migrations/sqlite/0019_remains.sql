-- Migration 19: what a deletion or a move still has to remove (stage 4,
-- piece 4.1-E, C126), and since when a move holds its space.
--
-- Conventions as in migration 1. Every statement is SQL that both SQLite
-- and Postgres accept, but for `STRICT`, which is SQLite's; the Postgres
-- twin of this file has the same number (C102).

-- Since when a move holds the space: written with the move's first phase
-- and kept while it has one, so that `admin status` says the time the
-- space stopped, not the time of the last start (C126(10)).
ALTER TABLE rebuild_spaces ADD COLUMN held_since INTEGER;

-- The backend a move leaves, written with its first phase, so that a move
-- a stopped Hub left knows its source (C131(2)).
ALTER TABLE rebuild_spaces ADD COLUMN from_backend TEXT;

-- One row for each thing still to be removed: a space's data on a
-- backend, a private environment on its backend, or the Hub's own files
-- of a deleted space with the ids of its logs. No declared key to
-- `spaces`: the rows outlive the space. An empty `backend` names the Hub
-- itself, an empty `item` the thing that has no key of its own.
CREATE TABLE remains (
    space_id TEXT NOT NULL,
    space_name TEXT NOT NULL,
    backend TEXT NOT NULL,
    kind TEXT NOT NULL,             -- data, environment, files
    item TEXT NOT NULL,             -- the environment's key, or empty
    since INTEGER NOT NULL,
    tries INTEGER NOT NULL,
    tried_at INTEGER,
    last_error TEXT,
    logs TEXT NOT NULL,             -- the files row's logs, as JSON, or empty
    PRIMARY KEY (space_id, backend, kind, item)
) STRICT;
CREATE INDEX remains_tried_at ON remains (tried_at);
