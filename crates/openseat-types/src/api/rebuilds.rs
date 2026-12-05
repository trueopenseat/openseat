//! Rebuilding spaces (stage 4): a deployment of each space's active
//! version, one after another, by an administrator.

use super::{Method, Route, Timestamp, path};
use crate::id::{DeploymentId, RebuildId, SpaceName};
use serde::{Deserialize, Serialize};
use std::fmt;

/// `POST /admin/rebuilds`. `admin`, scope `admin`. Body
/// [`RebuildRequest`]; answers `202` with [`Rebuild`]. A rebuild while one
/// runs is `409` `rebuild.in_progress`.
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/admin/rebuilds");

/// `GET /admin/rebuilds/{id}`. `admin`, scope `admin`. Answers `200` with
/// [`Rebuild`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/admin/rebuilds/{id}");

/// `POST /admin/rebuilds/{id}/cancel`. `admin`, scope `admin`. Stops the
/// rebuild after the deployment under way; answers `200` with [`Rebuild`].
pub const CANCEL: Route = Route::new(Method::Post, "/api/v1/admin/rebuilds/{id}/cancel");

/// The path of one rebuild.
pub fn rebuild_path(id: &RebuildId) -> String {
    path(&GET, &[&id.to_string()])
}

/// The path that cancels a rebuild.
pub fn cancel_path(id: &RebuildId) -> String {
    path(&CANCEL, &[&id.to_string()])
}

/// The body of [`CREATE`]: `spaces` or `all`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RebuildRequest {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spaces: Vec<SpaceName>,
    /// Every space with an active version.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// Rebuild spaces with an integration attached as `owner` too; their
    /// owner must approve again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_owner_integrations: bool,
    /// Move the spaces to this backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_backend: Option<String>,
    /// With `to_backend`: accept a backend that lacks a protection the
    /// space's backend has.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_weaker: bool,
    /// Every space whose active version runs on an older id of this
    /// configured image (stage 4.3, piece 4.3-I; refused until then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// The state of a rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RebuildState {
    Running,
    Finished,
    Cancelled,
    /// A value this program does not know, from a newer Hub: a client
    /// reads it instead of failing. The Hub never stores or sends it.
    #[serde(other)]
    Unknown,
}

/// The state of one space of a rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RebuildSpaceState {
    Waiting,
    Deploying,
    Succeeded,
    Failed,
    /// Not rebuilt; `reason` says why.
    Skipped,
    /// A value this program does not know, from a newer Hub: a client
    /// reads it instead of failing. The Hub never stores or sends it.
    #[serde(other)]
    Unknown,
}

macro_rules! text_enum {
    ($name:ident { $( $variant:ident => $text:literal, )* }) => {
        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $( $name::$variant => $text, )*
                    $name::Unknown => "unknown",
                }
            }

            /// The value a stored or written text names; never `Unknown`.
            pub fn parse(text: &str) -> Option<$name> {
                [ $( $name::$variant, )* ].into_iter().find(|s| s.as_str() == text)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

text_enum!(RebuildState {
    Running => "running",
    Finished => "finished",
    Cancelled => "cancelled",
});

text_enum!(RebuildSpaceState {
    Waiting => "waiting",
    Deploying => "deploying",
    Succeeded => "succeeded",
    Failed => "failed",
    Skipped => "skipped",
});

/// One space of a rebuild, in the order it is rebuilt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebuildSpace {
    pub space: SpaceName,
    pub state: RebuildSpaceState,
    /// The phase of a move, while one is under way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<DeploymentId>,
    /// Why it was skipped or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rebuild {
    pub id: RebuildId,
    pub state: RebuildState,
    /// The name of the administrator who started it, while the account
    /// exists.
    pub requested_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_backend: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_weaker: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_owner_integrations: bool,
    pub spaces: Vec<RebuildSpace>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn states_of_a_newer_hub_are_read_and_never_parsed() {
        let state: RebuildState = serde_json::from_value(json!("paused")).unwrap();
        assert_eq!(state, RebuildState::Unknown);
        let state: RebuildSpaceState = serde_json::from_value(json!("queued")).unwrap();
        assert_eq!(state, RebuildSpaceState::Unknown);
        assert_eq!(RebuildState::parse("unknown"), None);
        assert_eq!(RebuildSpaceState::parse("unknown"), None);
        assert_eq!(RebuildState::parse("running"), Some(RebuildState::Running));
    }

    const ID: &str = "0193a5b0-0000-7000-8000-0000000000a1";
    const DEPLOYMENT: &str = "0193a5b0-0000-7000-8000-0000000000a2";

    #[test]
    fn a_request_round_trips_and_refuses_unknown_fields() {
        round_trip(
            &RebuildRequest {
                spaces: vec!["a".parse().unwrap(), "b".parse().unwrap()],
                ..RebuildRequest::default()
            },
            json!({"spaces": ["a", "b"]}),
        );
        round_trip(
            &RebuildRequest {
                all: true,
                include_owner_integrations: true,
                to_backend: Some("gpu".into()),
                allow_weaker: true,
                ..RebuildRequest::default()
            },
            json!({"all": true, "include_owner_integrations": true,
                   "to_backend": "gpu", "allow_weaker": true}),
        );
        refuses_unknown::<RebuildRequest>(json!({"all": true}));
    }

    #[test]
    fn a_rebuild_round_trips() {
        let id: RebuildId = ID.parse().unwrap();
        round_trip(
            &Rebuild {
                id,
                state: RebuildState::Running,
                requested_by: Some("admin".into()),
                to_backend: None,
                allow_weaker: false,
                include_owner_integrations: false,
                spaces: vec![
                    RebuildSpace {
                        space: "a".parse().unwrap(),
                        state: RebuildSpaceState::Deploying,
                        phase: None,
                        deployment_id: Some(DEPLOYMENT.parse().unwrap()),
                        reason: None,
                    },
                    RebuildSpace {
                        space: "b".parse().unwrap(),
                        state: RebuildSpaceState::Skipped,
                        phase: None,
                        deployment_id: None,
                        reason: Some("an integration is attached as owner".into()),
                    },
                ],
                created_at: ts("2026-12-05T10:00:00Z"),
                updated_at: ts("2026-12-05T10:01:00Z"),
            },
            json!({
                "id": ID, "state": "running", "requested_by": "admin",
                "spaces": [
                    {"space": "a", "state": "deploying", "deployment_id": DEPLOYMENT},
                    {"space": "b", "state": "skipped",
                     "reason": "an integration is attached as owner"}
                ],
                "created_at": "2026-12-05T10:00:00.000Z",
                "updated_at": "2026-12-05T10:01:00.000Z"
            }),
        );
        assert_eq!(rebuild_path(&id), format!("/api/v1/admin/rebuilds/{ID}"));
        assert_eq!(
            cancel_path(&id),
            format!("/api/v1/admin/rebuilds/{ID}/cancel")
        );
    }

    #[test]
    fn states_read_back_from_their_text() {
        for state in [
            RebuildState::Running,
            RebuildState::Finished,
            RebuildState::Cancelled,
        ] {
            assert_eq!(RebuildState::parse(state.as_str()), Some(state));
            assert_eq!(serde_json::to_value(state).unwrap(), json!(state.as_str()));
        }
        for state in [
            RebuildSpaceState::Waiting,
            RebuildSpaceState::Deploying,
            RebuildSpaceState::Succeeded,
            RebuildSpaceState::Failed,
            RebuildSpaceState::Skipped,
        ] {
            assert_eq!(RebuildSpaceState::parse(state.as_str()), Some(state));
        }
        assert_eq!(RebuildState::parse("done"), None);
    }
}
