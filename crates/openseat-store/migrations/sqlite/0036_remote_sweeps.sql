-- Migration 36: what a remote kind's backend records of the sweep of pods
-- without a row (stage 6, piece 6.1-D1; C35).
--
-- The PostgreSQL twin of this file has the same number and is its
-- translation.
--
-- A pod with the Hub's labels and no row is deleted only behind a gate.
-- After a restore, a move or a hand-copied database file the rows of pods
-- that run are missing, so the sweep is off after every start until this
-- row says otherwise. `clean_stop` is the mark of the last orderly stop:
-- a value the Hub that stops writes here and outside the database, and
-- that the Hub that starts compares and clears; a database that is not the
-- one that Hub wrote last holds another value or none. `allowed` is set by
-- `openseat-hub backend sweep`, the operator's word that the sweep may run
-- at the next start, and is cleared by that start. `left_pods` are the
-- UIDs (comma-separated) of the pods the operator chose to leave with
-- `--leave-unknown`: they are never deleted for having no row.
CREATE TABLE remote_sweeps (
    backend TEXT NOT NULL,
    clean_stop TEXT,
    allowed INTEGER NOT NULL,
    left_pods TEXT NOT NULL,
    PRIMARY KEY (backend)
) STRICT;
