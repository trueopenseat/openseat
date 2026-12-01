//! The origin rule for the Hub host.
//!
//! A browser attaches the session cookie to any request it is made to
//! send. The cookie counts only on the Hub's pages (`/`, `/auth/*`): the
//! API takes a token and nothing else. So the rule protects the forms of
//! those pages: a form that signs someone in, out, or sets a password
//! must have been posted from the Hub's own pages.
//!
//! The rule is applied to every request for the Hub host all the same,
//! as stage 1 §8 states it, and not only to the paths of the forms: it
//! costs nothing, and a route added later is covered without anyone
//! having to remember it. A request that carries a bearer token and no
//! cookie is exempt, because a browser cannot attach a token on its own.

use axum::http::{HeaderMap, Method, header};
use openseat_types::{Error, ErrorCode};

/// Whether a method only reads.
pub fn is_safe(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn refused(why: &str) -> Error {
    Error::new(
        ErrorCode::AuthOriginRefused,
        format!(
            "{why} A request that changes something must come from the Hub's own pages, or \
             carry a token and no cookie."
        ),
    )
}

/// Applies the rule to one request for the Hub host. `own` lists the
/// origins that are the Hub's: the configured one, and the one this
/// request was addressed to.
///
/// * `GET`, `HEAD` and `OPTIONS` pass.
/// * A bearer token without any cookie passes: that is a client of the
///   API, not a browser on someone's page.
/// * Otherwise an `Origin` header must be there and be the Hub's own,
///   with one exception: a request with neither cookie nor `Origin`
///   passes. No browser posts a form without `Origin`, and such a request
///   carries nothing a browser could have added; the CLI's exchange of a
///   password for a token is of this kind.
pub fn check(method: &Method, headers: &HeaderMap, own: &[String]) -> Result<(), Error> {
    if is_safe(method) {
        return Ok(());
    }
    let has_cookie = headers.contains_key(header::COOKIE);
    let has_bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"));
    if has_bearer && !has_cookie {
        return Ok(());
    }
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return if has_cookie {
            Err(refused("The request has a cookie and no `Origin` header."))
        } else {
            Ok(())
        };
    };
    if origins.next().is_some() {
        return Err(refused("The request has more than one `Origin` header."));
    }
    let same = origin
        .to_str()
        .ok()
        .is_some_and(|origin| own.iter().any(|o| o.eq_ignore_ascii_case(origin.trim())));
    if same {
        Ok(())
    } else {
        Err(refused("The request comes from another origin."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUB: &str = "https://hub.example.com";

    fn own() -> Vec<String> {
        vec![HUB.to_owned()]
    }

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
    fn reading_is_never_refused() {
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            let h = headers(&[("cookie", "a=b"), ("origin", "https://evil.example.com")]);
            assert!(check(&method, &h, &own()).is_ok());
        }
    }

    #[test]
    fn a_change_with_a_cookie_must_come_from_the_hub_itself() {
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            let same = headers(&[("cookie", "a=b"), ("origin", HUB)]);
            assert!(check(&method, &same, &own()).is_ok());
            for origin in [
                "https://evil.example.com",
                "http://hub.example.com",
                "https://hub.example.com:8443",
                "https://hub.example.com.evil.net",
                "null",
                "",
            ] {
                let cross = headers(&[("cookie", "a=b"), ("origin", origin)]);
                let err = check(&method, &cross, &own()).unwrap_err();
                assert_eq!(err.code, ErrorCode::AuthOriginRefused, "{origin:?}");
            }
            // A cookie with no origin at all is not trusted either.
            let bare = headers(&[("cookie", "a=b")]);
            assert!(check(&method, &bare, &own()).is_err());
        }
    }

    #[test]
    fn a_token_without_a_cookie_is_exempt_and_with_one_is_not() {
        let token = headers(&[("authorization", "Bearer ost_x")]);
        assert!(check(&Method::POST, &token, &own()).is_ok());
        let token = headers(&[
            ("authorization", "bearer ost_x"),
            ("origin", "https://evil.example.com"),
        ]);
        assert!(check(&Method::POST, &token, &own()).is_ok());
        let both = headers(&[
            ("authorization", "Bearer ost_x"),
            ("cookie", "a=b"),
            ("origin", "https://evil.example.com"),
        ]);
        assert!(check(&Method::POST, &both, &own()).is_err());
        // Another scheme is not a token a browser could not have added.
        let basic = headers(&[
            ("authorization", "Basic dXNlcg=="),
            ("origin", "https://evil.example.com"),
        ]);
        assert!(check(&Method::POST, &basic, &own()).is_err());
    }

    #[test]
    fn a_form_posted_from_another_site_is_refused_even_without_a_cookie() {
        let cross = headers(&[("origin", "https://evil.example.com")]);
        assert!(check(&Method::POST, &cross, &own()).is_err());
        // The CLI's sign-in: no cookie, no origin, nothing a browser adds.
        assert!(check(&Method::POST, &HeaderMap::new(), &own()).is_ok());
    }

    #[test]
    fn the_forms_of_the_hub_pages_are_accepted_only_from_the_hub_itself() {
        // Signing in: no session yet, so no cookie need be there.
        let own_form = headers(&[("origin", HUB)]);
        assert!(check(&Method::POST, &own_form, &own()).is_ok());
        // Signing out, with the session cookie.
        let signed_in = headers(&[("cookie", "__Host-openseat_session=x"), ("origin", HUB)]);
        assert!(check(&Method::POST, &signed_in, &own()).is_ok());
        // The same forms on someone else's page, which a browser posts
        // with that page's origin, or `null` from a sandboxed frame.
        for origin in ["https://sales.apps.example.net", "null"] {
            let forged = headers(&[("origin", origin)]);
            assert!(check(&Method::POST, &forged, &own()).is_err(), "{origin}");
            let forged = headers(&[("cookie", "__Host-openseat_session=x"), ("origin", origin)]);
            assert!(check(&Method::POST, &forged, &own()).is_err(), "{origin}");
        }
    }

    #[test]
    fn two_origin_headers_are_refused_and_case_does_not_matter() {
        let two = headers(&[("cookie", "a=b"), ("origin", HUB), ("origin", HUB)]);
        assert!(check(&Method::POST, &two, &own()).is_err());
        let upper = headers(&[("cookie", "a=b"), ("origin", "HTTPS://HUB.EXAMPLE.COM")]);
        assert!(check(&Method::POST, &upper, &own()).is_ok());
    }
}
