//! Signing in from the CLI, and changing a password.

use super::{Method, Route, Timestamp};
use crate::id::TokenId;
use serde::{Deserialize, Serialize};

/// `POST /auth/token`. Needs no token. Body [`TokenRequest`]; answers `200`
/// with [`TokenResponse`], or `403 auth.password_change_required` whose
/// `detail` is [`PasswordChangeRequired`].
pub const TOKEN: Route = Route::new(Method::Post, "/api/v1/auth/token");

/// `POST /auth/password`. Body [`PasswordRequest`]; answers `204`. The
/// caller presents, as `Authorization: Bearer`, either a token of its own
/// (then `current_password` is required) or a change token.
pub const PASSWORD: Route = Route::new(Method::Post, "/api/v1/auth/password");

/// What every token value begins with.
pub const TOKEN_PREFIX: &str = "ost_";

/// `POST /auth/dashboard-token`. Needs no token. Body
/// [`DashboardTokenRequest`]: the one-time code the Hub gave the browser
/// and the secret whose digest the browser sent with it. Answers `200`
/// with [`DashboardTokenResponse`].
pub const DASHBOARD_TOKEN: Route = Route::new(Method::Post, "/api/v1/auth/dashboard-token");

/// `POST /auth/dashboard-token/renew`. The caller presents its current
/// dashboard token as the bearer token; answers `200` with
/// [`DashboardTokenResponse`], whose token replaces the one presented.
pub const DASHBOARD_RENEW: Route = Route::new(Method::Post, "/api/v1/auth/dashboard-token/renew");

/// What every value of a dashboard token begins with, so that the server
/// tells it from other tokens without a look-up.
pub const DASHBOARD_TOKEN_PREFIX: &str = "osd_";

/// The length of the digest of a dashboard secret, and of the secret and
/// the code: 43 characters of base64url, the form of a SHA-256 digest.
pub const DASHBOARD_VALUE_LEN: usize = 43;

/// How long a dashboard token lives, in seconds (design: ten minutes).
pub const DASHBOARD_TOKEN_SECS: u64 = 600;

/// How long the code of the dashboard's exchange is good, in seconds.
pub const DASHBOARD_CODE_SECS: u64 = 60;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DashboardTokenRequest {
    /// The one-time code from the address the Hub sent the browser back to.
    pub code: String,
    /// The secret whose digest (SHA-256, base64url without padding) was
    /// the `challenge` of the first step.
    pub secret: String,
}

impl std::fmt::Debug for DashboardTokenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DashboardTokenRequest")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardTokenResponse {
    /// The token value. It is not shown again.
    pub token: String,
    pub expires_at: Timestamp,
    /// How many seconds the token lives from the moment the Hub answered,
    /// by the Hub's own clock, so that a client counts the token's life from
    /// the arrival of the answer and never compares its clock with the
    /// Hub's. A server older than this field does not send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
}

impl std::fmt::Debug for DashboardTokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DashboardTokenResponse")
            .field("expires_at", &self.expires_at)
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

/// What every change token begins with, so that the server can tell it from
/// a token without a lookup.
pub const CHANGE_TOKEN_PREFIX: &str = "osc_";

/// The fewest characters a password may have.
pub const MIN_PASSWORD_LEN: usize = 12;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenRequest {
    pub username: String,
    pub password: String,
    /// What the token is for, shown in the list of tokens.
    pub label: String,
    /// Ask for the `admin` scope as well. Refused with `auth.forbidden`
    /// unless the user has the `admin` role.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub admin: bool,
    /// The id of a provider of type `pam` (stage 3c): the user name and
    /// password are those of a host account. Absent for a local account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

// A password must not reach a log through `{:?}`, nor a user name: what
// was typed into the name field may be a password.
impl std::fmt::Debug for TokenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenRequest")
            .field("username", &"<redacted>")
            .field("password", &"<redacted>")
            .field("label", &self.label)
            .field("admin", &self.admin)
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenResponse {
    /// The token's id, by which `openseat logout` revokes it. A server
    /// older than this field does not send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<TokenId>,
    /// The token value. It is not shown again.
    pub token: String,
    pub expires_at: Timestamp,
}

impl std::fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenResponse")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// The `detail` of `auth.password_change_required`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordChangeRequired {
    /// Accepted once by `POST /auth/password`, as the bearer token.
    pub change_token: String,
}

impl std::fmt::Debug for PasswordChangeRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasswordChangeRequired")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasswordRequest {
    pub new_password: String,
    /// Required when the caller presents a token of its own, not a change
    /// token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_password: Option<String>,
}

impl std::fmt::Debug for PasswordRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasswordRequest").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn a_token_request_round_trips_and_refuses_unknown_fields() {
        let request = TokenRequest {
            username: "alice".into(),
            password: "correct horse battery".into(),
            label: "laptop".into(),
            admin: false,
            provider: None,
        };
        let body = json!({
            "username": "alice", "password": "correct horse battery", "label": "laptop"
        });
        round_trip(&request, body.clone());
        refuses_unknown::<TokenRequest>(body);
        round_trip(
            &TokenRequest {
                admin: true,
                ..request
            },
            json!({
                "username": "alice", "password": "correct horse battery",
                "label": "laptop", "admin": true
            }),
        );
        assert!(serde_json::from_value::<TokenRequest>(json!({"username": "alice"})).is_err());
    }

    #[test]
    fn a_token_request_shows_neither_the_name_nor_the_password() {
        let request = TokenRequest {
            username: "typed name 1".into(),
            password: "typed password 2".into(),
            label: "laptop".into(),
            admin: false,
            provider: Some("host".into()),
        };
        let shown = format!("{request:?}");
        assert!(!shown.contains("typed name 1"), "{shown}");
        assert!(!shown.contains("typed password 2"), "{shown}");
        assert!(shown.contains("laptop"), "{shown}");
    }

    #[test]
    fn a_token_response_round_trips() {
        let id: TokenId = "0193a5b0-7c1e-7000-8000-000000000001".parse().unwrap();
        round_trip(
            &TokenResponse {
                id: Some(id),
                token: "ost_abc".into(),
                expires_at: ts("2026-12-30T00:00:00Z"),
            },
            json!({
                "id": "0193a5b0-7c1e-7000-8000-000000000001",
                "token": "ost_abc", "expires_at": "2026-12-30T00:00:00.000Z"
            }),
        );
        // A server older than the id still answers a newer client.
        round_trip(
            &TokenResponse {
                id: None,
                token: "ost_abc".into(),
                expires_at: ts("2026-12-30T00:00:00Z"),
            },
            json!({"token": "ost_abc", "expires_at": "2026-12-30T00:00:00.000Z"}),
        );
        round_trip(
            &PasswordChangeRequired {
                change_token: "osc_x".into(),
            },
            json!({"change_token": "osc_x"}),
        );
    }

    #[test]
    fn a_dashboard_token_response_says_its_life_in_seconds_and_an_older_one_does_not() {
        round_trip(
            &DashboardTokenResponse {
                token: "osd_abc".into(),
                expires_at: ts("2026-12-30T00:00:00Z"),
                expires_in: Some(600),
            },
            json!({
                "token": "osd_abc", "expires_at": "2026-12-30T00:00:00.000Z",
                "expires_in": 600
            }),
        );
        round_trip(
            &DashboardTokenResponse {
                token: "osd_abc".into(),
                expires_at: ts("2026-12-30T00:00:00Z"),
                expires_in: None,
            },
            json!({"token": "osd_abc", "expires_at": "2026-12-30T00:00:00.000Z"}),
        );
    }

    #[test]
    fn a_password_request_round_trips_and_refuses_unknown_fields() {
        round_trip(
            &PasswordRequest {
                new_password: "a new long password".into(),
                current_password: Some("the old password".into()),
            },
            json!({"new_password": "a new long password", "current_password": "the old password"}),
        );
        round_trip(
            &PasswordRequest {
                new_password: "a new long password".into(),
                current_password: None,
            },
            json!({"new_password": "a new long password"}),
        );
        refuses_unknown::<PasswordRequest>(json!({"new_password": "a new long password"}));
    }

    #[test]
    fn debug_output_never_shows_a_password_or_token() {
        let secret = "s3cret-value-xyz";
        let shown = format!(
            "{:?}{:?}{:?}{:?}",
            TokenRequest {
                username: "alice".into(),
                password: secret.into(),
                label: "l".into(),
                admin: false,
                provider: None,
            },
            TokenResponse {
                id: None,
                token: secret.into(),
                expires_at: ts("2026-12-30T00:00:00Z")
            },
            PasswordChangeRequired {
                change_token: secret.into()
            },
            PasswordRequest {
                new_password: secret.into(),
                current_password: Some(secret.into())
            },
        );
        assert!(!shown.contains(secret), "{shown}");
        // Nor the user name: what was typed there may be a password.
        assert!(!shown.contains("alice"), "{shown}");
    }
}
