//! Who may open and change a space.

use super::{Method, PrincipalKind, Route, path};
use crate::id::SpaceName;
use crate::project::Visibility;
use serde::{Deserialize, Serialize};

/// `GET /spaces/{name}/access`. `owner`, scope `read`. Answers `200`
/// with [`Access`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/access");

/// `PUT /spaces/{name}/access`. `owner`, scope `deploy`. Takes `If-Match`
/// with the `revision` of the [`Access`] read before. Body [`PutAccess`],
/// which replaces the visibility and the whole rule list; answers `200`
/// with [`Access`].
pub const PUT: Route = Route::new(Method::Put, "/api/v1/spaces/{name}/access").with_if_match();

/// The path of a space's access.
pub fn access_path(space: &SpaceName) -> String {
    path(&GET, &[space.as_str()])
}

/// One rule: a user or a group, and the role it has on the space.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessRule {
    pub principal_kind: PrincipalKind,
    /// The user name or group name.
    pub principal: String,
    /// The name of a space role.
    pub role: String,
}

/// A space's access. The space's owner has the role `owner` without a rule
/// and is not listed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    pub visibility: Visibility,
    pub rules: Vec<AccessRule>,
    /// The server roles whose every-space role reaches this space.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub every_space_roles: Vec<String>,
    /// The revision of the space, which changes with its access.
    pub revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutAccess {
    pub visibility: Visibility,
    /// At most one rule for a principal.
    pub rules: Vec<AccessRule>,
}

#[cfg(test)]
mod tests {
    use super::super::SpaceRole;
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    fn rules() -> Vec<AccessRule> {
        vec![
            AccessRule {
                principal_kind: PrincipalKind::Group,
                principal: "data-science".into(),
                role: "viewer".into(),
            },
            AccessRule {
                principal_kind: PrincipalKind::User,
                principal: "bob".into(),
                role: "collaborator".into(),
            },
        ]
    }

    fn rules_json() -> serde_json::Value {
        json!([
            {"principal_kind": "group", "principal": "data-science", "role": "viewer"},
            {"principal_kind": "user", "principal": "bob", "role": "collaborator"}
        ])
    }

    #[test]
    fn access_round_trips() {
        round_trip(
            &Access {
                visibility: Visibility::Private,
                rules: rules(),
                every_space_roles: Vec::new(),
                revision: 7,
            },
            json!({"visibility": "private", "rules": rules_json(), "revision": 7}),
        );
    }

    #[test]
    fn replacing_access_round_trips_and_refuses_unknown_fields() {
        let body = json!({"visibility": "all_users", "rules": rules_json()});
        round_trip(
            &PutAccess {
                visibility: Visibility::AllUsers,
                rules: rules(),
            },
            body.clone(),
        );
        refuses_unknown::<PutAccess>(body);
        // Both parts are required: a forgotten list must not clear the rules.
        assert!(serde_json::from_value::<PutAccess>(json!({"visibility": "public"})).is_err());
        assert!(serde_json::from_value::<PutAccess>(json!({"rules": []})).is_err());
    }

    #[test]
    fn a_rule_with_an_unknown_role_kind_or_field_is_refused() {
        for bad in [
            json!({"principal_kind": "everyone", "principal": "*", "role": "viewer"}),
            json!({"principal_kind": "user", "principal": "bob", "role": "viewer", "x": 1}),
            json!({"principal_kind": "user", "role": "viewer"}),
        ] {
            assert!(
                serde_json::from_value::<AccessRule>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_rule_names_its_role_and_an_old_client_reads_a_custom_one_as_unknown() {
        let rule: AccessRule = serde_json::from_value(
            json!({"principal_kind": "user", "principal": "bob", "role": "log-reader"}),
        )
        .unwrap();
        assert_eq!(rule.role, "log-reader");
        let old: SpaceRole = serde_json::from_value(json!(rule.role)).unwrap();
        assert_eq!(old, SpaceRole::Unknown);
    }

    #[test]
    fn the_roles_that_reach_every_space_are_listed_and_left_out_when_none() {
        let access = Access {
            visibility: Visibility::Private,
            rules: Vec::new(),
            every_space_roles: vec!["admin".into()],
            revision: 1,
        };
        let value = serde_json::to_value(&access).unwrap();
        assert_eq!(value["every_space_roles"], json!(["admin"]));
        let none: Access =
            serde_json::from_value(json!({"visibility": "private", "rules": [], "revision": 1}))
                .unwrap();
        assert!(none.every_space_roles.is_empty());
    }

    #[test]
    fn the_access_path_names_the_space() {
        assert_eq!(
            access_path(&"sales".parse().unwrap()),
            "/api/v1/spaces/sales/access"
        );
        assert_eq!(GET.path, PUT.path);
    }
}
