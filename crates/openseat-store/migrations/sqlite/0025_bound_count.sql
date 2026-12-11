-- Migration 25: the binding of a user's own instance is counted per
-- claim (stage 5, piece 5.2c2, round 2; C131(6), C144(1)).
--
-- A row of `bound_instances` names the member that has a user's own
-- instance of a space. A user may have more than one instance on that
-- member, and each claim for one adds to the row's `count`; the release
-- of an instance, and the comparison of the member's places with what it
-- runs, take from it, and the row goes at zero. A row made before this
-- migration was made by one claim.
ALTER TABLE bound_instances ADD COLUMN count INTEGER NOT NULL DEFAULT 1;
