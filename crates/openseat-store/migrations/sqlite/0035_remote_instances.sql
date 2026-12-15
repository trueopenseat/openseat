-- Migration 35: the instances of a remote kind, and where each Hub member
-- runs (stage 6, piece 6.1-B; §6, C32, C33).
--
-- The PostgreSQL twin of this file has the same number and is its
-- translation.
--
-- A remote instance is a pod. Its row is written before the pod is made
-- and says who holds it, with an epoch that is raised in the transaction
-- in which the holder changes (C32). No key is declared from other
-- tables' columns, and an ended row is removed by age (S5 C94).
--
-- `member_id` is empty for a run's instance, whose holder is
-- `runs.node_id`. `nonce` is the one-time value of the agent's first
-- certificate: it is in the pod's arguments and is no secret, and it is
-- kept so that a Hub that restarts before first contact can still judge
-- the first certificate. `trusted` and `authority` are the agent's
-- authorities the Hub knows it holds (fingerprints, comma-separated) and
-- the authority of the Hub certificate of the last connection the agent
-- accepted: what `rotate-keys` reads before it drops an authority (C27,
-- C51). `reason` is a code of §6 and nothing else, so that it can be
-- compared; `reason_detail` is what an operator reads beside it.
-- `sent_pod` is the pod as it was sent to the cluster and what its agent
-- must report, as JSON, written with the row and so before the pod is
-- made: every later answer of the cluster for the pod is compared with
-- it and not with a pod planned again from settings that may have
-- changed since (C28). Nothing in it is secret.
CREATE TABLE remote_instances (
    id TEXT NOT NULL,
    backend TEXT NOT NULL,
    member_id TEXT NOT NULL,
    owner_name TEXT NOT NULL,
    owner_epoch INTEGER NOT NULL,
    kind TEXT NOT NULL,             -- instance, build, run
    space_id TEXT NOT NULL,
    version_id TEXT NOT NULL,
    spec_hash TEXT NOT NULL,
    run_id TEXT,
    bound_user_id TEXT,
    uid INTEGER NOT NULL,
    nonce TEXT NOT NULL,
    state TEXT NOT NULL,            -- creating, starting, ready, stopping, closed
    started_at INTEGER NOT NULL,
    asked_at INTEGER,
    pod_uid TEXT,
    address TEXT,
    cert_fingerprint TEXT,
    image_id TEXT,
    trusted TEXT NOT NULL,
    authority TEXT,
    exit_code INTEGER,
    exit_reason TEXT,
    ended_at INTEGER,
    finish TEXT,
    reason TEXT,
    reason_detail TEXT,
    sent_pod TEXT,
    PRIMARY KEY (id)
) STRICT;
CREATE INDEX remote_instances_holder ON remote_instances (backend, member_id);
CREATE INDEX remote_instances_ended ON remote_instances (ended_at);

-- Where each Hub member runs, for the proof of a succession (C33): one
-- row for each member.
CREATE TABLE member_pods (
    member_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    pod_name TEXT NOT NULL,
    pod_uid TEXT NOT NULL,
    PRIMARY KEY (member_id)
) STRICT;
