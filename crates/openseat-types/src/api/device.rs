//! Signing in from the CLI through the browser: the device authorisation
//! grant of RFC 8628, with the Hub as its own authorisation server.

use super::tokens::TokenScope;
use super::{Method, Route, Timestamp};
use crate::id::TokenId;
use serde::{Deserialize, Serialize};

/// `POST /auth/device`. Needs no token. Body [`DeviceRequest`]; answers
/// `200` with [`DeviceResponse`]. Limited in rate per client address.
pub const START: Route = Route::new(Method::Post, "/api/v1/auth/device");

/// `POST /auth/device/token`. Needs no token. Body [`DeviceTokenRequest`];
/// answers `200` with [`DeviceTokenResponse`], once, or `400` with
/// [`DeviceTokenError`].
pub const TOKEN: Route = Route::new(Method::Post, "/api/v1/auth/device/token");

/// The page on the Hub host where the user types the user code.
pub const VERIFICATION_PATH: &str = "/auth/device";

/// How long a device code can be used, in seconds.
pub const EXPIRES_IN_SECONDS: u64 = 600;

/// The fewest seconds between two polls of one device code.
pub const INTERVAL_SECONDS: u64 = 5;

/// The number of letters and digits in a user code.
pub const USER_CODE_LEN: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRequest {
    /// What is asking, shown to the user on the approval page as supplied
    /// by the requester, and afterwards as the label of the token.
    pub label: String,
    /// The scopes asked for. Without it: `read`, `deploy` and `run`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<TokenScope>>,
    /// Ask for a recent sign-in (`openseat login --fresh`): the approval
    /// page has the person prove who they are again, and the token then
    /// counts as a recent sign-in for 15 minutes. Left out when false, so
    /// that a Hub of before takes an ordinary request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceResponse {
    /// The secret the CLI polls with. It is never shown to the user.
    pub device_code: String,
    /// What the user types on the page: 8 letters and digits, shown as
    /// two groups of four.
    pub user_code: String,
    /// The address of the page where the user types the code.
    pub verification_uri: String,
    /// Seconds until both codes expire.
    pub expires_in: u64,
    /// The fewest seconds between two polls.
    pub interval: u64,
}

// The device code is a credential and must not reach a log.
impl std::fmt::Debug for DeviceResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceResponse")
            .field("verification_uri", &self.verification_uri)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceTokenRequest {
    pub device_code: String,
}

impl std::fmt::Debug for DeviceTokenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceTokenRequest").finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTokenResponse {
    /// The token's id, by which `openseat logout` revokes it.
    pub id: TokenId,
    /// The token value. It is not shown again.
    pub token: String,
    pub expires_at: Timestamp,
    /// The scopes the token carries.
    pub scopes: Vec<TokenScope>,
    /// The name of the account that approved.
    pub user: String,
}

impl std::fmt::Debug for DeviceTokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceTokenResponse")
            .field("id", &self.id)
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

/// Why a poll gave no token: the `error` values of RFC 8628.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevicePollError {
    /// Nobody has decided yet: poll again after the interval.
    AuthorizationPending,
    /// The poll came sooner than the interval allows: wait longer.
    SlowDown,
    /// The code is unknown, has expired, or was used already.
    ExpiredToken,
    /// The user chose Deny.
    AccessDenied,
}

/// The body of the `400` answer of [`TOKEN`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTokenError {
    pub error: DevicePollError,
    /// One sentence for a person.
    pub error_description: String,
}

/// A user code as it is shown: `ABCD-EFGH`.
pub fn display_user_code(code: &str) -> String {
    if code.len() == USER_CODE_LEN && code.is_ascii() {
        format!("{}-{}", &code[..4], &code[4..])
    } else {
        code.to_owned()
    }
}

/// A user code as it was typed, made comparable: letters in upper case,
/// with spaces and hyphens removed. `None` when what remains is not 8
/// letters and digits.
pub fn normalize_user_code(typed: &str) -> Option<String> {
    let code: String = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (code.len() == USER_CODE_LEN && code.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(code)
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn the_request_round_trips_and_refuses_unknown_fields() {
        round_trip(
            &DeviceRequest {
                label: "openseat CLI on laptop".into(),
                scopes: None,
                fresh: false,
            },
            json!({"label": "openseat CLI on laptop"}),
        );
        round_trip(
            &DeviceRequest {
                label: "l".into(),
                scopes: Some(vec![TokenScope::Read, TokenScope::Admin]),
                fresh: false,
            },
            json!({"label": "l", "scopes": ["read", "admin"]}),
        );
        round_trip(
            &DeviceRequest {
                label: "l".into(),
                scopes: None,
                fresh: true,
            },
            json!({"label": "l", "fresh": true}),
        );
        refuses_unknown::<DeviceRequest>(json!({"label": "l"}));
        refuses_unknown::<DeviceTokenRequest>(json!({"device_code": "x"}));
        assert!(
            serde_json::from_value::<DeviceRequest>(json!({"label": "l", "scopes": ["root"]}))
                .is_err()
        );
    }

    #[test]
    fn the_answers_have_the_names_of_the_grant() {
        round_trip(
            &DeviceResponse {
                device_code: "secret".into(),
                user_code: "ABCD2345".into(),
                verification_uri: "https://hub.example.com/auth/device".into(),
                expires_in: EXPIRES_IN_SECONDS,
                interval: INTERVAL_SECONDS,
            },
            json!({
                "device_code": "secret", "user_code": "ABCD2345",
                "verification_uri": "https://hub.example.com/auth/device",
                "expires_in": 600, "interval": 5
            }),
        );
        for (error, text) in [
            (
                DevicePollError::AuthorizationPending,
                "authorization_pending",
            ),
            (DevicePollError::SlowDown, "slow_down"),
            (DevicePollError::ExpiredToken, "expired_token"),
            (DevicePollError::AccessDenied, "access_denied"),
        ] {
            round_trip(
                &DeviceTokenError {
                    error,
                    error_description: "why".into(),
                },
                json!({"error": text, "error_description": "why"}),
            );
        }
        assert_eq!(START.fill(&[]).unwrap(), "/api/v1/auth/device");
        assert_eq!(TOKEN.fill(&[]).unwrap(), "/api/v1/auth/device/token");
    }

    #[test]
    fn debug_output_never_shows_a_code_or_token() {
        let secret = "s3cret-value-xyz";
        let shown = format!(
            "{:?}{:?}{:?}",
            DeviceResponse {
                device_code: secret.into(),
                user_code: secret.into(),
                verification_uri: "u".into(),
                expires_in: 1,
                interval: 1
            },
            DeviceTokenRequest {
                device_code: secret.into()
            },
            DeviceTokenResponse {
                id: "0193a5b0-7c1e-7000-8000-000000000001".parse().unwrap(),
                token: secret.into(),
                expires_at: ts("2026-12-30T00:00:00Z"),
                scopes: vec![TokenScope::Read],
                user: "alice".into()
            },
        );
        assert!(!shown.contains(secret), "{shown}");
    }

    #[test]
    fn a_user_code_is_shown_in_two_groups_and_read_however_it_is_typed() {
        assert_eq!(display_user_code("ABCD2345"), "ABCD-2345");
        assert_eq!(display_user_code("short"), "short");
        for typed in ["ABCD2345", "abcd-2345", " abcd 2345 ", "AbCd-2345"] {
            assert_eq!(
                normalize_user_code(typed).as_deref(),
                Some("ABCD2345"),
                "{typed}"
            );
        }
        for typed in ["", "ABCD234", "ABCD23456", "ABCD-234!", "ÄBCD2345"] {
            assert_eq!(normalize_user_code(typed), None, "{typed}");
        }
    }
}
