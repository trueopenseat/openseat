-- Migration 42: the values the Hub makes for a space (EL-14 of the design of
-- Elixir applications).
--
-- The SQLite twin of this file has the same number; this one is its
-- translation.
--
-- A row holds a value that the Hub made itself, such as the
-- `SECRET_KEY_BASE` of a Phoenix application, sealed as a secret is but
-- bound to this table. It is not one of the space's secrets: making one
-- raises neither `spaces.secrets_revision` nor the space's revision. A row
-- is stored once and changes only when its value is sealed under another
-- key.
--
-- It is deleted with its space. The Hub deletes it by name, as every other
-- row of a space. This reference alone also cascades: a build that does not
-- know this table can still delete a space that has such a value.
CREATE TABLE space_generated_values (
    space_id text COLLATE "C" NOT NULL REFERENCES spaces (id) ON DELETE CASCADE DEFERRABLE INITIALLY IMMEDIATE,
    name text COLLATE "C" NOT NULL,
    created_at bigint NOT NULL,
    key_id text COLLATE "C" NOT NULL,
    ciphertext bytea NOT NULL,
    PRIMARY KEY (space_id, name)
);
