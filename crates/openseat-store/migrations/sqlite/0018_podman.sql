-- Migration 18: the podman kind (stage 4.3, piece 4.3-D). A space's
-- container-side id (C76), the image of a version (C81), and what the Hub
-- found in each image.
--
-- Conventions as in migration 1. Every statement is SQL that both SQLite
-- and Postgres accept, but for `STRICT`, which is SQLite's; the Postgres
-- twin of this file has the same number (C102).

-- Given the first time anything is prepared for the space on a `podman`
-- backend; freed with the space. Unique among spaces that have one;
-- spaces without one are many, since both databases treat NULLs in a
-- unique index as distinct.
ALTER TABLE spaces ADD COLUMN container_uid INTEGER;
CREATE UNIQUE INDEX spaces_container_uid ON spaces (container_uid);

-- The image id a version runs on. No declared key to `images`: the row
-- is kept while a version needs it, and the image itself may be gone.
ALTER TABLE versions ADD COLUMN image_id TEXT;

-- What the Hub found in each image id it has seen.
CREATE TABLE images (
    image_id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,             -- the configured name when first seen
    backend TEXT NOT NULL,
    first_seen_at INTEGER NOT NULL,
    checked_at INTEGER NOT NULL,
    os TEXT NOT NULL,
    os_version TEXT NOT NULL,
    arch TEXT NOT NULL,
    interpreters TEXT NOT NULL,     -- JSON, as configured when first seen
    tools TEXT NOT NULL,            -- JSON
    r_platform TEXT,
    state TEXT NOT NULL,            -- usable, unusable
    reason TEXT
) STRICT;
