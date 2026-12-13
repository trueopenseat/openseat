//! `GET /admin/nodes`: the members of the cluster (stage 5, milestone
//! 5.2). An installation with one node lists that node. `POST
//! /admin/nodes/{name}/drain` starts a drain (piece 5.2e1).

use super::{Method, Route, Timestamp, path};
use crate::id::VersionId;
use crate::units::Duration;
use serde::{Deserialize, Serialize};

/// `GET /admin/nodes`. `admin`, scope `admin`. Answers `200` with
/// [`NodesResponse`]: each member that is not ended, and those that
/// ended within a day.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/admin/nodes");

/// `GET /admin/nodes/confirmation` (stage 5, C98). `admin`, scope `admin`.
/// Answers `200` with [`Confirmation`]: whether an administrator has
/// confirmed that the installation's spaces may run on several nodes, and
/// the spaces that have data and no explicit `capacity.nodes`.
pub const CONFIRMATION: Route = Route::new(Method::Get, "/api/v1/admin/nodes/confirmation");

/// `POST /admin/nodes/confirmation`. `admin`, scope `admin`. Records the
/// confirmation, once for the installation; asked again it changes nothing.
/// Answers `200` with [`Confirmation`].
pub const CONFIRM: Route = Route::new(Method::Post, "/api/v1/admin/nodes/confirmation");

/// `POST /admin/nodes/{name}/drain` (stage 5, piece 5.2e1, §7). `admin`,
/// scope `admin`. Takes [`DrainRequest`] and answers `200` with the
/// member's [`NodeStatus`]. The node answers `404` on `/ready` and `200`
/// on `/serving` at its next heartbeat, takes no new work, and stops what
/// is left at the deadline, when there is one. There is no way back: a
/// drained node is stopped and started again as a new member. A name that
/// is no member is `404` `request.not_found`; a member that is not
/// `active` (joining, or ended), and an installation on SQLite, are `409`
/// `node.not_drainable`. A node that drains already answers `200` and
/// keeps its deadline.
pub const DRAIN: Route = Route::new(Method::Post, "/api/v1/admin/nodes/{name}/drain");

/// The path of a node's drain.
pub fn drain_path(name: &str) -> String {
    path(&DRAIN, &[name])
}

/// The body of [`DRAIN`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DrainRequest {
    /// How long, from the command, what is still running on the node is
    /// left alone. After it the node stops the rest. Without it the node
    /// waits for ever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<Duration>,
}

/// The answer of [`CONFIRMATION`] and [`CONFIRM`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confirmation {
    /// When the confirmation was recorded; `None` while it is not.
    pub confirmed_at: Option<Timestamp>,
    /// The spaces that have data and set no `capacity.nodes` of their own:
    /// what would run on several nodes at once.
    pub spaces: Vec<ConfirmationSpace>,
}

/// One space of a [`Confirmation`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmationSpace {
    pub name: String,
    /// The backend the space's data is on.
    pub backend: Option<String>,
}

/// The state of a member.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    /// It started and its checks are not over.
    Joining,
    Active,
    /// It serves what it has and takes no new work.
    Draining,
    /// It was declared gone, or a later start on its host took over.
    Gone,
    /// Its Hub was stopped on purpose.
    Left,
}

impl NodeState {
    pub const fn as_str(self) -> &'static str {
        match self {
            NodeState::Joining => "joining",
            NodeState::Active => "active",
            NodeState::Draining => "draining",
            NodeState::Gone => "gone",
            NodeState::Left => "left",
        }
    }

    /// Whether the member is ended.
    pub const fn is_ended(self) -> bool {
        matches!(self, NodeState::Gone | NodeState::Left)
    }
}

/// Why a member is ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeEnded {
    /// Its heartbeat stopped.
    Silent,
    /// A later start on the same host took over.
    Succeeded,
    /// An orderly stop with nothing left running.
    Stopped,
    /// An orderly stop while instances or runs went on.
    StoppedRunning,
}

impl NodeEnded {
    pub const fn as_str(self) -> &'static str {
        match self {
            NodeEnded::Silent => "silent",
            NodeEnded::Succeeded => "succeeded",
            NodeEnded::Stopped => "stopped",
            NodeEnded::StoppedRunning => "stopped_running",
        }
    }
}

/// Whether a node's data directory answers, as the node publishes it
/// with its heartbeat (stage 5, piece 5.2b1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStorage {
    Answers,
    /// No call on the data directory was answered in time for 30 s: the
    /// node takes no new instance, run or build.
    Stuck,
}

impl NodeStorage {
    pub const fn as_str(self) -> &'static str {
        match self {
            NodeStorage::Answers => "answers",
            NodeStorage::Stuck => "stuck",
        }
    }
}

/// One start of a node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStatus {
    /// The member's id: new at every start of the node's Hub.
    pub id: String,
    /// The node's name, from `node.name`.
    pub name: String,
    pub state: NodeState,
    /// The release its Hub runs.
    pub release: String,
    /// For example `ubuntu 24.04 x86_64`.
    pub platform: String,
    /// The number of its Hub's process, for the operator's reading.
    pub pid: u32,
    pub started_at: Timestamp,
    /// How old its last heartbeat is, by the database's clock. Absent on
    /// SQLite, where no heartbeat is written, and for an ended member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<NodeEnded>,
    /// Whether this is the node that answered.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub this: bool,
    /// The state of its data directory, as it last published it. Absent
    /// on SQLite, for an ended member, and for a node that published
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<NodeStorage>,
    /// What the node warns about: for example mount options that make
    /// the data directory slow, or that no member has seen a joining
    /// node's file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// For a node that drains: when what is left is stopped, if the
    /// command gave a deadline (piece 5.2e1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_deadline: Option<Timestamp>,
    /// For a node that drains: when it was drained, by the database's
    /// clock (DB-38). Kept when the node is declared gone and rejoins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drained_at: Option<Timestamp>,
    /// For a node that drains: whether it reported having no instance,
    /// run or build in its last heartbeat. Absent for any other node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty: Option<bool>,
    /// The number of instances the node published with its last
    /// heartbeat (piece 5.2c2). It is a few seconds old. Absent for an
    /// ended member, and for a node that published none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<u32>,
    /// The versions the node listed in its last heartbeat as ones it
    /// cannot start (`node.version_unavailable`), with why when the node
    /// does not understand them (DB-38). Absent for an ended member.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_versions: Vec<UnavailableVersion>,
    /// The items in which the node differs from the active node that has
    /// been a member longest (stage 5, §6). Absent for that node, for a
    /// node that is alike, and for an ended member.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub differences: Vec<NodeDifference>,
    /// How the node's likeness to the cluster stands. Absent for an
    /// ended member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub likeness: Option<NodeLikeness>,
}

/// A version a node lists and cannot start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnavailableVersion {
    pub version_id: VersionId,
    /// The space the version is of; absent when its space is gone, or the
    /// version is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    /// Its number in that space; absent only when the version is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u32>,
    /// Set when a newer release wrote the version and this one cannot read
    /// its plan, settings or parameters (`Version.not_understood`): the
    /// first column it cannot read. Absent when the node lacks something
    /// else, a backend or an image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_understood: Option<String>,
}

/// How a node's likeness to the cluster stands (stage 5, §6, C136(2)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeLikeness {
    /// The node's values are the cluster's: of the active members that
    /// record fingerprints, the one that has been one longest.
    Reference,
    /// Compared with the reference; `differences` lists what differs.
    Compared,
    /// Not compared: the node records no fingerprints, which a release
    /// before the piece did not.
    NotRecorded,
    /// Not compared: no member records fingerprints yet.
    NoReference,
}

/// One item in which a node differs from the cluster.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDifference {
    /// For example `data_dir` or `shown.interpreters`.
    pub item: String,
    /// True for an item that must be equal: a node that differs in it
    /// stays `joining`. False for an item that is only shown.
    pub enforced: bool,
}

/// The answer of [`LIST`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodesResponse {
    pub nodes: Vec<NodeStatus>,
}
