-- Migration 30: the one confirmation before a second node serves (stage
-- 5, piece 5.2c3; C98).
--
-- The installation row records that an administrator has confirmed that
-- its spaces may run on several nodes: when, and by whom. Both are NULL
-- until `openseat admin nodes confirm --yes` (or the API's `POST`) is
-- made. Its twin is migrations/sqlite/0030_confirm.sql.
ALTER TABLE installation ADD COLUMN confirmed_at bigint;
ALTER TABLE installation ADD COLUMN confirmed_by text COLLATE "C";
