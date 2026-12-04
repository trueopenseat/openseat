//! Reading the caller's key: `Authorization: Key <token>`, and nothing
//! else. Cookies are never read, so a browser's session cannot be used
//! from another site; `X-Auth-Token` is taken only as RStudio's
//! `anonymous-access`, and only where no key is needed.

use crate::error::ConnectError;
use axum::http::{HeaderMap, StatusCode, header};

/// RStudio's header for its own token flow, which this server does not
/// implement (C16).
pub const X_AUTH_TOKEN: &str = "x-auth-token";
/// The signature that goes with a token of RStudio's flow.
pub const X_AUTH_SIGNATURE: &str = "x-auth-signature";
/// The value R's `addServer()` sends before it has a key.
pub const ANONYMOUS: &str = "anonymous-access";

/// The longest key read. Both forms of the Hub's tokens are far shorter.
const MAX_KEY_LEN: usize = 128;

/// The `401` for a token of RStudio's own sign-in.
fn ide_sign_in() -> ConnectError {
    ConnectError::new(
        StatusCode::UNAUTHORIZED,
        crate::error::CODE_BAD_KEY,
        "auth.invalid_credentials: This server does not take keys made by the IDE's sign-in. \
         Create a token for Posit Connect's clients on the account page (/auth/account) and \
         register it as an API key.",
    )
}

/// Refuses an `X-Auth-Token` other than `anonymous-access`: a token of
/// RStudio's flow, with or without its signature.
pub fn check_x_auth_token(headers: &HeaderMap) -> Result<(), ConnectError> {
    let tokens: Vec<_> = headers.get_all(X_AUTH_TOKEN).iter().collect();
    let only_anonymous = tokens.iter().all(|v| v.as_bytes() == ANONYMOUS.as_bytes());
    if !only_anonymous || headers.contains_key(X_AUTH_SIGNATURE) {
        return Err(if headers.contains_key(X_AUTH_SIGNATURE) {
            ide_sign_in()
        } else {
            ConnectError::bad_key()
        });
    }
    Ok(())
}

/// The key of a request that needs one. Every way it can be missing or
/// malformed gives the same `401`.
pub fn key(headers: &HeaderMap) -> Result<String, ConnectError> {
    check_x_auth_token(headers)?;
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return Err(ConnectError::bad_key());
    };
    let text = value.to_str().map_err(|_| ConnectError::bad_key())?.trim();
    let Some((scheme, token)) = text.split_once(' ') else {
        return Err(ConnectError::bad_key());
    };
    let token = token.trim();
    let well_formed = scheme.eq_ignore_ascii_case("key")
        && !token.is_empty()
        && token.len() <= MAX_KEY_LEN
        && token.bytes().all(|b| b.is_ascii_graphic());
    if well_formed {
        Ok(token.to_owned())
    } else {
        Err(ConnectError::bad_key())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        map
    }

    #[test]
    fn only_a_key_in_the_key_scheme_is_read() {
        let key32 = "aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09";
        assert_eq!(
            key(&headers(&[("authorization", &format!("Key {key32}"))])).unwrap(),
            key32
        );
        assert_eq!(
            key(&headers(&[("authorization", "key  ost_abc ")])).unwrap(),
            "ost_abc"
        );
        for bad in [
            vec![],
            vec![("authorization", "Bearer ost_abc")],
            vec![("authorization", "Key")],
            vec![("authorization", "Key a b")],
            vec![
                ("authorization", "Key ost_abc"),
                ("authorization", "Key ost_def"),
            ],
            vec![("cookie", "__Host-openseat_session=abc")],
            vec![("authorization", "Key ost_abc"), ("x-auth-token", "T123")],
        ] {
            let err = key(&headers(&bad)).unwrap_err();
            assert_eq!(
                (err.status, err.code),
                (StatusCode::UNAUTHORIZED, 30),
                "{bad:?}"
            );
        }
        let long = format!("Key {}", "a".repeat(129));
        assert!(key(&headers(&[("authorization", &long)])).is_err());
    }

    #[test]
    fn rstudio_s_own_tokens_are_refused_with_a_word_about_its_sign_in() {
        assert!(check_x_auth_token(&headers(&[("x-auth-token", "anonymous-access")])).is_ok());
        assert!(check_x_auth_token(&headers(&[])).is_ok());
        let err = check_x_auth_token(&headers(&[
            ("x-auth-token", "T0123"),
            ("x-auth-signature", "abc"),
        ]))
        .unwrap_err();
        assert_eq!(err.status, StatusCode::UNAUTHORIZED);
        assert!(err.error.contains("IDE's sign-in"), "{}", err.error);
        let err = check_x_auth_token(&headers(&[("x-auth-token", "T0123")])).unwrap_err();
        assert_eq!(err.code, 30);
    }
}
