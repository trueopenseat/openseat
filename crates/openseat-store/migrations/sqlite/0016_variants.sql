-- Migration 16: variants of documents (stage 3d, piece 3d.2-A1). The
-- design calls it migration 15; stage 3c took an earlier number.
--
-- Conventions as in migration 1. The empty text `''` is the default
-- rendering wherever a variant is named. Two tables are rebuilt to take
-- the variant into their key; every existing row is the default's.

-- The variant a run renders.
ALTER TABLE runs ADD COLUMN variant TEXT NOT NULL DEFAULT '';
CREATE INDEX runs_space_id_variant ON runs (space_id, variant);

-- The variant an output was rendered for.
ALTER TABLE outputs ADD COLUMN variant TEXT NOT NULL DEFAULT '';

-- The output each variant serves. The default's stays in
-- `spaces.current_output_id`; this table holds variants only. A row is
-- deleted when the variant's complete values change, so that a name
-- never serves a rendering of other values.
CREATE TABLE variant_outputs (
    space_id TEXT NOT NULL REFERENCES spaces (id),
    variant TEXT NOT NULL,
    output_id TEXT NOT NULL REFERENCES outputs (id),
    PRIMARY KEY (space_id, variant)
) STRICT;
CREATE INDEX variant_outputs_output_id ON variant_outputs (output_id);

-- A variant that left the settings: its complete values at its removal,
-- as JSON, and when. Written from piece 3d.2-A2 on.
CREATE TABLE variants_gone (
    space_id TEXT NOT NULL REFERENCES spaces (id),
    variant TEXT NOT NULL,
    params TEXT NOT NULL,
    gone_at INTEGER NOT NULL,
    PRIMARY KEY (space_id, variant)
) STRICT;

-- The mails of a variant's runs name it.
ALTER TABLE mail_outbox ADD COLUMN variant TEXT NOT NULL DEFAULT '';

-- `schedules` and `space_mail`, keyed by the space and the variant.
CREATE TABLE schedules_new (
    space_id TEXT NOT NULL REFERENCES spaces (id),
    variant TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    key TEXT NOT NULL,
    mark INTEGER NOT NULL,
    paused INTEGER NOT NULL DEFAULT 0,
    last_fired_at INTEGER,
    last_run_id TEXT,
    next_at INTEGER,
    PRIMARY KEY (space_id, variant)
) STRICT;
INSERT INTO schedules_new (space_id, variant, created_at, updated_at, revision, key, mark,
    paused, last_fired_at, last_run_id, next_at)
SELECT space_id, '', created_at, updated_at, revision, key, mark, paused, last_fired_at,
    last_run_id, next_at
FROM schedules;
DROP TABLE schedules;
ALTER TABLE schedules_new RENAME TO schedules;
CREATE INDEX schedules_next_at ON schedules (next_at);
CREATE INDEX schedules_mark ON schedules (mark);

CREATE TABLE space_mail_new (
    space_id TEXT NOT NULL REFERENCES spaces (id),
    variant TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    on_success TEXT NOT NULL,
    on_failure TEXT NOT NULL,
    set_by TEXT,
    PRIMARY KEY (space_id, variant)
) STRICT;
INSERT INTO space_mail_new (space_id, variant, created_at, updated_at, revision, on_success,
    on_failure, set_by)
SELECT space_id, '', created_at, updated_at, revision, on_success, on_failure, set_by
FROM space_mail;
DROP TABLE space_mail;
ALTER TABLE space_mail_new RENAME TO space_mail;
