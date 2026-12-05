-- Migration 18: the podman kind (stage 4.3, piece 4.3-D). The
-- container-side ids of spaces (C76, C125(1)), the image of a version
-- and of an environment (C81), and what the Hub found in each image.
--
-- Conventions as in migration 1. Every statement is SQL that both SQLite
-- and Postgres accept, but for `STRICT`, which is SQLite's; the Postgres
-- twin of this file has the same number (C102).

-- Each container-side id given to a space, with that space and a state:
-- `in_use` while the space exists, `releasing` from the deletion of its
-- row (in the same transaction) until the Hub has removed everything the
-- id owns on the host and releases it. An id in either state is given to
-- nobody else. No key to `spaces`: the id outlives the space's row.
CREATE TABLE container_uids (
    uid INTEGER PRIMARY KEY NOT NULL,
    space_id TEXT NOT NULL UNIQUE,
    state TEXT NOT NULL             -- in_use, releasing
) STRICT;

-- The image id a version and an environment are on. No declared key to
-- `images`: the row is kept while one of them needs it, and the image
-- itself may be gone.
ALTER TABLE versions ADD COLUMN image_id TEXT;
CREATE INDEX versions_image_id ON versions (image_id);
ALTER TABLE environments ADD COLUMN image_id TEXT;
CREATE INDEX environments_image_id ON environments (image_id);

-- What the Hub found in each image id it has seen on a backend. A row
-- goes once nothing refers to its id and the image is gone from the host.
CREATE TABLE images (
    backend TEXT NOT NULL,
    image_id TEXT NOT NULL,
    name TEXT NOT NULL,             -- the configured name when first seen
    first_seen_at INTEGER NOT NULL,
    checked_at INTEGER NOT NULL,
    os TEXT NOT NULL,
    os_version TEXT NOT NULL,
    arch TEXT NOT NULL,
    interpreters TEXT NOT NULL,     -- JSON, as configured when first seen
    tools TEXT NOT NULL,            -- JSON
    r_platform TEXT,
    state TEXT NOT NULL,            -- usable, unusable
    reason TEXT,
    PRIMARY KEY (backend, image_id)
) STRICT;
