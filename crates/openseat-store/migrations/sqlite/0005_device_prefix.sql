-- Migration 5: the wider network of a device code (stage 2a, review).
--
-- Conventions as in migration 1. One column is added to `device_codes`:
-- `client_prefix`, the /24 network of an IPv4 address or the /48 network of
-- an IPv6 address the code was asked from. It caps the codes one such
-- network may have pending, and chooses whose code makes room when every
-- place is taken.
--
-- A code lives ten minutes. The codes that exist when this runs get their
-- `client_net` as their prefix: for those few minutes they count a little
-- apart from the codes of their wider network.
ALTER TABLE device_codes ADD COLUMN client_prefix TEXT NOT NULL DEFAULT '';
UPDATE device_codes SET client_prefix = client_net;

-- The pending codes by network, with what the counts and the choice of the
-- code that makes room read, so that they read only this index.
CREATE INDEX device_codes_pending_prefix
    ON device_codes (client_prefix, created_at, expires_at)
    WHERE state = 'pending';
