//! Groups of users.

use super::{Method, Route, Timestamp, path};
use crate::id::GroupId;
use serde::{Deserialize, Serialize};

/// `GET /groups`. `admin`. Query [`super::PageQuery`]; answers `200` with a
/// page of [`Group`].
pub const LIST: Route = Route::new(Method::Get, "/api/v1/groups");

/// `POST /groups`. `admin`. Body [`GroupBody`]; answers `201` with [`Group`].
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/groups");

/// `GET /groups/{name}`. `admin`. Answers `200` with [`Group`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/groups/{name}");

/// `PUT /groups/{name}`. `admin`. Takes `If-Match`. Body [`GroupBody`], which
/// replaces the name and the whole member list; answers `200` with [`Group`].
pub const PUT: Route = Route::new(Method::Put, "/api/v1/groups/{name}").with_if_match();

/// `DELETE /groups/{name}`. `admin`. Answers `204`.
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/groups/{name}");

/// The path of one group.
pub fn group_path(name: &str) -> String {
    path(&GET, &[name])
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub id: GroupId,
    pub name: String,
    /// User names, sorted.
    pub members: Vec<String>,
    /// The name of the server role the group holds, if it holds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub revision: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// The body of both `POST /groups` and `PUT /groups/{name}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupBody {
    pub name: String,
    /// User names. An unknown name is refused with `request.invalid`.
    #[serde(default)]
    pub members: Vec<String>,
    /// The name of a server role for the group. Absent keeps the role the
    /// group holds; `null` takes it away.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::clearable::deserialize"
    )]
    pub role: Option<Option<String>>,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn a_group_round_trips() {
        round_trip(
            &Group {
                id: "0193a5b0-0000-7000-8000-000000000002".parse().unwrap(),
                name: "data-science".into(),
                members: vec!["alice".into(), "bob".into()],
                role: None,
                revision: 3,
                created_at: ts("2026-11-29T12:00:00Z"),
                updated_at: ts("2026-11-29T12:30:00Z"),
            },
            json!({
                "id": "0193a5b0-0000-7000-8000-000000000002", "name": "data-science",
                "members": ["alice", "bob"], "revision": 3,
                "created_at": "2026-11-29T12:00:00.000Z", "updated_at": "2026-11-29T12:30:00.000Z"
            }),
        );
    }

    #[test]
    fn a_group_body_round_trips_and_refuses_unknown_fields() {
        let body = json!({"name": "ops", "members": ["carol"]});
        round_trip(
            &GroupBody {
                name: "ops".into(),
                members: vec!["carol".into()],
                role: None,
            },
            body.clone(),
        );
        refuses_unknown::<GroupBody>(body);
        let empty: GroupBody = serde_json::from_value(json!({"name": "ops"})).unwrap();
        assert!(empty.members.is_empty());
    }

    #[test]
    fn a_role_in_a_group_body_is_kept_set_or_taken_away() {
        let read = |v| serde_json::from_value::<GroupBody>(v).unwrap().role;
        assert_eq!(read(json!({"name": "ops"})), None);
        assert_eq!(read(json!({"name": "ops", "role": null})), Some(None));
        assert_eq!(
            read(json!({"name": "ops", "role": "log-reader"})),
            Some(Some("log-reader".to_owned()))
        );
        let sent = GroupBody {
            name: "ops".into(),
            members: Vec::new(),
            role: Some(None),
        };
        assert_eq!(serde_json::to_value(&sent).unwrap()["role"], json!(null));
    }

    #[test]
    fn group_paths_encode_the_name() {
        assert_eq!(group_path("data-science"), "/api/v1/groups/data-science");
        assert_eq!(group_path("R&D team"), "/api/v1/groups/R%26D%20team");
    }
}
