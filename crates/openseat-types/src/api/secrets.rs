//! Secrets of a space. Values go in and never come out.

use super::{Method, QueryBuilder, Route, Timestamp, path};
use crate::id::SpaceName;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `GET /spaces/{name}/secrets`. `collaborator`, scope `read`. Query
/// [`super::PageQuery`]; answers `200` with a [`SecretList`]: names only.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/secrets");

/// `PUT /spaces/{name}/secrets/{secret}`. `collaborator`, scope `deploy`.
/// Body [`PutSecret`]; answers `202` with a [`super::changes::Change`] of
/// kind `secrets`.
pub const PUT: Route = Route::new(Method::Put, "/api/v1/spaces/{name}/secrets/{secret}");

/// `PUT /spaces/{name}/secrets`. `collaborator`, scope `deploy`. Body
/// [`SecretBatch`]: several secrets set and removed as one change. Answers
/// `202` with a [`super::changes::Change`] of kind `secrets`. A name that
/// may not be set refuses the whole request, as do more than 100 names.
/// Removing a secret that is not set is no error, also as the only name;
/// a change that only does that replaces no instance.
pub const BATCH: Route = Route::new(Method::Put, "/api/v1/spaces/{name}/secrets");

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

/// A page of the secrets, as [`super::Page`] is, and what stands beside them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretList {
    pub items: Vec<SecretSummary>,
    /// As [`super::Page::next`].
    pub next: Option<String>,
    /// The variables that the active version gets from values the Hub made
    /// itself: `SECRET_KEY_BASE` for an Elixir space, while neither a secret
    /// nor a plain variable has the name. The same on every page; left out
    /// when there is none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provided_by_hub: Vec<String>,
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

/// Secrets to set and to remove, as one change (stage 3b).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretBatch {
    /// Names and their new values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub set: BTreeMap<String, String>,
    /// Names to remove. A name that is not set is no error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unset: Vec<String>,
    /// As for [`PutSecret`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
}

impl std::fmt::Debug for SecretBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretBatch")
            .field("set", &self.set.keys().collect::<Vec<_>>())
            .field("unset", &self.unset)
            .field("force", &self.force)
            .finish()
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
    fn a_list_names_what_the_hub_provides_and_is_a_page_without_it() {
        let plain = json!({"items": [], "next": "A"});
        let mut list: SecretList = serde_json::from_value(plain.clone()).unwrap();
        assert!(list.provided_by_hub.is_empty());
        round_trip(&list, plain);
        list.provided_by_hub = vec!["SECRET_KEY_BASE".into()];
        let named = json!({"items": [], "next": "A", "provided_by_hub": ["SECRET_KEY_BASE"]});
        round_trip(&list, named.clone());
        // What reads a page reads this too.
        let page: crate::api::Page<SecretSummary> = serde_json::from_value(named).unwrap();
        assert_eq!(page.next.as_deref(), Some("A"));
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
    fn a_batch_round_trips_and_hides_its_values() {
        let body = json!({"set": {"A": "one", "B": "two"}, "unset": ["C"]});
        let batch: SecretBatch = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(batch.set.len(), 2);
        assert_eq!(batch.unset, ["C"]);
        round_trip(&batch, body.clone());
        refuses_unknown::<SecretBatch>(body);
        let shown = format!("{batch:?}");
        assert!(!shown.contains("one") && shown.contains("\"A\""), "{shown}");
        assert_eq!(
            BATCH.fill(&["sales"]).unwrap(),
            "/api/v1/spaces/sales/secrets"
        );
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
