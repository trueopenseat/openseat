//! Accounts.

use super::{Method, QueryBuilder, Route, Timestamp, path};
use crate::id::UserId;
use serde::{Deserialize, Serialize};

/// `GET /users/me`. Any role, scope `read`. Answers `200` with [`User`].
pub const ME: Route = Route::new(Method::Get, "/api/v1/users/me");

/// `GET /users`. `admin`. Query [`UserListQuery`]; answers `200` with a
/// page of [`User`].
pub const LIST: Route = Route::new(Method::Get, "/api/v1/users");

/// `POST /users`. `admin`. Body [`CreateUser`]; answers `201` with the
/// [`User`], including its one-time password.
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/users");

/// `GET /users/{name}`. `admin`. Answers `200` with [`User`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/users/{name}");

/// `PATCH /users/{name}`. `admin`. Takes `If-Match`. Body [`UpdateUser`];
/// answers `200` with [`User`], with `ownerless` where the change disabled the
/// last owner of a galaxy.
pub const UPDATE: Route = Route::new(Method::Patch, "/api/v1/users/{name}").with_if_match();

/// `DELETE /users/{name}`. `admin`. Answers `204`, or `200` with
/// [`super::galaxies::OwnerlessGalaxies`] where galaxies lost their last owner
/// with the account.
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/users/{name}");

/// The path of one user.
pub fn user_path(name: &str) -> String {
    path(&GET, &[name])
}

/// A server role an account holds, and how.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldRole {
    pub name: String,
    /// `direct`, or `group:<name>`.
    pub via: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: UserId,
    pub name: String,
    pub email: Option<String>,
    /// The name of the server role the account holds itself.
    pub role: String,
    /// Every server role the account holds, directly and by groups.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<HeldRole>,
    pub disabled: bool,
    /// The user signs in next with a one-time password and must replace it.
    pub must_change_password: bool,
    /// The user switched off all mail from the Hub.
    #[serde(default)]
    pub mail_off: bool,
    /// The names of the groups the user is in.
    pub groups: Vec<String>,
    /// The user's number: an integer given in order of creation and
    /// never given again (stage 3b). Posit Connect's clients know a user
    /// by it. Absent in answers of a Hub before stage 3b.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
    pub revision: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// Present only in the answer that created it: after `POST /users`, and
    /// after `PATCH` with `reset_password`. Valid for 24 hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_time_password: Option<String>,
    /// The server and account permissions the account holds, by name and
    /// sorted: what its server roles give, whatever the credential of the
    /// request allows. Filled only by `GET /users/me`; absent in the
    /// answers of a Hub before roles could be changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<String>,
    /// The galaxies that lost their last owner with the change. Present only
    /// in the answer of the `PATCH` that disabled the account, and only when
    /// there are such galaxies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ownerless: Option<super::galaxies::OwnerlessGalaxies>,
}

impl std::fmt::Debug for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("role", &self.role)
            .field("disabled", &self.disabled)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Only users whose name contains this text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
}

impl UserListQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("limit", self.limit.as_ref())
            .opt("after", self.after.as_ref())
            .opt("q", self.q.as_ref())
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateUser {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// The name of a server role.
    pub role: String,
}

/// A partial update: a field that is absent is left alone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateUser {
    /// `null` removes the email address.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::clearable::deserialize"
    )]
    pub email: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Disabling ends the user's sessions and content sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    /// Replace the password with a new one-time password, returned once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset_password: bool,
}

#[cfg(test)]
mod tests {
    use super::super::ServerRole;
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    fn alice() -> User {
        User {
            id: "0193a5b0-0000-7000-8000-000000000001".parse().unwrap(),
            name: "alice".into(),
            email: Some("alice@example.com".into()),
            role: "publisher".into(),
            roles: Vec::new(),
            disabled: false,
            must_change_password: true,
            mail_off: false,
            groups: vec!["data-science".into()],
            number: None,
            revision: 1,
            created_at: ts("2026-11-29T12:00:00Z"),
            updated_at: ts("2026-11-29T12:00:00Z"),
            one_time_password: None,
            permissions: Vec::new(),
            ownerless: None,
        }
    }

    #[test]
    fn a_role_is_a_name_and_an_old_client_reads_a_custom_one_as_unknown() {
        let mut user = alice();
        user.role = "log-auditors".into();
        user.roles = vec![HeldRole {
            name: "log-auditors".into(),
            via: "group:support".into(),
        }];
        let value = serde_json::to_value(&user).unwrap();
        assert_eq!(value["roles"][0]["via"], "group:support");
        let back: User = serde_json::from_value(value).unwrap();
        assert!(back == user);
        let old: ServerRole = serde_json::from_value(serde_json::json!("log-auditors")).unwrap();
        assert_eq!(old, ServerRole::Unknown);
    }

    #[test]
    fn a_user_round_trips() {
        let body = json!({
            "id": "0193a5b0-0000-7000-8000-000000000001", "name": "alice",
            "email": "alice@example.com", "role": "publisher", "disabled": false,
            "must_change_password": true, "mail_off": false, "groups": ["data-science"],
            "revision": 1,
            "created_at": "2026-11-29T12:00:00.000Z", "updated_at": "2026-11-29T12:00:00.000Z"
        });
        round_trip(&alice(), body.clone());

        let mut created = alice();
        created.one_time_password = Some("otp-value-1234".into());
        let mut with_otp = body;
        with_otp["one_time_password"] = json!("otp-value-1234");
        round_trip(&created, with_otp.clone());
        assert!(!format!("{created:?}").contains("otp-value-1234"));

        let mut numbered = created;
        numbered.number = Some(7);
        let mut with_number = with_otp;
        with_number["number"] = json!(7);
        round_trip(&numbered, with_number);
    }

    #[test]
    fn creating_a_user_round_trips_and_refuses_unknown_fields() {
        let body = json!({"name": "bob", "role": "viewer"});
        round_trip(
            &CreateUser {
                name: "bob".into(),
                email: None,
                role: "viewer".into(),
            },
            body.clone(),
        );
        refuses_unknown::<CreateUser>(body);
        // A password cannot be chosen by the administrator.
        assert!(
            serde_json::from_value::<CreateUser>(
                json!({"name": "bob", "role": "viewer", "password": "x"})
            )
            .is_err()
        );
    }

    #[test]
    fn an_update_tells_absent_from_null() {
        round_trip(&UpdateUser::default(), json!({}));
        round_trip(
            &UpdateUser {
                email: Some(None),
                role: Some("admin".into()),
                disabled: Some(true),
                reset_password: true,
            },
            json!({"email": null, "role": "admin", "disabled": true, "reset_password": true}),
        );
        round_trip(
            &UpdateUser {
                email: Some(Some("a@b.example".into())),
                ..UpdateUser::default()
            },
            json!({"email": "a@b.example"}),
        );
        refuses_unknown::<UpdateUser>(json!({"disabled": false}));
    }

    #[test]
    fn user_paths_encode_the_name() {
        assert_eq!(ME.path, "/api/v1/users/me");
        assert_eq!(user_path("alice"), "/api/v1/users/alice");
        assert_eq!(user_path("a/b c@d"), "/api/v1/users/a%2Fb%20c%40d");
        let q = UserListQuery {
            limit: Some(5),
            after: None,
            q: Some("al".into()),
        };
        assert_eq!(q.to_query(), "?limit=5&q=al");
        refuses_unknown::<UserListQuery>(json!({"q": "al"}));
    }
}
