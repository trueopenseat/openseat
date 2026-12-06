-- Migration 19 on Postgres: what a deletion or a move still has to remove
-- (stage 4, piece 4.1-E, C126), and since when a move holds its space.
--
-- The twin of `migrations/sqlite/0019_remains.sql`, translated by the
-- rules of the baseline: texts are `text COLLATE "C"`, integers are
-- `bigint`, and there is no `STRICT`. The test
-- `migration_19_is_sqlite_s_translated` compares the two files statement
-- by statement.

-- Since when a move holds the space: written with the move's first phase
-- and kept while it has one, so that `admin status` says the time the
-- space stopped, not the time of the last start (C126(10)).
ALTER TABLE rebuild_spaces ADD COLUMN held_since bigint;

-- The backend a move leaves, written with its first phase, so that a move
-- a stopped Hub left knows its source (C131(2)).
ALTER TABLE rebuild_spaces ADD COLUMN from_backend text COLLATE "C";

-- One row for each thing still to be removed: a space's data on a
-- backend, a private environment on its backend, or the Hub's own files
-- of a deleted space with the ids of its logs. No declared key to
-- `spaces`: the rows outlive the space. An empty `backend` names the Hub
-- itself, an empty `item` the thing that has no key of its own.
CREATE TABLE remains (
    space_id text COLLATE "C" NOT NULL,
    space_name text COLLATE "C" NOT NULL,
    backend text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,             -- data, environment, files
    item text COLLATE "C" NOT NULL,             -- the environment's key, or empty
    since bigint NOT NULL,
    tries bigint NOT NULL,
    tried_at bigint,
    last_error text COLLATE "C",
    logs text COLLATE "C" NOT NULL, -- the files row's logs, as JSON, or empty
    PRIMARY KEY (space_id, backend, kind, item)
);
CREATE INDEX remains_tried_at ON remains (tried_at);
