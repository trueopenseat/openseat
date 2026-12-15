-- Migration 36: what a remote kind's backend records of the sweep of pods
-- without a row (stage 6, piece 6.1-D1; C35).
--
-- The SQLite twin of this file has the same number; this one is its
-- translation.
--
-- A pod with the Hub's labels and no row is deleted only behind a gate.
-- After a restore, a move or a hand-copied database file the rows of pods
-- that run are missing, so the sweep is off after every start until this
-- row says otherwise. `clean_stop` is the mark of the last orderly stop:
-- a value the Hub that stops writes here and outside the database, and
-- that the Hub that starts compares and clears; a database that is not the
-- one that Hub wrote last holds another value or none. `allowed` is the
-- operator's word, given with `openseat-hub backend sweep`, that the
-- database is the right one although no clean stop is recorded: a value
-- the command writes here and outside the database as the stop's mark is
-- written, and that the next start compares and clears, so that a backup
-- taken after the command does not carry the word. `left_pods` are the
-- UIDs (comma-separated) of the pods the operator chose to leave with
-- `--leave-unknown`: they are never deleted for having no row.
CREATE TABLE remote_sweeps (
    backend text COLLATE "C" NOT NULL,
    clean_stop text COLLATE "C",
    allowed text COLLATE "C",
    left_pods text COLLATE "C" NOT NULL,
    PRIMARY KEY (backend)
);
