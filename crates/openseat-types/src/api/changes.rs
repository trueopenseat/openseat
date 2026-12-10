//! Changes: settings, secrets, rollbacks and restarts that replace
//! instances.

use super::{ErrorBody, Method, Route, Timestamp, path};
use crate::id::{ChangeId, SpaceName};
use serde::{Deserialize, Serialize};

/// `GET /changes/{id}`. `collaborator`, scope `read`. Answers `200` with
/// [`Change`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/changes/{id}");

/// The path of one change.
pub fn change_path(id: ChangeId) -> String {
    path(&GET, &[&id.to_string()])
}

/// What a change is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Settings,
    Secrets,
    Rollback,
    Restart,
    /// The space's primary address was changed.
    Address,
}

/// The state of a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeState {
    /// Waiting for a deployment or change of the same space to end.
    Queued,
    /// An instance with the new spec is starting; the old ones still serve.
    Starting,
    Succeeded,
    /// The old spec stays in effect, unless the change was forced.
    Failed,
}

impl ChangeState {
    pub const fn is_terminal(self) -> bool {
        matches!(self, ChangeState::Succeeded | ChangeState::Failed)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub id: ChangeId,
    pub space: SpaceName,
    pub kind: ChangeKind,
    pub state: ChangeState,
    pub error: Option<ErrorBody>,
    /// What the Hub says of a change besides its error, such as that the
    /// owner's approval of the settings was not recorded because they were
    /// stored together with another person's change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub created_at: Timestamp,
    pub finished_at: Option<Timestamp>,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use crate::error::{Error, ErrorCode};
    use serde_json::json;

    const ID: &str = "0193a5b0-0000-7000-8000-000000000050";

    #[test]
    fn a_change_has_the_shape_of_the_specification() {
        round_trip(
            &Change {
                id: ID.parse().unwrap(),
                space: "sales-dashboard".parse().unwrap(),
                kind: ChangeKind::Secrets,
                state: ChangeState::Starting,
                error: None,
                note: None,
                created_at: ts("2026-11-29T12:00:00Z"),
                finished_at: None,
            },
            json!({
                "id": ID, "space": "sales-dashboard", "kind": "secrets",
                "state": "starting", "error": null,
                "created_at": "2026-11-29T12:00:00.000Z", "finished_at": null
            }),
        );
    }

    #[test]
    fn a_failed_change_carries_its_error() {
        let change = Change {
            id: ID.parse().unwrap(),
            space: "sales-dashboard".parse().unwrap(),
            kind: ChangeKind::Settings,
            state: ChangeState::Failed,
            error: Some(
                Error::new(
                    ErrorCode::SettingsNewSpecNotReady,
                    "The instance did not become ready.",
                )
                .into(),
            ),
            note: None,
            created_at: ts("2026-11-29T12:00:00Z"),
            finished_at: Some(ts("2026-11-29T12:01:00Z")),
        };
        let v = serde_json::to_value(&change).unwrap();
        assert_eq!(v["error"]["code"], "settings.new_spec_not_ready");
        assert_eq!(v["error"]["fault"], "bundle");
        assert_eq!(serde_json::from_value::<Change>(v).unwrap(), change);
    }

    #[test]
    fn kinds_and_states_have_their_texts() {
        for (kind, text) in [
            (ChangeKind::Settings, "settings"),
            (ChangeKind::Secrets, "secrets"),
            (ChangeKind::Rollback, "rollback"),
            (ChangeKind::Restart, "restart"),
        ] {
            round_trip(&kind, json!(text));
        }
        for (state, text, terminal) in [
            (ChangeState::Queued, "queued", false),
            (ChangeState::Starting, "starting", false),
            (ChangeState::Succeeded, "succeeded", true),
            (ChangeState::Failed, "failed", true),
        ] {
            round_trip(&state, json!(text));
            assert_eq!(state.is_terminal(), terminal);
        }
    }

    #[test]
    fn the_change_path_names_the_id() {
        assert_eq!(
            change_path(ID.parse().unwrap()),
            format!("/api/v1/changes/{ID}")
        );
    }
}
