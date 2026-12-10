//! Reviews (dashboard, piece D3a3): a change the dashboard's token may not
//! make is prepared by the dashboard, read and agreed to by the person on
//! a page of the Hub's own, and made by the Hub as the person, by their
//! session (`docs/designs/dashboard.md` section 5, DB-5).

use super::{Method, Route, Timestamp};
use crate::id::SpaceName;
use crate::settings::SpaceSettings;
use serde::{Deserialize, Serialize};

/// `POST /reviews`. Only the dashboard's token. Body [`PrepareReview`];
/// answers `201` with [`Review`].
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/reviews");

/// `GET /reviews/{id}`. Only the dashboard's token of the session that
/// prepared the review. Answers `200` with [`Review`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/reviews/{id}");

/// How long a review waits for the person, in seconds.
pub const REVIEW_SECS: i64 = 300;
/// The most changes one review holds.
pub const MAX_CHANGES: usize = 20;
/// The most reviews one session has waiting.
pub const MAX_WAITING: usize = 5;
/// The longest address the person is sent back to.
pub const MAX_RETURN_BYTES: usize = 200;

/// One change to the space of a review.
// A request body of at most twenty, read once: the size of the variants is no cost.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewChange {
    /// Settings to set and settings to return to their default, as the
    /// update of a space gives them (`PATCH /spaces/{name}`).
    Settings {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settings: Option<SpaceSettings>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unset: Vec<String>,
    },
    /// A secret's value.
    SecretSet {
        name: String,
        value: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        force: bool,
    },
    /// A secret removed.
    SecretDelete {
        name: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        force: bool,
    },
}

impl std::fmt::Debug for ReviewChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Settings { settings, unset } => f
                .debug_struct("Settings")
                .field("settings", settings)
                .field("unset", unset)
                .finish(),
            // A value is never printed.
            Self::SecretSet { name, force, .. } => f
                .debug_struct("SecretSet")
                .field("name", name)
                .field("force", force)
                .finish_non_exhaustive(),
            Self::SecretDelete { name, force } => f
                .debug_struct("SecretDelete")
                .field("name", name)
                .field("force", force)
                .finish(),
        }
    }
}

/// The body of `POST /reviews`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareReview {
    /// The space every change is to.
    pub space: SpaceName,
    /// One to [`MAX_CHANGES`] changes, made in this order.
    pub changes: Vec<ReviewChange>,
    /// Where the browser goes back to: a path of the dashboard's own
    /// address in its simplest form (`/`, then letters, digits and
    /// `-._~/`, no `..`, no `//`).
    pub return_to: String,
}

/// Where a review stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    /// Waiting for the person.
    Waiting,
    /// The person agreed, and the changes are being made (or the Hub
    /// stopped before it could say how they ended).
    Running,
    /// The person agreed and every change was made. For a secret that
    /// means the Hub holds it; instances take it as the deployer replaces
    /// them.
    Done,
    /// The person agreed, and the Hub took every change but some are still
    /// being made: a change of settings or a secret that replaces the
    /// instances can still fail after this. The space's page shows how it
    /// ends. Nothing was refused.
    Begun,
    /// The person agreed and a change was refused; see `error`.
    Failed,
    /// The person did not agree in time.
    Expired,
}

/// A review, as the dashboard reads it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Review {
    pub id: String,
    pub space: SpaceName,
    pub state: ReviewState,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    /// The page of the Hub the browser is sent to, on the Hub's own host.
    pub page: String,
    /// The code of the error that ended a failed review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For a failed review: how many changes were made before it stopped,
    /// and of how many (DB-26 (5)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes_made: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes_total: Option<u32>,
}

/// Whether `path` is an address the dashboard may be sent back to: simple
/// enough that no host, scheme, query or fragment can hide in it.
pub fn is_simple_return(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= MAX_RETURN_BYTES
        && !path.starts_with("//")
        && !path.contains("//")
        && !path.split('/').any(|part| part == "..")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_simple_path_is_a_return() {
        for ok in ["/", "/spaces/report-1", "/a/b.c_d~e"] {
            assert!(is_simple_return(ok), "{ok}");
        }
        for bad in [
            "",
            "spaces",
            "//evil.example",
            "/a//b",
            "/../x",
            "/a/..",
            "/a?b=1",
            "/a#b",
            "/a b",
            "/a\\b",
            "/a%2f",
            "https://evil.example/",
            "/é",
        ] {
            assert!(!is_simple_return(bad), "{bad}");
        }
        assert!(!is_simple_return(&format!(
            "/{}",
            "a".repeat(MAX_RETURN_BYTES)
        )));
    }

    #[test]
    fn a_secret_s_value_is_not_printed() {
        let change = ReviewChange::SecretSet {
            name: "KEY".to_owned(),
            value: "hunter2".to_owned(),
            force: false,
        };
        assert!(!format!("{change:?}").contains("hunter2"));
        let body = serde_json::json!({
            "kind": "secret_set", "name": "KEY", "value": "v"
        });
        assert_eq!(
            serde_json::from_value::<ReviewChange>(body).unwrap(),
            ReviewChange::SecretSet {
                name: "KEY".to_owned(),
                value: "v".to_owned(),
                force: false
            }
        );
        let odd = serde_json::json!({ "kind": "secret_set", "name": "K", "value": "v", "x": 1 });
        assert!(serde_json::from_value::<ReviewChange>(odd).is_err());
    }
}
