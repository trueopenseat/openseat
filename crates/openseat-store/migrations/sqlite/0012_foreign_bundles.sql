-- Migration 12: the Hub API additions of stage 3b, step 1.
--
-- Conventions as in migration 1.

-- A space may be created without a type: `type` and `kind` are the empty
-- text until its first deployment sets them. Nothing changes in the
-- columns for that.
--
-- The name and number another program knows a space by. `external_id` is
-- given by the Hub from `external_ids`, which only grows, so a number is
-- never used twice, also after its space is deleted. A non-empty external
-- name is unique per owner.
ALTER TABLE spaces ADD COLUMN external_name TEXT;
ALTER TABLE spaces ADD COLUMN external_id INTEGER;
CREATE UNIQUE INDEX spaces_external_id ON spaces (external_id);
CREATE UNIQUE INDEX spaces_owner_external_name ON spaces (owner_id, external_name)
    WHERE external_name IS NOT NULL AND external_name <> '';

-- The last external number given. One row.
CREATE TABLE external_ids (
    only INTEGER PRIMARY KEY NOT NULL CHECK (only = 1),
    last INTEGER NOT NULL
) STRICT;
INSERT INTO external_ids (only, last) VALUES (1, 0);

-- A foreign bundle a space holds until a deployment converts it or it
-- expires. A space holds one per uploader, and besides those the ones
-- that deployments not yet over name; the Hub bounds their number. The
-- archive is the file `<data-dir>/held/<space_id>/<id>.tar.gz`.
CREATE TABLE foreign_bundles (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    format TEXT NOT NULL,
    size INTEGER NOT NULL,
    uploaded_by TEXT NOT NULL REFERENCES users (id),
    expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX foreign_bundles_space_id ON foreign_bundles (space_id);
CREATE INDEX foreign_bundles_uploaded_by ON foreign_bundles (uploaded_by);
CREATE INDEX foreign_bundles_expires_at ON foreign_bundles (expires_at);

-- A deployment of a foreign bundle has no bundle until its `convert`
-- phase stores one, so `bundle_id` may now be unset. The table is rebuilt
-- for that. `foreign_bundle_id` names the held archive; it is not a
-- reference, because the archive is deleted once used. `keep_settings`
-- is whether the space keeps its current settings.
CREATE TABLE deployments_new (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    bundle_id TEXT REFERENCES bundles (id),
    user_id TEXT NOT NULL REFERENCES users (id),
    state TEXT NOT NULL,
    error_code TEXT,
    fault TEXT,
    version_id TEXT REFERENCES versions (id),
    finished_at INTEGER,
    node_id TEXT NOT NULL,
    run_id TEXT REFERENCES runs (id),
    source_repository TEXT,
    source_ref TEXT,
    source_commit TEXT,
    trigger TEXT NOT NULL DEFAULT 'request',
    foreign_bundle_id TEXT,
    keep_settings INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO deployments_new (id, created_at, updated_at, revision, space_id, bundle_id, user_id,
    state, error_code, fault, version_id, finished_at, node_id, run_id, source_repository,
    source_ref, source_commit, trigger)
SELECT id, created_at, updated_at, revision, space_id, bundle_id, user_id, state, error_code,
    fault, version_id, finished_at, node_id, run_id, source_repository, source_ref,
    source_commit, trigger
FROM deployments;
DROP TABLE deployments;
ALTER TABLE deployments_new RENAME TO deployments;
CREATE INDEX deployments_space_id ON deployments (space_id);
CREATE INDEX deployments_bundle_id ON deployments (bundle_id);
CREATE INDEX deployments_user_id ON deployments (user_id);
CREATE INDEX deployments_version_id ON deployments (version_id);
CREATE INDEX deployments_run_id ON deployments (run_id);
