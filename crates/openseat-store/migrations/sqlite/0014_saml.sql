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
-- /64) and `client_prefix` its wider network (a /24 of IPv4, a /48 of
-- IPv6), for the caps on waiting sign-ins. `refusals` counts the refused
-- responses that came with the browser's cookie; the row goes after a few.
-- A response claims the row by deleting it; the hourly clean-up deletes
-- expired ones.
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
    client_prefix TEXT NOT NULL,
    refusals      INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL
) STRICT;
-- What the caps count and the choice of the row that makes room read.
CREATE INDEX saml_requests_client_net
    ON saml_requests (client_net, created_at, expires_at);
CREATE INDEX saml_requests_client_prefix
    ON saml_requests (client_prefix, created_at, expires_at);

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

-- A device code's recent sign-in (stage 3c, after the review of 3c.1-C).
-- `fresh`: the requester asked for one (`openseat login --fresh`), so the
-- approval proves the person again. `signed_in_at`: when the person who
-- approved proved who they are, if that was recent at the approval; the
-- token takes it as its sign-in. NULL for a code decided before, whose
-- token is then not taken for a recent sign-in.
ALTER TABLE device_codes ADD COLUMN fresh INTEGER NOT NULL DEFAULT 0
    CHECK (fresh IN (0, 1));
ALTER TABLE device_codes ADD COLUMN signed_in_at INTEGER;
