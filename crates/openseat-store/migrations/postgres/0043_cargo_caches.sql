-- Migration 43: the generation of a space's Cargo caches (RS-22 and §8 of the
-- design of Rust applications).
--
-- The SQLite twin of this file has the same number; this one is its
-- translation.
--
-- A Rust build may reuse what earlier builds of its space compiled. What it
-- may reuse is of one generation, and emptying the space's cache starts the
-- next: nothing of an older generation is used again, on any node. A space
-- without a row is at generation 0. The number only grows.
--
-- A row is deleted with its space. The Hub deletes it by name, as every other
-- row of a space. This reference also cascades: a build that does not know
-- this table can still delete a space that has a row.
CREATE TABLE cargo_cache_generations (
    space_id text COLLATE "C" PRIMARY KEY NOT NULL REFERENCES spaces (id) ON DELETE CASCADE DEFERRABLE INITIALLY IMMEDIATE,
    generation bigint NOT NULL CHECK (generation > 0)
);
