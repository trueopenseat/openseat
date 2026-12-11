-- Migration 30: the one confirmation before a second node serves (stage
-- 5, piece 5.2c3; C98).
--
-- The installation row records that an administrator has confirmed that
-- its spaces may run on several nodes: when, and by whom. Both are NULL
-- until `openseat admin nodes confirm --yes` (or the API's `POST`) is
-- made; no row of an installation with one node is changed in meaning.
-- Its twin is migrations/postgres/0030_confirm.sql.
ALTER TABLE installation ADD COLUMN confirmed_at INTEGER;
ALTER TABLE installation ADD COLUMN confirmed_by TEXT;
