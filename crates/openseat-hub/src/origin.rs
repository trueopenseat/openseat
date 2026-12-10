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
//!
//! A browser also states, with `Sec-Fetch-Site`, how the page that made a
//! request relates to the address it asks for, and no script can change
//! it. The dashboard is a sibling name of the Hub's: a script there can
//! make the browser send the Hub's cookie with a simple request, so the
//! rule has a second guard (decision DB-22). A request that changes
//! something and carries `Sec-Fetch-Site` with any value but `same-origin`
//! is refused, whatever its `Origin` says. A client that sends no such
//! header, the CLI for one, is judged by `Origin` alone. `none`, a
//! navigation the user typed, matters for `GET` only, which this rule does
//! not look at: no `GET` of the Hub's pages changes anything a user could
//! have refused (`docs/security-review.md`).
//!
//! Two addresses are exempt by design: `POST /api/v1/auth/dashboard-token`
//! (see [`is_dashboard_exchange`]) and `POST /auth/saml/<id>/acs`, where a
//! SAML provider's page posts its response from the provider's own origin
//! (stage 3c, §1.5). What binds that post to a browser is the sign-in's
//! own cookie and the signed response, not the origin.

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

/// Whether `path` is the assertion consumer address of a SAML provider:
/// `/auth/saml/<id>/acs`, with one segment for the id.
pub fn is_saml_acs(path: &str) -> bool {
    path.strip_prefix("/auth/saml/")
        .and_then(|rest| rest.strip_suffix("/acs"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// Whether `path` is the dashboard's exchange of a code for a token. It
/// takes no cookie and gives nothing without the secret that never left the
/// dashboard's page, and the browser of the dashboard sends it with
/// `Sec-Fetch-Site: same-site`, which the rule would refuse.
pub fn is_dashboard_exchange(path: &str) -> bool {
    path == openseat_types::api::auth::DASHBOARD_TOKEN.path
}

/// Applies the rule to one request for the Hub host. `own` lists the
/// origins that are the Hub's: the configured one, and the one this
/// request was addressed to.
///
/// * `GET`, `HEAD` and `OPTIONS` pass.
/// * `POST` to a SAML assertion consumer address ([`is_saml_acs`]) passes.
/// * `POST` to the dashboard's exchange ([`is_dashboard_exchange`]) passes
///   when it carries no cookie (DB-25 (7)).
/// * A bearer token without any cookie passes: that is a client of the
///   API, not a browser on someone's page.
/// * A `Sec-Fetch-Site` header, if there is one, must say `same-origin`.
/// * Otherwise an `Origin` header must be there and be the Hub's own,
///   with one exception: a request with neither cookie nor `Origin`
///   passes. No browser posts a form without `Origin`, and such a request
///   carries nothing a browser could have added; the CLI's exchange of a
///   password for a token is of this kind.
pub fn check(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    own: &[String],
) -> Result<(), Error> {
    if is_safe(method)
        || (*method == Method::POST
            && (is_saml_acs(path)
                || (is_dashboard_exchange(path) && !headers.contains_key(header::COOKIE))))
    {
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
    let mut sites = headers.get_all("sec-fetch-site").iter();
    if let Some(site) = sites.next() {
        let same_origin = sites.next().is_none()
            && site
                .to_str()
                .is_ok_and(|site| site.trim().eq_ignore_ascii_case("same-origin"));
        if !same_origin {
            return Err(refused(
                "The browser says with `Sec-Fetch-Site` that the request is not from the Hub's \
                 own origin.",
            ));
        }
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
    /// A path of the Hub host that is not exempt.
    const PATH: &str = "/auth/signin";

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
            assert!(check(&method, PATH, &h, &own()).is_ok());
        }
    }

    #[test]
    fn a_change_with_a_cookie_must_come_from_the_hub_itself() {
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            let same = headers(&[("cookie", "a=b"), ("origin", HUB)]);
            assert!(check(&method, PATH, &same, &own()).is_ok());
            for origin in [
                "https://evil.example.com",
                "http://hub.example.com",
                "https://hub.example.com:8443",
                "https://hub.example.com.evil.net",
                "null",
                "",
            ] {
                let cross = headers(&[("cookie", "a=b"), ("origin", origin)]);
                let err = check(&method, PATH, &cross, &own()).unwrap_err();
                assert_eq!(err.code, ErrorCode::AuthOriginRefused, "{origin:?}");
            }
            // A cookie with no origin at all is not trusted either.
            let bare = headers(&[("cookie", "a=b")]);
            assert!(check(&method, PATH, &bare, &own()).is_err());
        }
    }

    #[test]
    fn a_token_without_a_cookie_is_exempt_and_with_one_is_not() {
        let token = headers(&[("authorization", "Bearer ost_x")]);
        assert!(check(&Method::POST, PATH, &token, &own()).is_ok());
        let token = headers(&[
            ("authorization", "bearer ost_x"),
            ("origin", "https://evil.example.com"),
        ]);
        assert!(check(&Method::POST, PATH, &token, &own()).is_ok());
        let both = headers(&[
            ("authorization", "Bearer ost_x"),
            ("cookie", "a=b"),
            ("origin", "https://evil.example.com"),
        ]);
        assert!(check(&Method::POST, PATH, &both, &own()).is_err());
        // Another scheme is not a token a browser could not have added.
        let basic = headers(&[
            ("authorization", "Basic dXNlcg=="),
            ("origin", "https://evil.example.com"),
        ]);
        assert!(check(&Method::POST, PATH, &basic, &own()).is_err());
    }

    #[test]
    fn a_form_posted_from_another_site_is_refused_even_without_a_cookie() {
        let cross = headers(&[("origin", "https://evil.example.com")]);
        assert!(check(&Method::POST, PATH, &cross, &own()).is_err());
        // The CLI's sign-in: no cookie, no origin, nothing a browser adds.
        assert!(check(&Method::POST, PATH, &HeaderMap::new(), &own()).is_ok());
    }

    #[test]
    fn the_forms_of_the_hub_pages_are_accepted_only_from_the_hub_itself() {
        // Signing in: no session yet, so no cookie need be there.
        let own_form = headers(&[("origin", HUB)]);
        assert!(check(&Method::POST, PATH, &own_form, &own()).is_ok());
        // Signing out, with the session cookie.
        let signed_in = headers(&[("cookie", "__Host-openseat_session=x"), ("origin", HUB)]);
        assert!(check(&Method::POST, PATH, &signed_in, &own()).is_ok());
        // The same forms on someone else's page, which a browser posts
        // with that page's origin, or `null` from a sandboxed frame.
        for origin in ["https://sales.apps.example.net", "null"] {
            let forged = headers(&[("origin", origin)]);
            assert!(
                check(&Method::POST, PATH, &forged, &own()).is_err(),
                "{origin}"
            );
            let forged = headers(&[("cookie", "__Host-openseat_session=x"), ("origin", origin)]);
            assert!(
                check(&Method::POST, PATH, &forged, &own()).is_err(),
                "{origin}"
            );
        }
    }

    #[test]
    fn a_change_that_says_it_is_not_from_the_hub_is_refused_whatever_its_origin_says() {
        for site in ["same-site", "cross-site", "none", "", "Same-Site", "x"] {
            for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
                let with_cookie =
                    headers(&[("cookie", "a=b"), ("origin", HUB), ("sec-fetch-site", site)]);
                let err = check(&method, PATH, &with_cookie, &own()).unwrap_err();
                assert_eq!(err.code, ErrorCode::AuthOriginRefused, "{method} {site:?}");
                // Also where there is no cookie: a form of the sign-in page.
                let no_cookie = headers(&[("origin", HUB), ("sec-fetch-site", site)]);
                assert!(
                    check(&method, PATH, &no_cookie, &own()).is_err(),
                    "{site:?}"
                );
            }
        }
        // `same-origin` passes, and then `Origin` still has to be the Hub's.
        let same = headers(&[
            ("cookie", "a=b"),
            ("origin", HUB),
            ("sec-fetch-site", "same-origin"),
        ]);
        assert!(check(&Method::POST, PATH, &same, &own()).is_ok());
        let upper = headers(&[("origin", HUB), ("sec-fetch-site", "Same-Origin")]);
        assert!(check(&Method::POST, PATH, &upper, &own()).is_ok());
        let foreign = headers(&[
            ("cookie", "a=b"),
            ("origin", "https://dashboard.example.com"),
            ("sec-fetch-site", "same-origin"),
        ]);
        assert!(check(&Method::POST, PATH, &foreign, &own()).is_err());
        // Two of them are not trusted.
        let two = headers(&[
            ("cookie", "a=b"),
            ("origin", HUB),
            ("sec-fetch-site", "same-origin"),
            ("sec-fetch-site", "same-origin"),
        ]);
        assert!(check(&Method::POST, PATH, &two, &own()).is_err());
        // Without the header, `Origin` alone judges (a client that is no
        // browser).
        let plain = headers(&[("cookie", "a=b"), ("origin", HUB)]);
        assert!(check(&Method::POST, PATH, &plain, &own()).is_ok());
    }

    #[test]
    fn the_exemptions_stay_exempt_from_the_second_guard() {
        // The dashboard's calls: a token, no cookie, from a sibling name.
        let call = headers(&[
            ("authorization", "Bearer ost_x"),
            ("origin", "https://dashboard.example.com"),
            ("sec-fetch-site", "same-site"),
        ]);
        assert!(check(&Method::POST, "/api/v1/spaces", &call, &own()).is_ok());
        // A provider's page posts to a SAML address from another site.
        let provider = headers(&[
            ("cookie", "__Host-openseat_saml_x=y"),
            ("origin", "https://idp.example.test"),
            ("sec-fetch-site", "cross-site"),
        ]);
        assert!(check(&Method::POST, "/auth/saml/corp/acs", &provider, &own()).is_ok());
        // Reading is never judged.
        let typed = headers(&[("cookie", "a=b"), ("sec-fetch-site", "none")]);
        assert!(check(&Method::GET, PATH, &typed, &own()).is_ok());
    }

    #[test]
    fn two_origin_headers_are_refused_and_case_does_not_matter() {
        let two = headers(&[("cookie", "a=b"), ("origin", HUB), ("origin", HUB)]);
        assert!(check(&Method::POST, PATH, &two, &own()).is_err());
        let upper = headers(&[("cookie", "a=b"), ("origin", "HTTPS://HUB.EXAMPLE.COM")]);
        assert!(check(&Method::POST, PATH, &upper, &own()).is_ok());
    }

    #[test]
    fn only_a_post_to_a_saml_assertion_consumer_address_is_exempt() {
        let provider = headers(&[
            ("cookie", "__Host-openseat_saml_x=y"),
            ("origin", "https://idp.example.test"),
        ]);
        for path in ["/auth/saml/corp/acs", "/auth/saml/c%2Fx/acs"] {
            assert!(
                check(&Method::POST, path, &provider, &own()).is_ok(),
                "{path}"
            );
            // Only `POST`.
            for method in [Method::PUT, Method::PATCH, Method::DELETE] {
                assert!(
                    check(&method, path, &provider, &own()).is_err(),
                    "{method} {path}"
                );
            }
        }
        // Every other state-changing address of the Hub host, and what
        // only looks like the exempt one.
        let others = [
            crate::web::SIGNIN_PATH,
            crate::web::SIGNOUT_PATH,
            crate::web::CHANGE_PATH,
            crate::web::DEVICE_PATH,
            "/auth/signin/corp",
            "/auth/callback/corp",
            "/auth/integrations/gh/connect",
            "/auth/integrations/gh/confirm",
            "/auth/integrations/gh/decline",
            "/auth/integrations/gh/disconnect",
            "/auth/account/mail/off",
            crate::web::connect_tokens::CREATE_ROUTE,
            "/auth/account/connect-tokens/1/revoke",
            crate::web::consent::CONSENT_ROUTE,
            "/auth/grants/1/withdraw",
            "/auth/spaces/1",
            "/api/v1/auth/token",
            "/api/v1/spaces",
            "/auth/saml/corp/metadata",
            "/auth/saml/corp/acs/",
            "/auth/saml/corp/acs/x",
            "/auth/saml//acs",
            "/auth/saml/a/b/acs",
            "/auth/saml/acs",
            "/x/auth/saml/corp/acs",
            "/auth/saml/corp/acsx",
        ];
        for path in others {
            assert!(!is_saml_acs(path), "{path}");
            let err = check(&Method::POST, path, &provider, &own()).unwrap_err();
            assert_eq!(err.code, ErrorCode::AuthOriginRefused, "{path}");
        }
    }

    #[test]
    fn only_the_exchange_of_the_dashboard_is_exempt() {
        let exchange = "/api/v1/auth/dashboard-token";
        assert!(is_dashboard_exchange(exchange));
        assert!(!is_dashboard_exchange("/api/v1/auth/dashboard-token/renew"));
        assert!(!is_dashboard_exchange("/api/v1/auth/token"));
        let page = headers(&[
            ("origin", "https://dashboard.example.com"),
            ("sec-fetch-site", "same-site"),
        ]);
        assert!(check(&Method::POST, exchange, &page, &own()).is_ok());
        assert!(
            check(
                &Method::POST,
                "/api/v1/auth/dashboard-token/renew",
                &page,
                &own()
            )
            .is_err()
        );
    }
}
