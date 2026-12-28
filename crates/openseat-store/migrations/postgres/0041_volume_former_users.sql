-- Migration 41: who used a volume before (GX-23, GX-24 of the design of
-- galaxies).
--
-- The SQLite twin of this file has the same number; this one is its
-- translation.
--
-- A mount ends in the database before the units that have it are replaced,
-- and until then they still read and write the volume. A row of
-- `volume_former_users` says so: the write that ends a mount, or makes it
-- read-only, stores the row with it. While the row is there no other space
-- becomes the writer of the volume, if `wrote`, and its tree is not
-- removed. The Hub deletes the row when no such unit can be left.
--
-- `wanted` is the space's number in `space_placement` up to which its units
-- may have the mount. `why` is `unmounted`, `read_only`, `left` (the space
-- left the galaxy) or `deleted` (the space is gone). The space is not
-- referenced: the row outlives it.
CREATE TABLE volume_former_users (
    volume_id text COLLATE "C" NOT NULL REFERENCES galaxy_volumes (id) DEFERRABLE INITIALLY IMMEDIATE,
    space_id text COLLATE "C" NOT NULL,
    wrote boolean NOT NULL,
    wanted bigint NOT NULL,
    ended_at bigint NOT NULL,
    why text COLLATE "C" NOT NULL,
    PRIMARY KEY (volume_id, space_id, wrote)
);
CREATE INDEX volume_former_users_space_id ON volume_former_users (space_id);
