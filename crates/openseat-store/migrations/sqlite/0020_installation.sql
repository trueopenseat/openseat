-- Migration 20: the installation's id (stage 5, piece 5.1-C2; C45, C48).
--
-- Conventions as in migration 1. One row, made here. The id is copied with
-- the data when an installation moves to another database, and is also
-- kept in the data directory, so that a Hub refuses a data directory of
-- another installation. Its twin is migrations/postgres/0020_installation.sql.

CREATE TABLE installation (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

INSERT INTO installation (id, created_at)
    VALUES (lower(hex(randomblob(16))),
            CAST(round((julianday('now') - 2440587.5) * 86400000) AS INTEGER));
