-- Takes migrations 40 to 43 out of a PostgreSQL database, for the tests of
-- an upgrade: see `UNDO_ON_POSTGRES`, and `tests/e2e/upgrade.sh`.
DROP TABLE cargo_cache_generations;
DROP TABLE space_generated_values;
DROP TABLE space_offers;
DROP TABLE volume_former_users;
DROP TABLE volume_mounts;
DROP TABLE galaxy_volumes;
DROP TABLE galaxy_members;
ALTER TABLE spaces DROP CONSTRAINT spaces_one_owner;
ALTER TABLE spaces DROP COLUMN galaxy_id;
ALTER TABLE spaces ALTER COLUMN owner_id SET NOT NULL;
DROP TABLE galaxies;
ALTER TABLE access_rules DROP COLUMN galaxy_bound;
ALTER TABLE grants DROP COLUMN owner_kind;
ALTER TABLE grants DROP COLUMN control_revision;
DROP INDEX space_notify_owner;
ALTER TABLE space_notify DROP COLUMN owner_kind;
DELETE FROM roles WHERE kind = 'galaxy';
ALTER TABLE roles DROP COLUMN space_role;
UPDATE access_revision SET value = value - 1;
DELETE FROM schema_migrations WHERE number IN (40, 41, 42, 43);
