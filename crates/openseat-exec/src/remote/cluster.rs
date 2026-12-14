//! The cluster, as the remote kind sees it: the pods it makes, finds and
//! deletes (§6). The Kubernetes client (6.1-C) and the host-pod kind of the
//! tests implement it; the state machine does not know which it has.

use crate::backend::BoxFuture;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;

/// The label with the installation's id.
pub const LABEL_INSTALLATION: &str = "openseat.io/installation";
/// The label with the backend's name.
pub const LABEL_BACKEND: &str = "openseat.io/backend";
/// The label with the instance's id.
pub const LABEL_INSTANCE: &str = "openseat.io/instance";
/// The label with the holder's lasting name (a hint, never a proof, C32).
pub const LABEL_OWNER: &str = "openseat.io/owner";

/// The parts of a pod the Hub plans and compares after admission (C28).
/// The cluster's own additions (annotations, defaulted fields) are not here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodShape {
    /// Names of the containers, init and ephemeral ones too: an added one
    /// is a difference.
    pub containers: Vec<String>,
    pub volumes: Vec<String>,
    /// The user id the containers run as.
    pub uid: u32,
    /// Anything else the plan fixes (images by digest, the security
    /// context, the mounts), as names and values.
    pub fixed: BTreeMap<String, String>,
}

/// What the report of the agent must say (C28, C55): the pod's own account
/// of what it runs as and what it mounts, compared before anything secret
/// is sent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Expected {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub architecture: Option<String>,
    pub readonly_root: Option<bool>,
    pub no_new_privs: Option<bool>,
    pub cap_eff: Option<String>,
    pub apparmor: Option<String>,
    /// The mounts the report must list, each with its owner, group and
    /// mode; `None` leaves the mounts unchecked.
    pub mounts: Option<Vec<ExpectedMount>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpectedMount {
    pub path: String,
    pub owner_uid: u32,
    pub owner_gid: u32,
    pub mode: u32,
}

/// Everything the Hub asks of the cluster for one pod.
#[derive(Clone, Debug)]
pub struct PodPlan {
    /// The pod's name, which follows from the instance's id.
    pub name: String,
    pub instance_id: String,
    pub labels: BTreeMap<String, String>,
    /// The agent's start arguments (§2, §4): none is secret.
    pub nonce: String,
    pub installation: String,
    pub authorities: Vec<String>,
    pub uid: u32,
    /// What the application runs, as the launcher is given it.
    pub command: Vec<String>,
    pub workdir: PathBuf,
    /// The application's Unix socket, the agent's socket for the launcher,
    /// the pod's runtime directory and the log's directory, where the pod
    /// has them.
    pub app_socket: PathBuf,
    pub run_dir: PathBuf,
    pub log_dir: PathBuf,
    pub shape: PodShape,
    pub expected: Expected,
}

/// What a container ended with, from the pod's status (C31).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terminated {
    pub code: i64,
    /// The cluster's reason (`Completed`, `Error`, `OOMKilled`, ...).
    pub reason: String,
    pub finished_ms: i64,
}

/// A pod as the cluster answers for it.
#[derive(Clone, Debug)]
pub struct Pod {
    pub name: String,
    pub uid: String,
    pub labels: BTreeMap<String, String>,
    pub created_ms: i64,
    /// The pod's own address, once the cluster reports one.
    pub address: Option<SocketAddr>,
    /// Whether the agent's container runs.
    pub agent_running: bool,
    /// The application container's end, once it has ended.
    pub terminated: Option<Terminated>,
    /// The pod as admitted.
    pub shape: PodShape,
    /// Why the cluster has not started it, if it says (a pending pod).
    pub waiting: Option<Waiting>,
}

/// Why a pod waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Waiting {
    /// It cannot be placed.
    Unschedulable(String),
    /// Its image cannot be pulled.
    ImagePull(String),
    /// Its AppArmor profile is not on the node.
    Runtime(String),
}

/// The pods that carry the Hub's labels. `complete` is false for a list
/// that was cut or failed: nothing is concluded from it (C35).
#[derive(Clone, Debug)]
pub struct PodList {
    pub pods: Vec<Pod>,
    pub complete: bool,
}

/// What the cluster answers when it does not give a pod.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClusterError {
    /// It refused the pod (admission, rights).
    Refused(String),
    /// A pod of that name exists.
    Exists,
    /// The API does not answer, or answered in a way that settles nothing.
    Unavailable(String),
    /// A pod's UID was not the one asked for.
    Changed,
}

impl std::fmt::Display for ClusterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClusterError::Refused(m) => write!(f, "the cluster refused: {m}"),
            ClusterError::Exists => f.write_str("a pod of that name exists"),
            ClusterError::Unavailable(m) => write!(f, "the cluster does not answer: {m}"),
            ClusterError::Changed => f.write_str("the pod is not the one asked for"),
        }
    }
}

impl std::error::Error for ClusterError {}

/// The operations the kind needs. A pod is looked for by its name; a delete
/// carries the UID it expects (a precondition).
pub trait Cluster: Send + Sync + 'static {
    /// Makes the pod and answers it as admitted.
    fn create<'a>(&'a self, plan: &'a PodPlan) -> BoxFuture<'a, Result<Pod, ClusterError>>;
    fn get<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<Pod>, ClusterError>>;
    /// The pods with the labels of this installation and backend.
    fn list<'a>(
        &'a self,
        installation: &'a str,
        backend: &'a str,
    ) -> BoxFuture<'a, Result<PodList, ClusterError>>;
    /// Deletes the pod when its UID is `uid`; a pod that is not there is
    /// deleted already.
    fn delete<'a>(
        &'a self,
        name: &'a str,
        uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ClusterError>>;
}

/// The pod's name for an instance.
pub fn pod_name(instance_id: &str) -> String {
    format!("openseat-pod-{instance_id}")
}
