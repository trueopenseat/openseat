-- Migration 22: whether a run has a deadline (stage 5, piece 5.2d1, C79).
--
-- A run is held by the member its row names (`runs.node_id`, there since
-- stage 2a). This column says whether the run was started with a deadline
-- that its holder moves: a run without one is never tried again by the
-- Hub itself when its holder is gone, because it may still be running.
-- Every row written before this migration, and every row a member of the
-- release before writes beside it, has no deadline: the default says so.
ALTER TABLE runs ADD COLUMN has_deadline INTEGER NOT NULL DEFAULT 0;
