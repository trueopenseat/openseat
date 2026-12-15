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
    id text COLLATE "C" NOT NULL,
    backend text COLLATE "C" NOT NULL,
    member_id text COLLATE "C" NOT NULL,
    owner_name text COLLATE "C" NOT NULL,
    owner_epoch bigint NOT NULL,
    kind text COLLATE "C" NOT NULL,             -- instance, build, run
    space_id text COLLATE "C" NOT NULL,
    version_id text COLLATE "C" NOT NULL,
    spec_hash text COLLATE "C" NOT NULL,
    run_id text COLLATE "C",
    bound_user_id text COLLATE "C",
    uid bigint NOT NULL,
    nonce text COLLATE "C" NOT NULL,
    state text COLLATE "C" NOT NULL,            -- creating, starting, ready, stopping, closed
    started_at bigint NOT NULL,
    asked_at bigint,
    pod_uid text COLLATE "C",
    address text COLLATE "C",
    cert_fingerprint text COLLATE "C",
    image_id text COLLATE "C",
    trusted text COLLATE "C" NOT NULL,
    authority text COLLATE "C",
    exit_code bigint,
    exit_reason text COLLATE "C",
    ended_at bigint,
    finish text COLLATE "C",
    reason text COLLATE "C",
    reason_detail text COLLATE "C",
    sent_pod text COLLATE "C",
    PRIMARY KEY (id)
);
CREATE INDEX remote_instances_holder ON remote_instances (backend, member_id);
CREATE INDEX remote_instances_ended ON remote_instances (ended_at);

-- Where each Hub member runs, for the proof of a succession (C33): one
-- row for each member.
CREATE TABLE member_pods (
    member_id text COLLATE "C" NOT NULL,
    namespace text COLLATE "C" NOT NULL,
    pod_name text COLLATE "C" NOT NULL,
    pod_uid text COLLATE "C" NOT NULL,
    PRIMARY KEY (member_id)
);
