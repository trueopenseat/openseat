//! The identities of an account at sign-in providers.

use super::{Method, Route, path};
use serde::{Deserialize, Serialize};

/// `GET /users/{name}/identities`. `admin`. Answers `200` with a list of
/// [`Identity`], oldest first.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/users/{name}/identities");

/// `POST /users/{name}/identities`. `admin`. Body [`LinkIdentity`];
/// answers `201` with the [`Identity`].
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/users/{name}/identities");

/// `DELETE /users/{name}/identities/{id}`. `admin`. Answers `204`.
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/users/{name}/identities/{id}");

/// The path of a user's identities.
pub fn identities_path(user: &str) -> String {
    path(&LIST, &[user])
}

/// The path of one identity of a user.
pub fn identity_path(user: &str, id: &str) -> String {
    path(&DELETE, &[user, id])
}

/// An identity at a provider, linked to an account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub id: String,
    /// The provider's fixed `id` in the server configuration.
    pub provider: String,
    /// The provider's unchanging identifier of the person.
    pub subject: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkIdentity {
    pub provider: String,
    pub subject: String,
    /// Remove the account's local password, so that it signs in through
    /// providers only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remove_password: bool,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn an_identity_round_trips_in_the_shape_of_the_specification() {
        round_trip(
            &Identity {
                id: "0193a5b0-7c1e-7000-8000-000000000001".into(),
                provider: "corp".into(),
                subject: "00u1a2b3c4".into(),
            },
            json!({
                "id": "0193a5b0-7c1e-7000-8000-000000000001",
                "provider": "corp", "subject": "00u1a2b3c4"
            }),
        );
    }

    #[test]
    fn linking_round_trips_and_refuses_unknown_fields() {
        let body = json!({"provider": "corp", "subject": "00u1a2b3c4"});
        round_trip(
            &LinkIdentity {
                provider: "corp".into(),
                subject: "00u1a2b3c4".into(),
                remove_password: false,
            },
            body.clone(),
        );
        refuses_unknown::<LinkIdentity>(body);
        round_trip(
            &LinkIdentity {
                provider: "corp".into(),
                subject: "s".into(),
                remove_password: true,
            },
            json!({"provider": "corp", "subject": "s", "remove_password": true}),
        );
    }

    #[test]
    fn paths_name_the_user_and_the_identity() {
        assert_eq!(identities_path("alice"), "/api/v1/users/alice/identities");
        assert_eq!(
            identity_path("alice", "0193a5b0-7c1e-7000-8000-000000000001"),
            "/api/v1/users/alice/identities/0193a5b0-7c1e-7000-8000-000000000001"
        );
    }
}
