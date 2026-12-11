-- Migration 28: what a change says besides its error (DB-31 (4)).
--
-- The twin of `migrations/sqlite/0028_change_note.sql`; the test
-- `migration_28_is_sqlite_s_translated` compares the two files.
--
-- A row written before this migration, and a row a member of the release
-- before writes beside it, has no note: NULL says so. A nullable column
-- with no default is added without rewriting the table.
ALTER TABLE changes ADD COLUMN note text COLLATE "C";
