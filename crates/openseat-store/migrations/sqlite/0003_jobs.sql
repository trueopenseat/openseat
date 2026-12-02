-- Migration 3: jobs (stage 2a, milestone 2a.2).
--
-- Conventions as in migration 1. Nothing of stage 1 is rebuilt: two tables
-- are new and two columns are added, both empty for every existing row.

-- One run of a job-kind space. A waiting run and a retry are rows here, so
-- they survive a restart of the Hub.
--
-- `version_id` is not a declared reference: a run record is kept after its
-- version was deleted, with the version's number.
CREATE TABLE runs (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    version_id TEXT NOT NULL,
    version_number INTEGER NOT NULL,
    trigger TEXT NOT NULL,
    retry_of TEXT REFERENCES runs (id),
    attempt INTEGER NOT NULL,
    requested_by TEXT REFERENCES users (id),
    state TEXT NOT NULL,
    -- A retry may not start before this time.
    not_before INTEGER,
    exit_code INTEGER,
    reason TEXT,
    message TEXT,
    started_at INTEGER,
    finished_at INTEGER,
    -- The id that names the run's unit and runtime directory, set when the
    -- run is about to be started.
    instance_id TEXT,
    node_id TEXT NOT NULL
) STRICT;
CREATE INDEX runs_space_id ON runs (space_id);
CREATE INDEX runs_state ON runs (state);
CREATE INDEX runs_retry_of ON runs (retry_of);
CREATE INDEX runs_requested_by ON runs (requested_by);

-- One published output: the tree a run left, at
-- `outputs/<space id>/<output id>` in the data directory.
CREATE TABLE outputs (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    run_id TEXT NOT NULL UNIQUE REFERENCES runs (id),
    version_id TEXT NOT NULL,
    version_number INTEGER NOT NULL,
    size INTEGER NOT NULL,
    file_count INTEGER NOT NULL,
    index_file TEXT NOT NULL,
    -- When it stopped being the space's current output. Unset while it is
    -- current, and for one that never was.
    superseded_at INTEGER
) STRICT;
CREATE INDEX outputs_space_id ON outputs (space_id);

-- The output a job-kind space serves. Refers to `outputs`; not declared,
-- because the two tables refer to each other.
ALTER TABLE spaces ADD COLUMN current_output_id TEXT;

-- The run a deployment or rollback of a document started.
ALTER TABLE deployments ADD COLUMN run_id TEXT REFERENCES runs (id);
CREATE INDEX deployments_run_id ON deployments (run_id);
