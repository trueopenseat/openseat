-- Migration 9: the scheduler (stage 3a, milestone 3a.1).
--
-- Conventions as in migration 1. The fields of a schedule are in the
-- space's settings; this table holds what is not a setting. A row exists
-- while the space's settings hold a schedule: it is written in the same
-- update as the settings, and deleted with them.
--
-- `mark` is the time of the last firing dealt with. A firing is started
-- only by the update that moves `mark` forward, on the condition that it
-- is still earlier, so a firing is never dealt with twice. `key` is the
-- fields and the zone the mark belongs to: when they change, `mark` is
-- set to the time of the change. `last_*` name the last firing that
-- started a run, which outlives the run's record.
CREATE TABLE schedules (
    space_id TEXT PRIMARY KEY NOT NULL REFERENCES spaces (id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    key TEXT NOT NULL,
    mark INTEGER NOT NULL,
    paused INTEGER NOT NULL DEFAULT 0,
    last_fired_at INTEGER,
    -- Not a reference: the run's record may be pruned first.
    last_run_id TEXT
) STRICT;

-- The firing a run of the schedule was started for. Information only.
ALTER TABLE runs ADD COLUMN scheduled_for INTEGER;
