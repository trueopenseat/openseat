-- Migration 18: the installation's id (stage 5, piece 5.1-C2; C45, C48).
-- The twin of migrations/sqlite/0018_installation.sql: one row, made here.
-- gen_random_uuid() is the server's own (version 13 and later): no
-- extension is used.

CREATE TABLE installation (
    id text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    PRIMARY KEY (id)
);

INSERT INTO installation (id, created_at)
    VALUES (replace(gen_random_uuid()::text, '-', ''),
            (extract(epoch FROM clock_timestamp()) * 1000)::bigint);
