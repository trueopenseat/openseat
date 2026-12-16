-- Migration 37: what a remote kind's backend counts against its limits,
-- and the scan of a member's rows (stage 6, piece 6.3-A; C34, C37).
--
-- The SQLite twin of this file has the same number; this one is its
-- translation.
--
-- Only new tables and an index are made (C105), so no statement waits for
-- a table a serving member uses.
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

-- The cleaning of a member gives its rows to the cleaner by the member's
-- id alone (C34).
CREATE INDEX remote_instances_member ON remote_instances (member_id);
