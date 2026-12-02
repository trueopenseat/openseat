-- Migration 4: addresses (stage 2a, milestone 2a.3).
--
-- Conventions as in migration 1.

-- Every address of every space. A space has one generated address, which is
-- its name, and may have aliases. `value` is unique over all spaces, so an
-- alias can never be the name or the alias of another space, and a new space
-- can never take a name that is an alias.
--
-- `kind` is `generated` or `alias`. Exactly one address of a space is the
-- primary one: the address in `OPENSEAT_URL`.
CREATE TABLE addresses (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    space_id TEXT NOT NULL REFERENCES spaces (id),
    kind TEXT NOT NULL,
    value TEXT NOT NULL UNIQUE,
    is_primary INTEGER NOT NULL
) STRICT;
CREATE INDEX addresses_space_id ON addresses (space_id);
CREATE UNIQUE INDEX addresses_one_generated ON addresses (space_id) WHERE kind = 'generated';
CREATE UNIQUE INDEX addresses_one_primary ON addresses (space_id) WHERE is_primary = 1;

-- Every existing space gets its generated address, which is the primary
-- one. The id is a random UUID, written as the Hub writes ids.
INSERT INTO addresses (id, created_at, updated_at, revision, space_id, kind, value, is_primary)
SELECT
    lower(
        hex(randomblob(4)) || '-' || hex(randomblob(2)) || '-4' || substr(hex(randomblob(2)), 2)
        || '-' || substr('89ab', 1 + (abs(random()) % 4), 1) || substr(hex(randomblob(2)), 2)
        || '-' || hex(randomblob(6))
    ),
    created_at, created_at, 1, id, 'generated', name, 1
FROM spaces;

-- A content session is now for one address of one space, or, in `host`
-- mode, for the whole content host: then it names no space and no address,
-- and access is decided per space on every request. The table is rebuilt
-- because `space_id` may now be unset. Existing sessions are kept, at the
-- generated address of their space.
CREATE TABLE content_sessions_new (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions (id),
    space_id TEXT REFERENCES spaces (id),
    address_id TEXT REFERENCES addresses (id),
    value_hash TEXT NOT NULL UNIQUE,
    expires_at INTEGER NOT NULL,
    CHECK ((space_id IS NULL) = (address_id IS NULL))
) STRICT;
INSERT INTO content_sessions_new (id, created_at, updated_at, revision, session_id, space_id,
    address_id, value_hash, expires_at)
SELECT c.id, c.created_at, c.updated_at, c.revision, c.session_id, c.space_id, a.id,
    c.value_hash, c.expires_at
FROM content_sessions c
JOIN addresses a ON a.space_id = c.space_id AND a.kind = 'generated';
DROP TABLE content_sessions;
ALTER TABLE content_sessions_new RENAME TO content_sessions;
CREATE INDEX content_sessions_session_id ON content_sessions (session_id);
CREATE INDEX content_sessions_space_id ON content_sessions (space_id);
CREATE INDEX content_sessions_address_id ON content_sessions (address_id);

-- The code of a content-session flow is for the address the browser came
-- in on. Unset for a code issued before this migration; such a code is
-- good for one minute and is refused after it.
ALTER TABLE auth_codes ADD COLUMN address_id TEXT REFERENCES addresses (id);
CREATE INDEX auth_codes_address_id ON auth_codes (address_id);
