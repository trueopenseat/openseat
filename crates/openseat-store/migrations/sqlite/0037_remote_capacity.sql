-- Migration 37: what a remote kind's backend counts against its limits,
-- and the scan of a member's rows (stage 6, piece 6.3-A; C34, C37).
--
-- The PostgreSQL twin of this file has the same number and is its
-- translation; the backfill there is written in PostgreSQL's own JSON
-- functions.
--
-- New tables, a backfill of one of them, and one index on
-- `remote_instances`. The index is not new-tables-only (C105): SQLite has one
-- writer, so the build simply runs in the migration's transaction.
--
-- `remote_capacity` has one row for each remote backend: the record whose
-- lock the insert of a row takes last, after the space's row and its
-- placement row, so that the count of the backend's open rows and the
-- insert are one step among every Hub process. `remote_room` keeps the
-- memory each row of `remote_instances` was counted with; a row without
-- one counts no memory. No key is declared from other tables' columns, as
-- in migration 35: a room row goes with the age of its instance's row.
CREATE TABLE remote_capacity (
    backend TEXT NOT NULL,
    PRIMARY KEY (backend)
) STRICT;

CREATE TABLE remote_room (
    id TEXT NOT NULL,
    memory INTEGER NOT NULL,
    PRIMARY KEY (id)
) STRICT;

-- The backfill: the open rows made before this migration count what their
-- pods take, read from the pod each row records it sent (`sent_pod`): the
-- sum of the memory limits of the pod's containers, the agent's included,
-- which is what the counted insert records for a pod made after it
-- (the application's memory and the agent's 64 MiB). A limit is read in
-- bytes, or with the suffix Ki, Mi, Gi or Ti, as the Hub writes them; any
-- other form counts 0. A row without a recorded pod (its pod was never
-- asked for) counts no memory, as before.
INSERT OR IGNORE INTO remote_room (id, memory)
SELECT limits.id, COALESCE(SUM(
    CASE
        WHEN limits.q GLOB '[0-9]*' AND limits.q NOT GLOB '*[^0-9]*'
            AND length(limits.q) <= 15
            THEN CAST(limits.q AS INTEGER)
        WHEN limits.q GLOB '[0-9]*Ki' AND substr(limits.q, 1, length(limits.q) - 2) NOT GLOB '*[^0-9]*'
            AND length(limits.q) <= 14
            THEN CAST(substr(limits.q, 1, length(limits.q) - 2) AS INTEGER) * 1024
        WHEN limits.q GLOB '[0-9]*Mi' AND substr(limits.q, 1, length(limits.q) - 2) NOT GLOB '*[^0-9]*'
            AND length(limits.q) <= 11
            THEN CAST(substr(limits.q, 1, length(limits.q) - 2) AS INTEGER) * 1048576
        WHEN limits.q GLOB '[0-9]*Gi' AND substr(limits.q, 1, length(limits.q) - 2) NOT GLOB '*[^0-9]*'
            AND length(limits.q) <= 8
            THEN CAST(substr(limits.q, 1, length(limits.q) - 2) AS INTEGER) * 1073741824
        WHEN limits.q GLOB '[0-9]*Ti' AND substr(limits.q, 1, length(limits.q) - 2) NOT GLOB '*[^0-9]*'
            AND length(limits.q) <= 5
            THEN CAST(substr(limits.q, 1, length(limits.q) - 2) AS INTEGER) * 1099511627776
        ELSE 0
    END), 0)
FROM (
    SELECT r.id AS id, CAST(json_extract(c.value, '$.resources.limits.memory') AS TEXT) AS q
    FROM remote_instances r, json_each(
        CASE WHEN json_valid(r.sent_pod) THEN r.sent_pod ELSE '{}' END,
        '$.pod.spec.containers') c
    WHERE r.state <> 'closed' AND r.sent_pod IS NOT NULL
) AS limits
GROUP BY limits.id;

-- The cleaning of a member gives its rows to the cleaner by the member's
-- id alone (C34).
CREATE INDEX remote_instances_member ON remote_instances (member_id);
