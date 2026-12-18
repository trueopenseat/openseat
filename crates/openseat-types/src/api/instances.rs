//! Instances of a space, and restarting them.

use super::{Method, Route, Timestamp, path};
use crate::id::{InstanceId, SpaceName};
use serde::{Deserialize, Serialize};

/// `GET /spaces/{name}/instances`. `collaborator`, scope `read`. Query
/// [`super::PageQuery`]; answers `200` with a page of [`Instance`].
pub const LIST: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/instances");

/// `POST /spaces/{name}/restart`. `collaborator`, scope `deploy`. No body;
/// answers `202` with a [`super::changes::Change`] of kind `restart`.
pub const RESTART: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/restart");

/// The path the instances of a space are listed from.
pub fn instances_path(space: &SpaceName) -> String {
    path(&LIST, &[space.as_str()])
}

/// The path that restarts a space.
pub fn restart_path(space: &SpaceName) -> String {
    path(&RESTART, &[space.as_str()])
}

/// The state of an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Starting,
    Ready,
    /// Takes no new sessions; ends when its slots are free.
    Draining,
    Stopping,
    Exited,
    Crashed,
    /// The backend no longer reports it.
    Lost,
}

impl InstanceState {
    /// Whether the instance is gone for good.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            InstanceState::Exited | InstanceState::Crashed | InstanceState::Lost
        )
    }
}

/// The pod of an instance on a `kubernetes` backend, as the Hub last saw it
/// in a complete list of the cluster's pods (up to about a minute old). Its words
/// are the cluster's: foreign text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodInfo {
    pub name: String,
    /// The pod's phase: `Pending`, `Running`, `Succeeded`, `Failed` or
    /// `Unknown`; any other word is left as the cluster gave it. Left out
    /// where the cluster gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// The restarts of its containers, added up; left out where the
    /// cluster's status listed no container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarts: Option<u32>,
    /// When the cluster made the pod.
    pub created_at: Timestamp,
    /// When the Hub saw it.
    pub seen_at: Timestamp,
    /// Whether the Hub has read no complete list of the pods for three
    /// of its rounds: what is shown is as last seen at `seen_at`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// The node it runs on, for an administrator only; left out for anyone
    /// else and for a pod no node has taken yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
}

/// An instance. Its socket path is not exposed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instance {
    pub id: InstanceId,
    /// The number of the version it runs.
    pub version: u32,
    pub state: InstanceState,
    pub slots_in_use: u32,
    pub slots: u32,
    pub started_at: Timestamp,
    /// Whether it matches the spec the space currently wants.
    pub spec_current: bool,
    /// Its pod, on a `kubernetes` backend, once the Hub has seen it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod: Option<PodInfo>,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn an_instance_has_the_shape_of_the_specification() {
        round_trip(
            &Instance {
                id: "k3v7abcd2345".parse().unwrap(),
                version: 4,
                state: InstanceState::Ready,
                slots_in_use: 3,
                slots: 20,
                started_at: ts("2026-11-29T12:00:00Z"),
                spec_current: true,
                pod: None,
            },
            json!({
                "id": "k3v7abcd2345", "version": 4, "state": "ready", "slots_in_use": 3,
                "slots": 20, "started_at": "2026-11-29T12:00:00.000Z", "spec_current": true
            }),
        );
    }

    #[test]
    fn the_pod_of_an_instance_is_shown_with_its_node_for_an_administrator_only() {
        let pod = |node: Option<&str>| PodInfo {
            name: "openseat-pod-k3v7abcd2345".into(),
            phase: Some("Running".into()),
            restarts: Some(2),
            created_at: ts("2026-11-29T12:00:00Z"),
            seen_at: ts("2026-11-29T12:05:00Z"),
            stale: false,
            node: node.map(str::to_owned),
        };
        round_trip(
            &pod(Some("worker-1")),
            json!({
                "name": "openseat-pod-k3v7abcd2345", "phase": "Running", "restarts": 2,
                "created_at": "2026-11-29T12:00:00.000Z",
                "seen_at": "2026-11-29T12:05:00.000Z", "node": "worker-1"
            }),
        );
        let without = serde_json::to_value(pod(None)).unwrap();
        assert!(without.get("node").is_none() && without.get("stale").is_none());
        let unknown = PodInfo {
            phase: None,
            restarts: None,
            stale: true,
            ..pod(None)
        };
        let unknown = serde_json::to_value(unknown).unwrap();
        assert!(unknown.get("phase").is_none() && unknown.get("restarts").is_none());
        assert_eq!(unknown["stale"], true);
    }

    #[test]
    fn every_instance_state_has_its_text() {
        use InstanceState::*;
        for (state, text, terminal) in [
            (Starting, "starting", false),
            (Ready, "ready", false),
            (Draining, "draining", false),
            (Stopping, "stopping", false),
            (Exited, "exited", true),
            (Crashed, "crashed", true),
            (Lost, "lost", true),
        ] {
            round_trip(&state, json!(text));
            assert_eq!(state.is_terminal(), terminal);
        }
    }

    #[test]
    fn an_instance_with_a_malformed_id_is_refused() {
        let bad = json!({
            "id": "../../etc", "version": 4, "state": "ready", "slots_in_use": 3,
            "slots": 20, "started_at": "2026-11-29T12:00:00.000Z", "spec_current": true
        });
        assert!(serde_json::from_value::<Instance>(bad).is_err());
    }

    #[test]
    fn instance_paths_name_the_space() {
        let space: SpaceName = "sales".parse().unwrap();
        assert_eq!(instances_path(&space), "/api/v1/spaces/sales/instances");
        assert_eq!(restart_path(&space), "/api/v1/spaces/sales/restart");
    }
}
