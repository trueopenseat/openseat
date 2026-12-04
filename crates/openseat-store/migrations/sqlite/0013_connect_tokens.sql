-- Migration 13: tokens of Posit Connect's form and what registering a Hub
-- in Connect's clients needs (stage 3b, piece A).
--
-- Conventions as in migration 1. Columns only; nothing is rebuilt.

-- The form of a token's value: `hub` (`ost_` and base64url) or `connect`
-- (32 letters and digits). A lookup checks that the stored form is the
-- form presented.
ALTER TABLE tokens ADD COLUMN form TEXT NOT NULL DEFAULT 'hub';

-- Every user has a number, given in order of creation and never given
-- again, even after the user is deleted: Connect's clients know a user by
-- an integer. `user_numbers` holds the last number given.
ALTER TABLE users ADD COLUMN number INTEGER;
UPDATE users SET number = (
    SELECT COUNT(*) FROM users AS earlier
    WHERE earlier.created_at < users.created_at
       OR (earlier.created_at = users.created_at AND earlier.id <= users.id)
);
CREATE UNIQUE INDEX users_number ON users (number);
CREATE TABLE user_numbers (
    last INTEGER NOT NULL
) STRICT;
INSERT INTO user_numbers (last) SELECT COALESCE(MAX(number), 0) FROM users;

-- When the person of a sign-in session signed in: set when a sign-in
-- creates the session and never changed by its renewal. NULL for sessions
-- made before this migration, whose people must sign in again for what
-- needs a recent sign-in.
ALTER TABLE sessions ADD COLUMN signed_in_at INTEGER;

-- The hashes of tokens of Posit Connect's form that are gone: revoked,
-- purged after their expiry, or deleted with their user. A space that
-- passes `Authorization` to its application still removes a value that
-- is, or was, such a key. Kept for good; a row is a hash and nothing else.
CREATE TABLE retired_connect_keys (
    hash TEXT PRIMARY KEY
) STRICT;
CREATE TRIGGER tokens_retire_connect AFTER DELETE ON tokens
WHEN OLD.form = 'connect'
BEGIN
    INSERT OR IGNORE INTO retired_connect_keys (hash) VALUES (OLD.hash);
END;
