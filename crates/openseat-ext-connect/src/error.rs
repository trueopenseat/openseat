//! Connect's error form, and how the Hub's errors become it.
//!
//! Every error is `{"code": <integer>, "error": "<text>", "payload": null}`
//! (§2, "Error codes"). Codes 30 and 4 are those the clients interpret; any
//! other refusal is code 1 with the Hub's code at the start of the text.

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;

/// A refused key: none, wrong, expired, revoked, or of a disabled account.
pub const CODE_BAD_KEY: i64 = 30;
/// Not found, the same for everything that does not exist for the caller.
pub const CODE_NOT_FOUND: i64 = 4;
/// Any other refusal.
pub const CODE_OTHER: i64 = 1;

/// The text of every refused key. It is the same whatever was wrong with
/// the key, so that an answer says nothing about which keys exist.
pub const BAD_KEY_TEXT: &str = "auth.invalid_credentials: The API key is not valid, has expired \
     or was revoked. This server takes the API keys made on its account page (/auth/account), \
     sent as `Authorization: Key <key>`.";

/// The text of every not-found answer (C8).
pub const NOT_FOUND_TEXT: &str = "request.not_found: The requested object does not exist, or you \
     may not see it.";

/// An answer of Connect's API that is not a success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectError {
    pub status: StatusCode,
    pub code: i64,
    pub error: String,
}

impl ConnectError {
    pub fn new(status: StatusCode, code: i64, error: impl Into<String>) -> Self {
        Self {
            status,
            code,
            error: error.into(),
        }
    }

    /// The `401` of a refused key.
    pub fn bad_key() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, CODE_BAD_KEY, BAD_KEY_TEXT)
    }

    /// The uniform `404`.
    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, CODE_NOT_FOUND, NOT_FOUND_TEXT)
    }

    /// A `501` with its text.
    pub fn not_implemented(text: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_IMPLEMENTED, CODE_OTHER, text)
    }

    /// An error answer of the Hub's API, in Connect's form. A `401` and a
    /// `404` take the fixed texts above, whatever the Hub said; any other
    /// keeps its status, with the Hub's code and message in its text.
    pub fn from_hub(status: StatusCode, hub_code: &str, hub_message: &str) -> Self {
        match status {
            StatusCode::UNAUTHORIZED => Self::bad_key(),
            StatusCode::NOT_FOUND => Self::not_found(),
            _ => {
                let code = if hub_code.is_empty() {
                    "hub.error"
                } else {
                    hub_code
                };
                Self::new(status, CODE_OTHER, format!("{code}: {hub_message}"))
            }
        }
    }

    pub fn into_response(self) -> Response {
        json(
            self.status,
            &serde_json::json!({ "code": self.code, "error": self.error, "payload": null }),
        )
    }
}

/// A JSON answer with `Content-Type: application/json`.
pub fn json(status: StatusCode, value: &serde_json::Value) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_errors_take_connect_s_codes_and_uniform_texts() {
        let e = ConnectError::from_hub(StatusCode::UNAUTHORIZED, "auth.token_expired", "expired");
        assert_eq!(
            (e.status, e.code, e.error.as_str()),
            (StatusCode::UNAUTHORIZED, 30, BAD_KEY_TEXT)
        );
        let e = ConnectError::from_hub(StatusCode::NOT_FOUND, "request.not_found", "no space x");
        assert_eq!((e.code, e.error.as_str()), (4, NOT_FOUND_TEXT));
        let e = ConnectError::from_hub(
            StatusCode::FORBIDDEN,
            "auth.forbidden",
            "This token's scopes do not cover the request.",
        );
        assert_eq!(e.status, StatusCode::FORBIDDEN);
        assert_eq!(e.code, 1);
        assert_eq!(
            e.error,
            "auth.forbidden: This token's scopes do not cover the request."
        );
    }
}
