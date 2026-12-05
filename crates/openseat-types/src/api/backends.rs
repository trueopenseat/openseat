//! The backends of the Hub (stage 4): where content runs, their state and
//! their protections.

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
}

impl BackendState {
    pub const fn as_str(self) -> &'static str {
        match self {
            BackendState::Open => "open",
            BackendState::Closed => "closed",
            BackendState::Stopped => "stopped",
            BackendState::Missing => "missing",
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
    /// `open`, `closed` or `stopped`; `missing` is refused.
    pub state: BackendState,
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
}

/// One protection of a backend, for instances and for builds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectionInfo {
    pub name: Protection,
    pub instances: ProtectionLevel,
    pub builds: ProtectionLevel,
    /// Whether the backend requires it.
    pub required: bool,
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
    pub protections: Vec<ProtectionInfo>,
    /// When the protections were last established.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub established_at: Option<Timestamp>,
    /// The spaces on it.
    pub spaces: u64,
    /// The instances it runs on this node.
    pub instances: u32,
    /// The Hub groups whose members may deploy to it; empty: everyone.
    pub publishers: Vec<String>,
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
                        required: true,
                    },
                    ProtectionInfo {
                        name: Protection::NetworkPolicy,
                        instances: ProtectionLevel::Pending {
                            reason: "not probed yet".into(),
                        },
                        builds: ProtectionLevel::Missing {
                            reason: "no pasta".into(),
                        },
                        required: false,
                    },
                ],
                established_at: Some(ts("2026-12-05T10:00:00Z")),
                spaces: 3,
                instances: 2,
                publishers: vec![],
            },
            json!({
                "name": "default", "kind": "systemd", "state": "open", "default": true,
                "testing_only": false, "unprotected": false,
                "protections": [
                    {"name": "fs_isolation", "instances": {"state": "tested"},
                     "builds": {"state": "derived", "from": "own user"}, "required": true},
                    {"name": "network_policy",
                     "instances": {"state": "pending", "reason": "not probed yet"},
                     "builds": {"state": "missing", "reason": "no pasta"}, "required": false}
                ],
                "established_at": "2026-12-05T10:00:00.000Z",
                "spaces": 3, "instances": 2, "publishers": []
            }),
        );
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
