-- Migration 11: following a branch (stage 3a, milestone 3a.3).
--
-- Conventions as in migration 1. Columns only; nothing is rebuilt.

-- Whether the space follows its source: polls the ref with the account of
-- `set_by` and deploys when it moves. `tried_commit` is the commit last
-- tried, by following or by a person, and `tries` how often;
-- `tried_given_up` is set when following will not try it again.
-- `stopped_reason` says why following stopped, while it is off because
-- it stopped.
ALTER TABLE sources ADD COLUMN follow INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sources ADD COLUMN tried_commit TEXT;
ALTER TABLE sources ADD COLUMN tries INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sources ADD COLUMN tried_given_up INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sources ADD COLUMN stopped_reason TEXT;
CREATE INDEX sources_follow ON sources (follow);

-- What started a deployment: `request`, or `follow`.
ALTER TABLE deployments ADD COLUMN trigger TEXT NOT NULL DEFAULT 'request';

-- The last sign-in in person: with a password or through a provider, in
-- the browser or for the CLI. NULL until the first one after this
-- migration.
ALTER TABLE users ADD COLUMN last_signin_at INTEGER;

-- The commit a mail of the kind `follow_failed` is about. Such a row names
-- the source owner by id in `entry`, and has no run.
ALTER TABLE mail_outbox ADD COLUMN commit_id TEXT;

-- The mails about commits that following gave up on, per space and hour:
-- bounded on their own, apart from the mails about runs.
ALTER TABLE mail_counts ADD COLUMN follow INTEGER NOT NULL DEFAULT 0;
