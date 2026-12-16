//! The rows of a remote kind, which the store keeps and the backend crate
//! reads (stage 6, piece 6.1-B; §6, C32, C33). Times are milliseconds, as
//! everywhere in the store.

use crate::id::{InstanceId, RunId, SpaceId, UserId, VersionId};

/// Where a remote instance is in the record-first sequence of §6.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteState {
    /// The row is written; the pod may or may not be made.
    Creating,
    /// The pod exists; the agent has not been given its environment.
    Starting,
    /// The agent answered the readiness probe.
    Ready,
    /// A stop was asked.
    Stopping,
    /// Ended; its exit was stored.
    Closed,
}

impl RemoteState {
    pub const ALL: [RemoteState; 5] = [
        RemoteState::Creating,
        RemoteState::Starting,
        RemoteState::Ready,
        RemoteState::Stopping,
        RemoteState::Closed,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            RemoteState::Creating => "creating",
            RemoteState::Starting => "starting",
            RemoteState::Ready => "ready",
            RemoteState::Stopping => "stopping",
            RemoteState::Closed => "closed",
        }
    }

    pub fn parse(text: &str) -> Option<RemoteState> {
        Self::ALL.into_iter().find(|s| s.as_str() == text)
    }
}

/// What a remote instance is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteKind {
    Instance,
    Build,
    Run,
    /// A maintenance pod (stage 6, §5): it removes what the Hub cannot,
    /// or does a finishing's checks when the agent did not answer.
    Maintenance,
}

impl RemoteKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            RemoteKind::Instance => "instance",
            RemoteKind::Build => "build",
            RemoteKind::Run => "run",
            RemoteKind::Maintenance => "maintenance",
        }
    }

    pub fn parse(text: &str) -> Option<RemoteKind> {
        [
            RemoteKind::Instance,
            RemoteKind::Build,
            RemoteKind::Run,
            RemoteKind::Maintenance,
        ]
        .into_iter()
        .find(|k| k.as_str() == text)
    }
}

/// A backend's limits, and what one pod takes of them, for the insert of
/// its row (stage 6, C37): the backend's open rows are counted in the
/// transaction that writes the row, under the lock of the backend's
/// record, whichever Hub process writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Room {
    /// The backend's `max_instances`: open rows, of every kind.
    pub max_instances: u32,
    /// The backend's `max_memory`, in bytes: the sum of the open rows'
    /// memory. `None` counts no memory.
    pub max_memory: Option<u64>,
    /// What this pod takes: the sum of its containers' memory limits.
    pub memory: u64,
}

/// What a counted insert of a row came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inserted {
    Stored,
    /// The id is stored already: an id is used once.
    Exists,
    /// The row would pass the backend's `max_instances` or `max_memory`:
    /// nothing is stored (`node.at_capacity`).
    Full,
}

/// One row of `remote_instances` (§6): a pod of a remote kind, recorded
/// before it is made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteInstance {
    pub id: InstanceId,
    pub backend: String,
    /// The Hub member that holds it; empty for a run's instance (C32).
    pub member_id: String,
    /// The member's lasting name, for the pod's label.
    pub owner_name: String,
    /// Raised in the transaction in which the holder changes (C32).
    pub owner_epoch: i64,
    pub kind: RemoteKind,
    pub space_id: SpaceId,
    pub version_id: VersionId,
    pub spec_hash: String,
    pub run_id: Option<RunId>,
    pub bound_user_id: Option<UserId>,
    /// The user id the pod was planned with.
    pub uid: i64,
    /// The one-time value of the agent's first certificate.
    pub nonce: String,
    pub state: RemoteState,
    pub started_at: i64,
    /// Set immediately before the create call (C24).
    pub asked_at: Option<i64>,
    pub pod_uid: Option<String>,
    pub address: Option<String>,
    pub cert_fingerprint: Option<String>,
    pub image_id: Option<String>,
    /// The fingerprints of the authorities the agent confirmed.
    pub trusted: Vec<String>,
    /// The authority of the Hub certificate of the connection the agent
    /// last accepted.
    pub authority: Option<String>,
    pub exit_code: Option<i64>,
    pub exit_reason: Option<String>,
    pub ended_at: Option<i64>,
    pub finish: Option<String>,
    /// Why the instance ended, or is being ended: a code of §6 and nothing
    /// else, so that it can be compared.
    pub reason: Option<String>,
    /// What an operator reads beside the reason: never compared.
    pub reason_detail: Option<String>,
    /// The pod as it was sent to the cluster and what its agent must
    /// report, as JSON: written with the row, before the pod is made, and
    /// never changed. Every later answer of the cluster for the pod is
    /// compared with it (C28). Nothing in it is secret.
    pub sent_pod: Option<String>,
}

/// One change to a row of `remote_instances`. Each is one statement with
/// the condition it needs, so that the tasks of one holder do not write
/// over each other and a closed row is final: none of them changes a row
/// that is closed, held by another member or held with another epoch.
/// [`RemoteChange::apply`] is the rule; the stores' statements follow it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteChange {
    /// The create call is about to be made (C24): a row that is `creating`
    /// and was not asked for yet.
    Asked { at: i64 },
    /// What the cluster says of the pod. A UID is recorded once and never
    /// replaced by another; an address replaces the stored one.
    Pod {
        uid: Option<String>,
        address: Option<String>,
    },
    /// The agent answered a connection (C52): its fingerprint, recorded
    /// once and never replaced by another, the authority of the Hub's
    /// certificate and the address; `creating` becomes `starting`.
    Accepted {
        fingerprint: String,
        authority: String,
        address: String,
    },
    /// The readiness probe passed: `starting` becomes `ready`.
    Ready,
    /// The authorities the agent holds.
    Trusted { trusted: Vec<String> },
    /// The application's end as the cluster reports it; the first one
    /// stored stays.
    Exit { code: i64, reason: String },
    /// The result of the finishing of a build or a run (§5, C30): written
    /// before the pod or any directory is deleted; the first one stored
    /// stays.
    Finished { result: String },
    /// A stop was asked, or the instance is to be ended for `reason`:
    /// `creating`, `starting` or `ready` becomes `stopping`. A reason
    /// stored here is the one the row is closed with.
    Stopping {
        reason: Option<String>,
        detail: Option<String>,
    },
    /// The end. A reason the row already has stays (with its detail), and
    /// so does an exit already stored.
    Closed {
        reason: String,
        detail: Option<String>,
        at: i64,
        exit_code: Option<i64>,
        exit_reason: Option<String>,
    },
}

impl RemoteChange {
    /// The statement's name in the stores' fault tables.
    pub const fn name(&self) -> &'static str {
        match self {
            RemoteChange::Asked { .. } => "asked",
            RemoteChange::Pod { .. } => "pod",
            RemoteChange::Accepted { .. } => "accepted",
            RemoteChange::Ready => "ready",
            RemoteChange::Trusted { .. } => "trusted",
            RemoteChange::Exit { .. } => "exit",
            RemoteChange::Finished { .. } => "finished",
            RemoteChange::Stopping { .. } => "stopping",
            RemoteChange::Closed { .. } => "closed",
        }
    }

    /// Makes the change to `row` when its condition holds; `false`, with
    /// the row as it was, when it does not. The holder and the epoch are
    /// the caller's to compare.
    pub fn apply(&self, row: &mut RemoteInstance) -> bool {
        use RemoteState::{Closed, Creating, Ready, Starting, Stopping};
        if row.state == Closed {
            return false;
        }
        match self {
            RemoteChange::Asked { at } => {
                if row.state != Creating || row.asked_at.is_some() {
                    return false;
                }
                row.asked_at = Some(*at);
            }
            RemoteChange::Pod { uid, address } => {
                if let (Some(stored), Some(new)) = (&row.pod_uid, uid)
                    && stored != new
                {
                    return false;
                }
                if row.pod_uid.is_none() {
                    row.pod_uid.clone_from(uid);
                }
                if address.is_some() {
                    row.address.clone_from(address);
                }
            }
            RemoteChange::Accepted {
                fingerprint,
                authority,
                address,
            } => {
                if row
                    .cert_fingerprint
                    .as_ref()
                    .is_some_and(|f| f != fingerprint)
                {
                    return false;
                }
                row.cert_fingerprint = Some(fingerprint.clone());
                row.authority = Some(authority.clone());
                row.address = Some(address.clone());
                if row.state == Creating {
                    row.state = Starting;
                }
            }
            RemoteChange::Ready => {
                if row.state != Starting {
                    return false;
                }
                row.state = Ready;
            }
            RemoteChange::Trusted { trusted } => row.trusted.clone_from(trusted),
            RemoteChange::Exit { code, reason } => {
                if row.exit_code.is_some() {
                    return false;
                }
                row.exit_code = Some(*code);
                row.exit_reason = Some(reason.clone());
            }
            RemoteChange::Finished { result } => {
                if row.finish.is_some() {
                    return false;
                }
                row.finish = Some(result.clone());
            }
            RemoteChange::Stopping { reason, detail } => {
                if row.state == Stopping {
                    return false;
                }
                row.state = Stopping;
                if reason.is_some() {
                    row.reason.clone_from(reason);
                    row.reason_detail.clone_from(detail);
                }
            }
            RemoteChange::Closed {
                reason,
                detail,
                at,
                exit_code,
                exit_reason,
            } => {
                row.state = Closed;
                if row.reason.is_none() {
                    row.reason = Some(reason.clone());
                    row.reason_detail.clone_from(detail);
                }
                row.ended_at = Some(*at);
                if row.exit_code.is_none() {
                    row.exit_code = *exit_code;
                }
                if row.exit_reason.is_none() {
                    row.exit_reason.clone_from(exit_reason);
                }
            }
        }
        true
    }
}

/// What a remote kind's backend records of the sweep of pods without a
/// row (C35): the gate that is shut after every start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteSweep {
    pub backend: String,
    /// The mark of the last orderly stop: written by the Hub that stops,
    /// here and outside the database, and cleared by the Hub that starts.
    pub clean_stop: Option<String>,
    /// The operator's word that this database is the right one although no
    /// clean stop is recorded (`openseat-hub backend sweep`): a value the
    /// command writes here and outside the database, as the mark of a stop
    /// is written, and that the next start compares and clears. A database
    /// restored from a backup taken after the command has no file that
    /// matches.
    pub allowed: Option<String>,
    /// The UIDs of the pods the operator chose to leave.
    pub left: Vec<String>,
}

/// Where a Hub member runs, for the proof of a succession (C33).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberPod {
    pub member_id: String,
    pub namespace: String,
    pub pod_name: String,
    pub pod_uid: String,
}
