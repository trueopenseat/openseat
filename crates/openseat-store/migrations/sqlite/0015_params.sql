-- Migration 15: parameters of jobs (stage 3d, piece 3d.1-A). The design
-- calls it migration 14; stage 3c took that number.
--
-- Conventions as in migration 1. Columns only; nothing is rebuilt.

-- The parameters a version declares, as JSON: name to type, default and
-- choices. `{}` for a version without `[params]` and for every version
-- made before this migration.
ALTER TABLE versions ADD COLUMN params TEXT NOT NULL DEFAULT '{}';

-- The complete values of a run, given and defaulted, as JSON. NULL for a
-- run of a version without declarations and for every run made before
-- this migration. Written from piece 3d.1-B on.
ALTER TABLE runs ADD COLUMN params TEXT;

-- 1 when the request that made the run gave values. Such a run gets no
-- owner's token unless the space's owner asked for it (C27). Written from
-- piece 3d.1-B on.
ALTER TABLE runs ADD COLUMN params_given INTEGER NOT NULL DEFAULT 0;
