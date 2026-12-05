-- Migration 18 on Postgres: the podman kind (stage 4.3, piece 4.3-D). A
-- space's container-side id (C76), the image of a version (C81), and what
-- the Hub found in each image.
--
-- The twin of `migrations/sqlite/0018_podman.sql`, translated by the rules
-- of the baseline: texts are `text COLLATE "C"`, integers are `bigint`,
-- and there is no `STRICT`. The test `migration_18_is_sqlite_s_translated`
-- compares the two files statement by statement.

-- Given the first time anything is prepared for the space on a `podman`
-- backend; freed with the space. Unique among spaces that have one;
-- spaces without one are many, since both databases treat NULLs in a
-- unique index as distinct.
ALTER TABLE spaces ADD COLUMN container_uid bigint;
CREATE UNIQUE INDEX spaces_container_uid ON spaces (container_uid);

-- The image id a version runs on. No declared key to `images`: the row
-- is kept while a version needs it, and the image itself may be gone.
ALTER TABLE versions ADD COLUMN image_id text COLLATE "C";

-- What the Hub found in each image id it has seen.
CREATE TABLE images (
    image_id text COLLATE "C" PRIMARY KEY NOT NULL,
    name text COLLATE "C" NOT NULL,             -- the configured name when first seen
    backend text COLLATE "C" NOT NULL,
    first_seen_at bigint NOT NULL,
    checked_at bigint NOT NULL,
    os text COLLATE "C" NOT NULL,
    os_version text COLLATE "C" NOT NULL,
    arch text COLLATE "C" NOT NULL,
    interpreters text COLLATE "C" NOT NULL,     -- JSON, as configured when first seen
    tools text COLLATE "C" NOT NULL,            -- JSON
    r_platform text COLLATE "C",
    state text COLLATE "C" NOT NULL,            -- usable, unusable
    reason text COLLATE "C"
);
