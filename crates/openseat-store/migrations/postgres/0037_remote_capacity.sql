-- Migration 37: what a remote kind's backend counts against its limits,
-- and the scan of a member's rows (stage 6, piece 6.3-A; C34, C37).
--
-- The SQLite twin of this file has the same number; this one is its
-- translation, the backfill written in PostgreSQL's own JSON functions.
--
-- New tables, a backfill of one of them, and one index on
-- `remote_instances`. The index is not new-tables-only (C105): its build takes a
-- lock that holds writes of the table back while it reads the table.
-- The migration runner applies each migration in one transaction, so
-- `CREATE INDEX CONCURRENTLY` cannot be used. The table holds one row
-- for each pod of the cluster (hundreds at most), so the build is short,
-- and the statement waits at most the runner's 5 seconds for its lock
-- before the migration is tried again, so it never queues behind a long
-- transaction.
--
-- `remote_capacity` has one row for each remote backend: the record whose
-- lock the insert of a row takes last, after the space's row and its
-- placement row, so that the count of the backend's open rows and the
-- insert are one step among every Hub process. `remote_room` keeps the
-- memory each row of `remote_instances` was counted with; a row without
-- one counts no memory. No key is declared from other tables' columns, as
-- in migration 35: a room row goes with the age of its instance's row.
CREATE TABLE remote_capacity (
    backend text COLLATE "C" NOT NULL,
    PRIMARY KEY (backend)
);

CREATE TABLE remote_room (
    id text COLLATE "C" NOT NULL,
    memory bigint NOT NULL,
    PRIMARY KEY (id)
);

-- The backfill: the open rows made before this migration count what their
-- pods take, read from the pod each row records it sent (`sent_pod`): the
-- sum of the memory limits of the pod's containers, the agent's included,
-- which is what the counted insert records for a pod made after it
-- (the application's memory and the agent's 64 MiB). A limit is read in
-- bytes, or with the suffix Ki, Mi, Gi or Ti, as the Hub writes them; any
-- other form counts 0. A row without a recorded pod (its pod was never
-- asked for) counts no memory, as before. The recorded pod is the Hub's
-- own JSON text (`Sent::to_text`), which every later look at the pod reads
-- as JSON too; PostgreSQL 15 has no test of a text's validity, so the
-- text is read as JSON without one.
INSERT INTO remote_room (id, memory)
SELECT limits.id, COALESCE(sum(
    CASE
        WHEN limits.q ~ '^[0-9]{1,15}$' THEN limits.q::bigint
        WHEN limits.q ~ '^[0-9]{1,12}Ki$' THEN left(limits.q, -2)::bigint * 1024
        WHEN limits.q ~ '^[0-9]{1,9}Mi$' THEN left(limits.q, -2)::bigint * 1048576
        WHEN limits.q ~ '^[0-9]{1,6}Gi$' THEN left(limits.q, -2)::bigint * 1073741824
        WHEN limits.q ~ '^[0-9]{1,3}Ti$' THEN left(limits.q, -2)::bigint * 1099511627776
        ELSE 0
    END), 0)
FROM (
    SELECT r.id AS id, c.value -> 'resources' -> 'limits' ->> 'memory' AS q
    FROM remote_instances r
    CROSS JOIN LATERAL jsonb_array_elements(
        CASE WHEN jsonb_typeof(r.sent_pod::jsonb -> 'pod' -> 'spec' -> 'containers') = 'array'
            THEN r.sent_pod::jsonb -> 'pod' -> 'spec' -> 'containers'
            ELSE '[]'::jsonb END) AS c
    WHERE r.state <> 'closed' AND r.sent_pod IS NOT NULL
) AS limits
GROUP BY limits.id
ON CONFLICT (id) DO NOTHING;

-- The cleaning of a member gives its rows to the cleaner by the member's
-- id alone (C34).
CREATE INDEX remote_instances_member ON remote_instances (member_id);
