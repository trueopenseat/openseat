-- Migration 10: mail (stage 3a, milestone 3a.2).
--
-- Conventions as in migration 1. Three tables are new and one column is
-- added; nothing is rebuilt.

-- A user's own switch: true means the Hub sends them no mail at all.
ALTER TABLE users ADD COLUMN mail_off INTEGER NOT NULL DEFAULT 0;

-- Whether the user's address is known to be theirs: their sign-in
-- provider said so (`email_verified`), or an administrator set it. Only
-- such addresses are mailed, unless `email.unverified_addresses` is set.
-- An existing account linked to no provider has an address an
-- administrator set; one linked to a provider took it from the provider,
-- which was not asked whether it had verified it.
ALTER TABLE users ADD COLUMN email_verified INTEGER NOT NULL DEFAULT 0;
UPDATE users SET email_verified = 1 WHERE id NOT IN (SELECT user_id FROM identities);

-- A space's mail settings, set through the API by its owner and never read
-- from a bundle. `on_success` and `on_failure` are JSON lists of entries:
-- `owner`, `collaborators`, `viewers` or an address. No row: no mail.
-- `set_by` is not a reference: the settings outlive the account.
CREATE TABLE space_mail (
    space_id TEXT PRIMARY KEY NOT NULL REFERENCES spaces (id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    on_success TEXT NOT NULL,
    on_failure TEXT NOT NULL,
    set_by TEXT
) STRICT;

-- Mails still to be sent: one row per entry of a list, written in the same
-- update as the end of the run. A row names a role or an address, not a
-- person; who receives the mail is worked out when it is sent.
--
-- `run_id` is not a reference: the run's record may be pruned first, so
-- what the mail tells of the run is kept here (`version_number` to
-- `finished_at`). `deployment_id` is for a later milestone and unset.
-- `done` is a JSON list of the addresses already dealt with for the run,
-- written on every row of the run that is left after each mail sent, so
-- that a mail tried again, or one left when the Hub stopped, goes to one
-- person at most once more: only the mail being sent at the moment the
-- Hub stopped can go twice. `given_up` counts the mails of the run that
-- were given up. Rows are deleted when sent or given up.
CREATE TABLE mail_outbox (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    run_id TEXT,
    deployment_id TEXT,
    entry TEXT NOT NULL,
    kind TEXT NOT NULL,
    attempts INTEGER NOT NULL,
    next_attempt_at INTEGER NOT NULL,
    version_number INTEGER NOT NULL,
    result TEXT NOT NULL,
    reason TEXT,
    started_at INTEGER,
    finished_at INTEGER,
    done TEXT NOT NULL,
    given_up INTEGER NOT NULL
) STRICT;
CREATE INDEX mail_outbox_next_attempt_at ON mail_outbox (next_attempt_at);
CREATE INDEX mail_outbox_space_id ON mail_outbox (space_id);
CREATE INDEX mail_outbox_run_id ON mail_outbox (run_id);

-- Mails sent and dropped per clock hour: per space, and for the whole Hub
-- with `space_id` NULL. `hour` is the hour's start, in milliseconds.
-- `space_id` is not a reference; a space's rows go with the space. For a
-- space, `sent` leaves out the owner's failure mails, which are exempt
-- from its limit; `exempt` counts those, bounded on their own.
CREATE TABLE mail_counts (
    space_id TEXT,
    hour INTEGER NOT NULL,
    sent INTEGER NOT NULL,
    dropped INTEGER NOT NULL,
    exempt INTEGER NOT NULL,
    UNIQUE (space_id, hour)
) STRICT;
CREATE INDEX mail_counts_hour ON mail_counts (hour);
