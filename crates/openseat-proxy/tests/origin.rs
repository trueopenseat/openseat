//! The origin rules for space hosts.

use http::header::ORIGIN;
use http::{HeaderMap, HeaderValue, Method};
use openseat_proxy::origin::{canonical, is_allowed, is_checked, own};

fn with_origin(values: &[&'static str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for value in values {
        headers.append(ORIGIN, HeaderValue::from_static(value));
    }
    headers
}

const OWN: &str = "https://sales.apps.example.com";

#[test]
fn the_rule_applies_to_state_changing_methods_and_to_websockets() {
    for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
        assert!(!is_checked(&method, false), "{method}");
        assert!(is_checked(&method, true), "{method} as a WebSocket upgrade");
    }
    for method in [
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::TRACE,
        Method::from_bytes(b"PROPFIND").unwrap(),
    ] {
        assert!(is_checked(&method, false), "{method}");
    }
}

#[test]
fn a_request_without_an_origin_passes() {
    assert!(is_allowed(&HeaderMap::new(), Some(OWN), &[]));
    assert!(is_allowed(&HeaderMap::new(), None, &[]));
}

#[test]
fn the_space_s_own_origin_passes_in_any_spelling_of_it() {
    for origin in [
        "https://sales.apps.example.com",
        "HTTPS://Sales.Apps.Example.Com",
        "https://sales.apps.example.com:443",
        "https://sales.apps.example.com.",
    ] {
        assert!(
            is_allowed(&with_origin(&[origin]), Some(OWN), &[]),
            "{origin}"
        );
    }
}

#[test]
fn every_other_origin_is_refused() {
    for origin in [
        "https://hr.apps.example.com",
        "https://apps.example.com",
        "https://hub.example.com",
        "https://sales.apps.example.com.evil.net",
        "https://evilsales.apps.example.com",
        "http://sales.apps.example.com",
        "https://sales.apps.example.com:8443",
        "https://sales.apps.example.com@evil.net",
        "https://evil.net/https://sales.apps.example.com",
        "https://evil.net#sales.apps.example.com",
        "https://evil.net?sales.apps.example.com",
        "https://sales.apps.example.com:notaport",
        "https://sales.apps.example.com:99999",
        "sales.apps.example.com",
        "//sales.apps.example.com",
        "null",
        "",
        "file://",
        "chrome-extension://abcdef",
        "wss://sales.apps.example.com",
    ] {
        assert!(
            !is_allowed(&with_origin(&[origin]), Some(OWN), &[]),
            "{origin:?}"
        );
    }
}

#[test]
fn two_origin_headers_are_refused_even_if_one_is_the_space_s_own() {
    let headers = with_origin(&[OWN, "https://evil.net"]);
    assert!(!is_allowed(&headers, Some(OWN), &[]));
    let headers = with_origin(&[OWN, OWN]);
    assert!(!is_allowed(&headers, Some(OWN), &[]));
}

#[test]
fn an_origin_that_is_not_text_is_refused() {
    let mut headers = HeaderMap::new();
    headers.insert(
        ORIGIN,
        HeaderValue::from_bytes(b"https://sales.apps.example.com\xff").unwrap(),
    );
    assert!(!is_allowed(&headers, Some(OWN), &[]));
}

#[test]
fn listed_origins_pass_and_nothing_else_does() {
    let listed = vec![
        "https://tools.example.com".to_owned(),
        "http://localhost:3000/".to_owned(),
        "not an origin".to_owned(),
        "null".to_owned(),
    ];
    assert!(is_allowed(
        &with_origin(&["https://tools.example.com"]),
        Some(OWN),
        &listed
    ));
    assert!(is_allowed(
        &with_origin(&["http://localhost:3000"]),
        Some(OWN),
        &listed
    ));
    assert!(!is_allowed(
        &with_origin(&["http://localhost:3001"]),
        Some(OWN),
        &listed
    ));
    assert!(!is_allowed(
        &with_origin(&["https://tools.example.com.evil.net"]),
        Some(OWN),
        &listed
    ));
    // A listed entry that is no origin matches nothing, `null` included.
    assert!(!is_allowed(&with_origin(&["null"]), Some(OWN), &listed));
    assert!(!is_allowed(
        &with_origin(&["not an origin"]),
        Some(OWN),
        &listed
    ));
}

#[test]
fn when_the_space_s_own_origin_is_unknown_only_listed_origins_pass() {
    assert!(!is_allowed(&with_origin(&[OWN]), None, &[]));
    assert!(is_allowed(&with_origin(&[OWN]), None, &[OWN.to_owned()]));
}

#[test]
fn the_own_origin_follows_the_scheme_and_host_the_client_used() {
    assert_eq!(own(true, "sales.apps.example.com").as_deref(), Some(OWN));
    assert_eq!(
        own(true, "Sales.Apps.Example.Com:443").as_deref(),
        Some(OWN)
    );
    assert_eq!(
        own(true, "sales.apps.example.com:8443").as_deref(),
        Some("https://sales.apps.example.com:8443")
    );
    assert_eq!(
        own(false, "sales.apps.example.com:80").as_deref(),
        Some("http://sales.apps.example.com")
    );
    assert_eq!(own(true, "bad host"), None);
}

#[test]
fn origins_are_compared_in_one_form() {
    assert_eq!(
        canonical("HTTP://A.Example:80").as_deref(),
        Some("http://a.example")
    );
    assert_eq!(
        canonical("http://a.example:443").as_deref(),
        Some("http://a.example:443")
    );
    assert_eq!(
        canonical("https://[::1]:8443").as_deref(),
        Some("https://[::1]:8443")
    );
    assert_eq!(canonical("https://[::1]").as_deref(), Some("https://[::1]"));
    assert_eq!(canonical("https://"), None);
    assert_eq!(canonical("https:///"), None);
    assert_eq!(canonical("https://a.example/path"), None);
    assert_eq!(canonical("ftp://a.example"), None);
}
