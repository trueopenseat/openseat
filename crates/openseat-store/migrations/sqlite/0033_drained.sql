-- Migration 33: when a member was drained (stage 5, piece 5.2e1).
--
-- The PostgreSQL twin of this file has the same number and is its
-- translation.
--
-- By the rules for migrations that run beside serving members (C105): one
-- nullable column, added without rewriting a table. It is written when a
-- member is drained and kept on the row when the member is declared gone,
-- so that a node that rejoins after that comes back draining.
ALTER TABLE nodes ADD COLUMN drained_at INTEGER;
