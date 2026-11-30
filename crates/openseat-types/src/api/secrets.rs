//! Secrets of a space. Values go in and never come out.

use super::{Method, QueryBuilder, Route, Timestamp, path};
use crate::id::SpaceName;
use serde::{Deserialize, Serialize};

/// `GET /spaces/{name}/secrets`. `collaborator`, scope `read`. Query
/// [`super::PageQuery`]; answers `200` with a page of [`SecretSummary`]:
/// names only.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/secrets");

/// `PUT /spaces/{name}/secrets/{secret}`. `collaborator`, scope `deploy`.
/// Body [`PutSecret`]; answers `202` with a [`super::changes::Change`] of
/// kind `secrets`.
pub const PUT: Route = Route::new(Method::Put, "/api/v1/spaces/{name}/secrets/{secret}");

/// `DELETE /spaces/{name}/secrets/{secret}`. `collaborator`, scope
/// `deploy`. Query [`DeleteSecretQuery`]; answers `202` with a change.
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/spaces/{name}/secrets/{secret}");

/// The path the secrets of a space are listed from.
pub fn secrets_path(space: &SpaceName) -> String {
    path(&LIST, &[space.as_str()])
}

/// The path of one secret.
pub fn secret_path(space: &SpaceName, secret: &str) -> String {
    path(&PUT, &[space.as_str(), secret])
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretSummary {
    /// The variable's name.
    pub name: String,
    pub updated_at: Timestamp,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutSecret {
    pub value: String,
    /// Replace the instances at once, without waiting for an instance with
    /// the new value to become ready first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
}

impl std::fmt::Debug for PutSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PutSecret")
            .field("force", &self.force)
            .finish_non_exhaustive()
    }
}

/// `force` for a deletion, which has no body.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteSecretQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
}

impl DeleteSecretQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("force", self.force.as_ref())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn the_list_has_names_and_no_values() {
        let item = SecretSummary {
            name: "DATABASE_URL".into(),
            updated_at: ts("2026-11-29T12:00:00Z"),
        };
        round_trip(
            &item,
            json!({"name": "DATABASE_URL", "updated_at": "2026-11-29T12:00:00.000Z"}),
        );
    }

    #[test]
    fn setting_a_secret_round_trips_and_refuses_unknown_fields() {
        let body = json!({"value": "postgres://u:p@db/x"});
        round_trip(
            &PutSecret {
                value: "postgres://u:p@db/x".into(),
                force: false,
            },
            body.clone(),
        );
        refuses_unknown::<PutSecret>(body);
        round_trip(
            &PutSecret {
                value: String::new(),
                force: true,
            },
            json!({"value": "", "force": true}),
        );
        assert!(serde_json::from_value::<PutSecret>(json!({"force": true})).is_err());
    }

    #[test]
    fn debug_output_never_shows_a_secret() {
        let shown = format!(
            "{:?}",
            PutSecret {
                value: "hunter2-hunter2".into(),
                force: false
            }
        );
        assert!(!shown.contains("hunter2"), "{shown}");
    }

    #[test]
    fn secret_paths_encode_the_secret_name() {
        let space: SpaceName = "sales".parse().unwrap();
        assert_eq!(secrets_path(&space), "/api/v1/spaces/sales/secrets");
        assert_eq!(
            secret_path(&space, "DATABASE_URL"),
            "/api/v1/spaces/sales/secrets/DATABASE_URL"
        );
        // A hostile name stays one segment.
        assert_eq!(
            secret_path(&space, "../access?x=1"),
            "/api/v1/spaces/sales/secrets/..%2Faccess%3Fx%3D1"
        );
        assert_eq!(DeleteSecretQuery::default().to_query(), "");
        assert_eq!(
            DeleteSecretQuery { force: Some(true) }.to_query(),
            "?force=true"
        );
        refuses_unknown::<DeleteSecretQuery>(json!({"force": true}));
    }
}
