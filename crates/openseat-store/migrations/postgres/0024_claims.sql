-- Migration 24 on Postgres: the claim on an environment's build, the trees that are
-- old, and the claim on a writable cache (stage 5, piece 5.2b2; C97,
-- C112(3)).
--
-- An environment's tree has a name per claim: `<key>.<number>`. The
-- number is the next one of the environment's row, given to the member
-- that claims the build, and it is never given twice, so no other builder
-- ever aims at the name and it never comes back after a removal. A row
-- without a recorded `tree` means the name `<key>` of the releases before
-- this one.
--
-- A tree is proved when a deployment that ran from it has succeeded: the
-- row records the last proved tree, written in the transaction of that
-- deployment's end (C149). The other spaces of the environment run from
-- it until a newer tree is proved.
--
-- New tables only (C105): the `environments` table is not altered, so no
-- statement waits for a table that a member uses. A missing row in
-- `environment_claims` says that the environment was never claimed.
CREATE TABLE environment_claims (
    environment_id text COLLATE "C" NOT NULL PRIMARY KEY,
    last_number bigint NOT NULL,         -- the latest number given
    tree text COLLATE "C",                            -- the name of the finished tree
    proved_tree text COLLATE "C"                      -- the last tree a succeeded deployment ran from
);

-- The build that a member does now: a row while the claim is held. It
-- is not part of a copy of the database to another (the members are
-- not), and is let go by the cleaning of the member, moved by its
-- succession.
CREATE TABLE environment_builds (
    environment_id text COLLATE "C" NOT NULL PRIMARY KEY,
    claimed_by text COLLATE "C" NOT NULL,
    claim_number bigint NOT NULL
);
CREATE INDEX environment_builds_holder ON environment_builds (claimed_by);

-- A tree that a rebuild replaced: removed by the holder of `retention`
-- once the time has passed and no entry of a member that is not ended
-- names a version that uses its environment (C73).
CREATE TABLE old_trees (
    name text COLLATE "C" NOT NULL PRIMARY KEY,
    environment_id text COLLATE "C" NOT NULL,
    became_old_at bigint NOT NULL
);

-- The claim of a writable cache: written in place, so it has no name per
-- claim. Released by the holder, or by the janitor after the wait; never
-- by the cleaning of a member (C112(3)).
CREATE TABLE cache_claims (
    cache text COLLATE "C" NOT NULL PRIMARY KEY,
    claimed_by text COLLATE "C" NOT NULL,
    claimed_at bigint NOT NULL
);
