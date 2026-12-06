-- Migration 18 on Postgres: the podman kind (stage 4.3, piece 4.3-D). The
-- container-side ids of spaces (C76, C125(1)), the image of a version and
-- of an environment (C81), and what the Hub found in each image.
--
-- The twin of `migrations/sqlite/0018_podman.sql`, translated by the rules
-- of the baseline: texts are `text COLLATE "C"`, integers are `bigint`,
-- and there is no `STRICT`. The test `migration_18_is_sqlite_s_translated`
-- compares the two files statement by statement.

-- Each container-side id given to a space, with that space and a state:
-- `in_use` while the space exists, `releasing` from the deletion of its
-- row (in the same transaction) until the Hub has removed everything the
-- id owns on the host and releases it. An id in either state is given to
-- nobody else. No key to `spaces`: the id outlives the space's row.
CREATE TABLE container_uids (
    uid bigint PRIMARY KEY NOT NULL,
    space_id text COLLATE "C" NOT NULL UNIQUE,
    state text COLLATE "C" NOT NULL             -- in_use, releasing
);

-- The image id a version and an environment are on. No declared key to
-- `images`: the row is kept while one of them needs it, and the image
-- itself may be gone.
ALTER TABLE versions ADD COLUMN image_id text COLLATE "C";
CREATE INDEX versions_image_id ON versions (image_id);
ALTER TABLE environments ADD COLUMN image_id text COLLATE "C";
CREATE INDEX environments_image_id ON environments (image_id);

-- What the Hub found in each image id it has seen on a backend. A row
-- goes once nothing refers to its id and the image is gone from the host.
CREATE TABLE images (
    backend text COLLATE "C" NOT NULL,
    image_id text COLLATE "C" NOT NULL,
    name text COLLATE "C" NOT NULL,             -- the configured name when first seen
    first_seen_at bigint NOT NULL,
    checked_at bigint NOT NULL,
    os text COLLATE "C" NOT NULL,
    os_version text COLLATE "C" NOT NULL,
    arch text COLLATE "C" NOT NULL,
    interpreters text COLLATE "C" NOT NULL,     -- JSON, as configured when first seen
    tools text COLLATE "C" NOT NULL,            -- JSON
    r_platform text COLLATE "C",
    state text COLLATE "C" NOT NULL,            -- usable, unusable
    reason text COLLATE "C",
    PRIMARY KEY (backend, image_id)
);
