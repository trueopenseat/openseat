-- Migration 38: the installation's Hubs take `hub.lock` (stage 6, piece
-- 6.4-D; C89, C94).
--
-- The PostgreSQL twin of this file has the same number and is its
-- translation.
--
-- From this migration on, every Hub of the installation that serves a
-- `kubernetes` backend holds `hub.lock` on the shared volume: a Hub
-- outside the cluster and a Hub inside it alike. One row says so. A Hub
-- outside the cluster refuses a database without it, and this migration is
-- recorded as one that no binary may run beside without knowing it
-- (`crate::releases::MUST_KNOW`): a Hub of a release before 6.4-D, which
-- takes no lock, refuses the database once it is here, so that a move
-- between the modes never leaves a Hub that does not take the lock.
--
-- `since` is when the migration ran, in milliseconds. The table is not
-- copied by `db copy`: the target's migrations make its own row.
CREATE TABLE hub_lock (
    id INTEGER NOT NULL CHECK (id = 1),
    since INTEGER NOT NULL,
    PRIMARY KEY (id)
) STRICT;

INSERT INTO hub_lock (id, since)
    VALUES (1, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER));
