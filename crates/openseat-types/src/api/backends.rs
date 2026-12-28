//! The backends of the Hub (stage 4): where content runs, their state and
//! their protections.

use super::galaxies::QuotaMethod;
use super::{Method, Route, Timestamp, path};
use crate::config::Protection;
use serde::{Deserialize, Serialize};
use std::fmt;

/// `GET /admin/backends`. `admin`, scope `admin`. Answers `200` with a
/// list of [`BackendInfo`], the configured backends first, then those the
/// database records and the configuration no longer has.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/admin/backends");

/// `POST /admin/backends/{name}/state`. `admin`, scope `admin`. Body
/// [`SetBackendState`]; answers `200` with [`BackendInfo`]. A name that is
/// not a backend is `404` `request.not_found`; closing the default backend
/// is `409` `backend.is_default`.
pub const SET_STATE: Route = Route::new(Method::Post, "/api/v1/admin/backends/{name}/state");

/// The path of a backend's state.
pub fn state_path(name: &str) -> String {
    path(&SET_STATE, &[name])
}

/// The state of a backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendState {
    /// Takes new spaces and runs its own.
    Open,
    /// Takes no new space; its spaces go on.
    Closed,
    /// Starts nothing; its spaces are unavailable.
    Stopped,
    /// Recorded in the database and no longer configured. Shown, never
    /// stored.
    Missing,
    /// A value this program does not know, from a newer Hub: a client
    /// reads it instead of failing. The Hub never stores it, and sends it
    /// only in `admin status` for a state the database could not give.
    #[serde(other)]
    Unknown,
}

impl ProtectionLevel {
    /// What a client reads where a Hub sent nothing.
    pub fn unknown() -> Self {
        ProtectionLevel::Unknown
    }
}

impl BackendState {
    pub const fn as_str(self) -> &'static str {
        match self {
            BackendState::Open => "open",
            BackendState::Closed => "closed",
            BackendState::Stopped => "stopped",
            BackendState::Missing => "missing",
            BackendState::Unknown => "unknown",
        }
    }

    /// The state a stored text names. `missing` is never stored.
    pub fn parse(text: &str) -> Option<BackendState> {
        [
            BackendState::Open,
            BackendState::Closed,
            BackendState::Stopped,
        ]
        .into_iter()
        .find(|s| s.as_str() == text)
    }
}

impl fmt::Display for BackendState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The body of [`SET_STATE`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetBackendState {
    /// `open`, `closed` or `stopped`; `missing` is refused by the route,
    /// and a word this program does not know when the body is read.
    #[serde(deserialize_with = "written_state")]
    pub state: BackendState,
}

fn written_state<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BackendState, D::Error> {
    match BackendState::deserialize(d)? {
        BackendState::Unknown => Err(serde::de::Error::custom(
            "the state is not `open`, `closed` or `stopped`",
        )),
        state => Ok(state),
    }
}

/// How a backend knows whether a protection is in effect, as the API shows
/// it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProtectionLevel {
    /// A test attempted the forbidden action and it was refused.
    Tested,
    /// Follows from a fact about the backend.
    Derived { from: String },
    /// In effect with a stated limit. Does not meet a requirement.
    Partial { limit: String },
    /// Not in effect.
    Missing { reason: String },
    /// Not yet established.
    Pending { reason: String },
    /// A value this program does not know, from a newer Hub: a client
    /// reads it instead of failing. The Hub never stores or sends it.
    #[serde(other)]
    Unknown,
}

/// One protection of a backend, for instances, for builds and for runs
/// (C139(2)): each column gates its own work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectionInfo {
    pub name: Protection,
    pub instances: ProtectionLevel,
    pub builds: ProtectionLevel,
    /// From a Hub that had no runs' column: `Unknown`.
    #[serde(default = "ProtectionLevel::unknown")]
    pub runs: ProtectionLevel,
    /// Whether the backend requires it.
    pub required: bool,
    /// When the probe that decided the state shown, or the last decided
    /// state behind a `pending` one, ran; for instances, or for builds
    /// when instances were never decided. Not the time of a later probe
    /// that decided nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<Timestamp>,
}

/// Reads a list and leaves out the items this program cannot read, such
/// as a protection a newer Hub names. The Hub writes only what it knows.
pub(crate) fn known<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Item<T> {
        Known(T),
        Other(serde::de::IgnoredAny),
    }
    let items = Vec::<Item<T>>::deserialize(d)?;
    Ok(items
        .into_iter()
        .filter_map(|item| match item {
            Item::Known(value) => Some(value),
            Item::Other(_) => None,
        })
        .collect())
}

/// Whether a backend whose instances are pods deletes a pod that carries
/// the Hub's labels and has no row in the database (stage 6, C35).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SweepState {
    /// No complete list of the pods was read since the Hub started:
    /// nothing is known, and nothing is deleted.
    Waiting,
    /// Such a pod is deleted.
    Open,
    /// No such pod is deleted until the operator's command.
    Shut,
    /// A value this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

/// The sweep of pods without a row on one backend (stage 6, C35).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepInfo {
    pub state: SweepState,
    /// Why it is shut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The names of the pods the Hub found without a row when it judged:
    /// none of them is deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_pods: Vec<String>,
    /// What the operator does to turn the sweep on, when it is shut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_open: Option<String>,
}

/// How near its end the token of a Hub outside the cluster is (stage 6,
/// C83), by the thresholds of `check`: a warning below seven days, a
/// problem below one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenLevel {
    Good,
    Warning,
    Problem,
    /// A value this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

/// The token a `kubernetes` entry with `api_server` reaches its API with
/// (stage 6, C83), as its file holds it now; or the credential of its
/// `api_kubeconfig` (C98), with the context, the server and its kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiTokenInfo {
    pub level: TokenLevel,
    /// Its end, as its claims, its certificate or its plug-in name it; left
    /// out where none is known or the file could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_at: Option<Timestamp>,
    /// What `check` says of it.
    pub text: String,
    /// For a kubeconfig: the context used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// For a kubeconfig: the context's server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// For a kubeconfig: the credential's kind, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

/// Where the Hub runs in relation to the cluster of a `kubernetes` entry
/// (stage 6, C82).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KubernetesMode {
    /// In the cluster, reaching its API as its pod does.
    Inside,
    /// Outside it, by `api_server` or `api_kubeconfig`.
    Outside,
    /// A value this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

/// How a Hub outside the cluster reaches the agents of its pods (C85).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KubernetesRoute {
    Direct,
    Relay,
    /// A value this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

/// The gate of `hub.lock` as the Hub holds it now (stage 6, C89).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockGate {
    /// Confirmed within its window: what changes the installation may begin.
    Open,
    /// Not confirmed in time, or lost: nothing that changes the
    /// installation begins.
    Shut,
    /// A value this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

/// `hub.lock` as the Hub holds it (stage 6, C89): its mode, whether its
/// gate is open and how long ago it was last confirmed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubLockInfo {
    /// `exclusive` or `shared`.
    pub mode: String,
    pub gate: LockGate,
    /// Seconds since the last confirmation that succeeded; left out before
    /// the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_secs_ago: Option<u64>,
    /// Why the gate is shut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// What the Hub knows of how it reaches a `kubernetes` entry, as it last
/// found it: nothing here is read from the cluster when the answer is
/// made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KubernetesInfo {
    /// The namespace of content pods.
    pub namespace: String,
    pub mode: KubernetesMode,
    /// For a Hub outside: `direct` or `relay`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<KubernetesRoute>,
    /// For a relay: the relay's address, as the entry names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_address: Option<String>,
    /// When the Hub last read a complete list of its pods from the
    /// cluster's API: the last time it was found to answer. Left out until
    /// one was read since the Hub started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_read_at: Option<Timestamp>,
    /// `hub.lock`, for a Hub that holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_lock: Option<HubLockInfo>,
    /// Why this Hub's machine for the backend stood down (C96): it creates
    /// and deletes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stood_down: Option<String>,
}

/// What a backend can do for the volumes of galaxies now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumesInfo {
    /// How the quota of a new volume is kept; `null`: no volume can be made
    /// on it now.
    pub quota: Option<QuotaMethod>,
    /// Why no volume can be made, or why the file system does not enforce
    /// the quotas, with what to change; left out when it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendInfo {
    pub name: String,
    /// The kind, as the configuration writes it: `systemd`, `process`.
    pub kind: String,
    pub state: BackendState,
    /// Whether a space that names no backend goes here.
    pub default: bool,
    /// Whether the kind exists for testing only.
    pub testing_only: bool,
    /// Whether content on it could read what the Hub holds, so that the
    /// Hub withholds external tokens.
    pub unprotected: bool,
    /// What its operator should know, standing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// A client leaves out the protections it does not know, from a newer
    /// Hub.
    #[serde(deserialize_with = "known")]
    pub protections: Vec<ProtectionInfo>,
    /// When a probe that answered last established the protections; what
    /// each one decided is from [`ProtectionInfo::decided_at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub established_at: Option<Timestamp>,
    /// The spaces on it.
    pub spaces: u64,
    /// The instances it runs on this node.
    pub instances: u32,
    /// The Hub groups whose members may deploy to it; empty: everyone.
    pub publishers: Vec<String>,
    /// The sweep of pods without a row, for a backend whose instances are
    /// pods; left out for any other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sweep: Option<SweepInfo>,
    /// The token of a `kubernetes` entry with `api_server` (a Hub outside
    /// the cluster); left out for any other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_token: Option<ApiTokenInfo>,
    /// How the Hub reaches a `kubernetes` entry; left out for any other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kubernetes: Option<KubernetesInfo>,
    /// Whether it can keep volumes of galaxies, and how their quotas are
    /// kept. Only in `admin status`, and only where the configuration says
    /// something of volumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volumes: Option<VolumesInfo>,
    /// The parts of this entry that the Hub did not read, because a read
    /// of the data directory or the database did not answer in time or the
    /// gate of `hub.lock` is shut (`database`: the state, the spaces, the
    /// instances and when the protections were recorded; `api_token`: the
    /// credential file; `volumes`: what it can do for them). They are shown as not known (state `unknown`, 0
    /// spaces) and never as absent. Left out when everything was read.
    ///
    /// When `database` is named, the list may also lack the entries the
    /// database records and the configuration no longer has (state
    /// `missing`): they are known only from the database. `admin status`
    /// says the same with its part `backends`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown: Vec<String>,
    /// Why, for each kind of read that left a part of `unknown` unread: its
    /// role and the cause, never a path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_why: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn a_backend_round_trips() {
        round_trip(
            &BackendInfo {
                name: "default".into(),
                kind: "systemd".into(),
                state: BackendState::Open,
                default: true,
                testing_only: false,
                unprotected: false,
                warning: None,
                protections: vec![
                    ProtectionInfo {
                        name: Protection::FsIsolation,
                        instances: ProtectionLevel::Tested,
                        builds: ProtectionLevel::Derived {
                            from: "own user".into(),
                        },
                        runs: ProtectionLevel::Tested,
                        required: true,
                        decided_at: Some(ts("2026-12-05T09:00:00Z")),
                    },
                    ProtectionInfo {
                        name: Protection::NetworkPolicy,
                        instances: ProtectionLevel::Pending {
                            reason: "not probed yet".into(),
                        },
                        builds: ProtectionLevel::Missing {
                            reason: "no pasta".into(),
                        },
                        runs: ProtectionLevel::Partial {
                            limit: "unbounded".into(),
                        },
                        required: false,
                        decided_at: None,
                    },
                ],
                established_at: Some(ts("2026-12-05T10:00:00Z")),
                spaces: 3,
                instances: 2,
                publishers: vec![],
                sweep: None,
                api_token: None,
                kubernetes: None,
                volumes: Some(VolumesInfo {
                    quota: Some(QuotaMethod::Measured),
                    reason: Some("no project quotas".into()),
                }),
                unknown: Vec::new(),
                unknown_why: Vec::new(),
            },
            json!({
                "name": "default", "kind": "systemd", "state": "open", "default": true,
                "testing_only": false, "unprotected": false,
                "protections": [
                    {"name": "fs_isolation", "instances": {"state": "tested"},
                     "builds": {"state": "derived", "from": "own user"},
                     "runs": {"state": "tested"}, "required": true,
                     "decided_at": "2026-12-05T09:00:00.000Z"},
                    {"name": "network_policy",
                     "instances": {"state": "pending", "reason": "not probed yet"},
                     "builds": {"state": "missing", "reason": "no pasta"},
                     "runs": {"state": "partial", "limit": "unbounded"}, "required": false}
                ],
                "established_at": "2026-12-05T10:00:00.000Z",
                "spaces": 3, "instances": 2, "publishers": [],
                "volumes": {"quota": "measured", "reason": "no project quotas"}
            }),
        );
    }

    #[test]
    fn values_of_a_newer_hub_are_read_and_never_written() {
        let info: BackendInfo = serde_json::from_value(json!({
            "name": "gpu", "kind": "podman", "state": "draining", "default": false,
            "testing_only": false, "unprotected": false,
            "protections": [
                {"name": "fs_isolation", "instances": {"state": "measured", "by": "x"},
                 "builds": {"state": "tested"}, "required": true},
                {"name": "gpu_isolation", "instances": {"state": "tested"},
                 "builds": {"state": "tested"}, "required": false}
            ],
            "spaces": 0, "instances": 0, "publishers": []
        }))
        .unwrap();
        assert_eq!(info.kind, "podman");
        assert_eq!(info.state, BackendState::Unknown);
        assert_eq!(info.protections.len(), 1);
        assert_eq!(info.protections[0].name, Protection::FsIsolation);
        assert_eq!(info.protections[0].instances, ProtectionLevel::Unknown);
        // A Hub from before the runs' column (C139(2)) sends none.
        assert_eq!(info.protections[0].runs, ProtectionLevel::Unknown);
        assert_eq!(BackendState::parse("unknown"), None);
        assert!(serde_json::from_value::<SetBackendState>(json!({"state": "draining"})).is_err());
    }

    /// Stage 6, dashboard: how a Hub reaches a `kubernetes` entry
    /// round-trips, a value of a newer Hub is read as unknown, and an
    /// entry of another kind has none.
    #[test]
    fn how_the_hub_reaches_a_kubernetes_entry_round_trips() {
        round_trip(
            &KubernetesInfo {
                namespace: "content".into(),
                mode: KubernetesMode::Outside,
                route: Some(KubernetesRoute::Relay),
                relay_address: Some("192.0.2.30:30444".into()),
                api_read_at: Some(ts("2026-12-05T10:00:00Z")),
                hub_lock: Some(HubLockInfo {
                    mode: "exclusive".into(),
                    gate: LockGate::Open,
                    confirmed_secs_ago: Some(3),
                    why: None,
                }),
                stood_down: None,
            },
            json!({
                "namespace": "content", "mode": "outside", "route": "relay",
                "relay_address": "192.0.2.30:30444",
                "api_read_at": "2026-12-05T10:00:00.000Z",
                "hub_lock": {"mode": "exclusive", "gate": "open", "confirmed_secs_ago": 3}
            }),
        );
        let newer: KubernetesInfo = serde_json::from_value(json!({
            "namespace": "c", "mode": "beside", "route": "tunnel",
            "hub_lock": {"mode": "exclusive", "gate": "ajar"}
        }))
        .unwrap();
        assert_eq!(newer.mode, KubernetesMode::Unknown);
        assert_eq!(newer.route, Some(KubernetesRoute::Unknown));
        assert_eq!(newer.hub_lock.unwrap().gate, LockGate::Unknown);
    }

    #[test]
    fn the_sweep_of_a_backend_of_pods_round_trips_and_is_left_out_elsewhere() {
        let shut = SweepInfo {
            state: SweepState::Shut,
            why: Some("no clean stop is recorded".into()),
            unknown_pods: vec!["openseat-pod-a".into()],
            to_open: Some("stop the Hub".into()),
        };
        round_trip(
            &shut,
            json!({
                "state": "shut", "why": "no clean stop is recorded",
                "unknown_pods": ["openseat-pod-a"], "to_open": "stop the Hub"
            }),
        );
        round_trip(
            &SweepInfo {
                state: SweepState::Open,
                why: None,
                unknown_pods: Vec::new(),
                to_open: None,
            },
            json!({"state": "open"}),
        );
        let info: BackendInfo = serde_json::from_value(json!({
            "name": "k8s", "kind": "kubernetes", "state": "open", "default": true,
            "testing_only": false, "unprotected": false, "protections": [],
            "spaces": 0, "instances": 0, "publishers": [],
            "sweep": {"state": "ajar"}
        }))
        .unwrap();
        assert_eq!(info.sweep.unwrap().state, SweepState::Unknown);
    }

    /// Stage 6, C83: the token of a Hub outside round-trips, its end left
    /// out when unknown, and a level of a newer Hub is read as unknown.
    #[test]
    fn the_token_of_a_hub_outside_round_trips() {
        round_trip(
            &ApiTokenInfo {
                level: TokenLevel::Warning,
                ends_at: Some(ts("2027-01-15T08:00:00Z")),
                text: "below seven days".into(),
                context: None,
                server: None,
                credential: None,
            },
            json!({"level": "warning", "ends_at": "2027-01-15T08:00:00.000Z",
                "text": "below seven days"}),
        );
        round_trip(
            &ApiTokenInfo {
                level: TokenLevel::Problem,
                ends_at: None,
                text: "cannot be read".into(),
                context: None,
                server: None,
                credential: None,
            },
            json!({"level": "problem", "text": "cannot be read"}),
        );
        // [6.4-I] A kubeconfig's credential names its context, server and
        // kind.
        round_trip(
            &ApiTokenInfo {
                level: TokenLevel::Good,
                ends_at: Some(ts("2027-01-15T08:00:00Z")),
                text: "the client certificate ends".into(),
                context: Some("hub-outside".into()),
                server: Some("https://192.0.2.20:6443".into()),
                credential: Some("a client certificate".into()),
            },
            json!({"level": "good", "ends_at": "2027-01-15T08:00:00.000Z",
                "text": "the client certificate ends", "context": "hub-outside",
                "server": "https://192.0.2.20:6443", "credential": "a client certificate"}),
        );
        let info: ApiTokenInfo =
            serde_json::from_value(json!({"level": "dire", "text": "x"})).unwrap();
        assert_eq!(info.level, TokenLevel::Unknown);
    }

    #[test]
    fn a_state_change_round_trips_and_refuses_unknown_fields() {
        round_trip(
            &SetBackendState {
                state: BackendState::Stopped,
            },
            json!({"state": "stopped"}),
        );
        refuses_unknown::<SetBackendState>(json!({"state": "closed"}));
        assert_eq!(state_path("gpu"), "/api/v1/admin/backends/gpu/state");
    }

    #[test]
    fn missing_is_shown_and_never_stored() {
        for state in [
            BackendState::Open,
            BackendState::Closed,
            BackendState::Stopped,
        ] {
            assert_eq!(BackendState::parse(state.as_str()), Some(state));
        }
        assert_eq!(BackendState::parse("missing"), None);
    }
}
