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
--
-- `next_at` is the first firing after `mark`, as the scheduler worked it
-- out, so that a look at the schedules reads only those that are due;
-- NULL until it is worked out again after a change of the row, and the
-- largest integer for a schedule that does not fire or does not parse.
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
    last_run_id TEXT,
    next_at INTEGER
) STRICT;

CREATE INDEX schedules_next_at ON schedules (next_at);
-- For the look's search for marks written while the clock was ahead.
CREATE INDEX schedules_mark ON schedules (mark);

-- The firing a run of the schedule was started for. Information only.
ALTER TABLE runs ADD COLUMN scheduled_for INTEGER;
