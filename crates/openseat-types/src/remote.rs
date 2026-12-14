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
}

impl RemoteKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            RemoteKind::Instance => "instance",
            RemoteKind::Build => "build",
            RemoteKind::Run => "run",
        }
    }

    pub fn parse(text: &str) -> Option<RemoteKind> {
        [RemoteKind::Instance, RemoteKind::Build, RemoteKind::Run]
            .into_iter()
            .find(|k| k.as_str() == text)
    }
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
    pub reason: Option<String>,
}

/// Where a Hub member runs, for the proof of a succession (C33).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberPod {
    pub member_id: String,
    pub namespace: String,
    pub pod_name: String,
    pub pod_uid: String,
}
