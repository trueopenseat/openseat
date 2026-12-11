-- Migration 32: the mark that a deployment's end was told to its space's
-- notification (webhooks, W4).
--
-- Number 30 is taken by another piece that is not merged yet, and 31 is the
-- hooks (W1); the numbers only have to rise. The PostgreSQL twin of this
-- file has the same number and is its translation.
--
-- By the rules for migrations that run beside serving members (C105): one
-- column with a constant default, added without rewriting a table. The
-- deployments that have ended are marked, so that no end from before the
-- upgrade is told after it.
ALTER TABLE deployments ADD COLUMN notify_written INTEGER NOT NULL DEFAULT 0;
UPDATE deployments SET notify_written = 1 WHERE state IN ('succeeded', 'failed', 'cancelled');
