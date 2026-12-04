-- Migration 14: sign-in through SAML (stage 3c, piece 3c.1-B).
--
-- Conventions as in migration 1. New tables and a column; nothing is
-- rebuilt.

-- A sign-in through a SAML provider that waits for its response. `key` is
-- the `RelayState` sent to the provider and the end of the name of the
-- browser's cookie, which holds the nonce; only its SHA-256 is kept here.
-- `tracker` is the SAML library's record of the request: the request id
-- and the provider's certificates of the moment the sign-in started.
-- `reauth_device` and `reauth_user` are set when the sign-in approves a
-- device code; `fresh` when it is for an action that needs a recent
-- sign-in. `client_net` is the client's address (an IPv6 address by its
-- /64), for the cap on waiting sign-ins per address. A response deletes
-- the row; the hourly clean-up deletes expired ones.
CREATE TABLE saml_requests (
    key           TEXT PRIMARY KEY,
    provider_id   TEXT NOT NULL,
    nonce_hash    TEXT NOT NULL,
    request_id    TEXT NOT NULL,
    tracker       BLOB NOT NULL,
    return_to     TEXT NOT NULL,
    fresh         INTEGER NOT NULL CHECK (fresh IN (0, 1)),
    reauth_device TEXT,
    reauth_user   TEXT,
    client_net    TEXT NOT NULL,
    created_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL
) STRICT;
CREATE INDEX saml_requests_client_net ON saml_requests (client_net, expires_at);

-- The ids of the assertions a sign-in used, per provider, kept until the
-- assertion could no longer be accepted: a response posted again is
-- refused.
CREATE TABLE saml_assertions (
    provider_id  TEXT NOT NULL,
    assertion_id TEXT NOT NULL,
    expires_at   INTEGER NOT NULL,
    PRIMARY KEY (provider_id, assertion_id)
) STRICT;

-- When a session must end whatever its use: the `SessionNotOnOrAfter` of
-- the SAML assertion it was made from. NULL for every other session.
ALTER TABLE sessions ADD COLUMN not_after INTEGER;
