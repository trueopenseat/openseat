-- Takes migrations 39 to 21 out of a PostgreSQL database, newest first,
-- for the tests of an upgrade: what is left is the schema of migration
-- 20, from before the members of a cluster. Run after
-- crates/openseat-store/src/undo_galaxies_postgres.sql, which takes out the
-- migrations after 39, with the schema first on the search path.
--
-- tests/e2e/upgrade.sh runs it on an installed Hub's database, and
-- crates/openseat-hub/tests/e2e_postgres.rs on every pull request; the
-- latter fails until a new migration is taken out here or there. Each
-- migration's statements end with the DELETE of its record.
--
-- What is outside the database is the caller's part: without migration 24
-- the environments' trees are looked for under the bare key, so each needs
-- that name in the data directory, as a release from before it left them.
DROP TABLE roles;
DROP TABLE access_revision;
ALTER TABLE groups DROP COLUMN server_role;
DELETE FROM schema_migrations WHERE number = 39;

DROP TABLE hub_lock;
DELETE FROM schema_migrations WHERE number = 38;

DROP INDEX remote_instances_member;
DROP TABLE remote_room;
DROP TABLE remote_capacity;
DELETE FROM schema_migrations WHERE number = 37;

DROP TABLE remote_sweeps;
DELETE FROM schema_migrations WHERE number = 36;

DROP TABLE member_pods;
DROP INDEX remote_instances_ended;
DROP INDEX remote_instances_holder;
DROP TABLE remote_instances;
DELETE FROM schema_migrations WHERE number = 35;

ALTER TABLE schema_migrations DROP COLUMN release_serial;
DELETE FROM schema_migrations WHERE number = 34;

ALTER TABLE nodes DROP COLUMN drained_at;
DELETE FROM schema_migrations WHERE number = 33;

ALTER TABLE deployments DROP COLUMN notify_written;
DELETE FROM schema_migrations WHERE number = 32;

DROP TABLE notify_outbox;
DROP TABLE space_notify;
ALTER TABLE sources DROP COLUMN early_polled_at;
ALTER TABLE sources DROP COLUMN poll_requested_at;
ALTER TABLE runs DROP COLUMN hook_id;
DROP TABLE space_hooks;
DELETE FROM schema_migrations WHERE number = 31;

ALTER TABLE installation DROP COLUMN confirmed_by;
ALTER TABLE installation DROP COLUMN confirmed_at;
DELETE FROM schema_migrations WHERE number = 30;

ALTER TABLE changes DROP COLUMN note;
DELETE FROM schema_migrations WHERE number = 29;

DROP INDEX review_proofs_session_id;
DROP TABLE review_proofs;
DELETE FROM schema_migrations WHERE number = 28;

DROP TABLE reviews;
DELETE FROM schema_migrations WHERE number = 27;

DROP TABLE dashboard_tokens;
DROP TABLE dashboard_codes;
DELETE FROM schema_migrations WHERE number = 26;

ALTER TABLE bound_instances DROP COLUMN count;
DELETE FROM schema_migrations WHERE number = 25;

DROP TABLE cache_claims;
DROP TABLE old_trees;
DROP TABLE environment_builds;
DROP TABLE environment_claims;
DELETE FROM schema_migrations WHERE number = 24;

DROP TABLE bound_instances;
DROP TABLE placement_entries;
DELETE FROM schema_migrations WHERE number = 23;

ALTER TABLE runs DROP COLUMN has_deadline;
DELETE FROM schema_migrations WHERE number = 22;

DROP TABLE space_placement;
DROP TABLE node_beats;
DROP TABLE nodes;
DELETE FROM schema_migrations WHERE number = 21;
