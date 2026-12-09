//! C9: every answer of the Hub's host is marked, so that a browser will
//! not run it as a page, guess its type, frame it or keep it. The test
//! goes over every route of the host, as one who is signed in and as one
//! who is not, and over the answers that are deliberately marked less
//! than the rest, and says why.

mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use common::Reply;
use openseat_types::api::{Method, ROUTES};
use plain_hub::PlainHub;

/// The marks of an answer of the Hub's host, by header, with what each
/// must hold. (`Strict-Transport-Security` is also set, over HTTPS only:
/// these Hubs speak plain HTTP.)
fn missing_marks(reply: &Reply) -> Vec<&'static str> {
    let mut missing = Vec::new();
    let mut want = |name: &'static str, ok: bool| {
        if !ok {
            missing.push(name);
        }
    };
    let has = |name: &str, value: &str| reply.header(name) == Some(value);
    want(
        "x-content-type-options",
        has("x-content-type-options", "nosniff"),
    );
    want("x-frame-options", has("x-frame-options", "DENY"));
    want("referrer-policy", reply.header("referrer-policy").is_some());
    want("cache-control", has("cache-control", "no-store"));
    want(
        "content-security-policy",
        reply.header("content-security-policy").is_some_and(|p| {
            p.contains("default-src 'none'") && p.contains("frame-ancestors 'none'")
        }),
    );
    want(
        "cross-origin-resource-policy",
        has("cross-origin-resource-policy", "same-origin"),
    );
    want(
        "cross-origin-opener-policy",
        has("cross-origin-opener-policy", "same-origin"),
    );
    missing
}

/// A route's path with something in each variable segment.
fn concrete(template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let end = rest[start..].find('}').unwrap() + start;
        let name = &rest[start + 1..end];
        out.push_str(match name {
            "number" => "1",
            "id" if template.starts_with("/api/") => "0193a5b0-0000-7000-8000-000000000001",
            _ => "nothing-here",
        });
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The routes the Hub mounts that `ROUTES` of the types crate does not
/// list. They are counted with it below, so that none is left out here.
fn more_api_routes() -> Vec<&'static openseat_types::api::Route> {
    use openseat_types::api::{hub_socket, sources};
    vec![
        &sources::UNFOLLOW,
        &hub_socket::LIST_ATTACHMENTS,
        &hub_socket::ATTACH,
        &hub_socket::DETACH,
        &hub_socket::APPROVE,
        &hub_socket::MY_GRANTS,
        &hub_socket::WITHDRAW_GRANT,
    ]
}

/// The routes of the pages of the Hub host, as `web::routes` mounts them.
const WEB_ROUTES: &[&str] = &[
    "/",
    openseat_hub::web::SIGNIN_PATH,
    openseat_hub::web::CHANGE_PATH,
    openseat_hub::web::SIGNOUT_PATH,
    openseat_auth::session::AUTHORIZE_PATH,
    openseat_hub::web::PROVIDER_SIGNIN_ROUTE,
    openseat_hub::web::PROVIDER_CALLBACK_ROUTE,
    openseat_hub::web::saml::ACS_ROUTE,
    openseat_hub::web::saml::METADATA_ROUTE,
    openseat_hub::web::DEVICE_PATH,
    openseat_hub::web::STYLE_PATH,
    openseat_hub::web::account::ACCOUNT_ROUTE,
    openseat_hub::web::account::CONNECT_ROUTE,
    openseat_hub::web::account::CALLBACK_ROUTE,
    openseat_hub::web::account::CONFIRM_ROUTE,
    openseat_hub::web::account::DECLINE_ROUTE,
    openseat_hub::web::account::DISCONNECT_ROUTE,
    openseat_hub::web::account::MAIL_ROUTE,
    openseat_hub::web::connect_tokens::NEW_ROUTE,
    openseat_hub::web::connect_tokens::CREATE_ROUTE,
    openseat_hub::web::connect_tokens::REVOKE_ROUTE,
    openseat_hub::web::consent::CONNECT_ROUTE,
    openseat_hub::web::consent::CONSENT_ROUTE,
    openseat_hub::web::consent::WITHDRAW_ROUTE,
    openseat_hub::web::space::PAGE_ROUTE,
    openseat_hub::web::space::BELOW_ROUTE,
];

/// What the Posit Connect extension answers under, beside the Hub's own
/// routes: its prefixes, with and without more path.
const EXTENSION_PATHS: &[&str] = &[
    "/__api__",
    "/__api__/",
    "/__api__/server_settings",
    "/__api__/v1/user",
    "/__api__/v1/content",
    "/__api__/v1/content/nothing-here/deploy",
    "/__api__/no/such/thing",
    "/content/nothing-here",
    "/content/nothing-here/deeper",
];

/// Something the Hub's host has no route for, in and outside the API.
const UNROUTED: &[&str] = &["/nothing-here", "/api/v1/nothing-here", "/api", "/auth"];

const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE"];

struct Who<'a> {
    name: &'static str,
    /// Credentials sent with the request: a token, a session cookie and
    /// the Hub's own origin, as the Hub's own page would send.
    admin: Option<(&'a str, &'a str, String)>,
}

fn send(hub: &PlainHub, who: &Who<'_>, method: &str, path: &str) -> Reply {
    let json = path.starts_with("/api/") || path.starts_with("/__api__");
    let mut headers: Vec<(&str, String)> = Vec::new();
    if let Some((token, cookie, origin)) = &who.admin {
        headers.push(("Authorization", format!("Bearer {token}")));
        headers.push(("Cookie", (*cookie).to_owned()));
        headers.push(("Origin", origin.clone()));
    }
    let body: Option<&[u8]> = match method {
        "GET" | "DELETE" => None,
        _ if json => Some(b"{}"),
        _ => Some(b"x=y"),
    };
    if body.is_some() {
        headers.push((
            "Content-Type",
            if json {
                "application/json"
            } else {
                "application/x-www-form-urlencoded"
            }
            .to_owned(),
        ));
    }
    headers.push(("If-Match", "1".to_owned()));
    let borrowed: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
    common::http(hub.port, method, &hub.host(), path, &borrowed, body)
}

/// The requests that go over every route: method and path.
fn every_request() -> Vec<(String, String)> {
    let mut requests = Vec::new();
    let api: Vec<_> = ROUTES.iter().chain(more_api_routes()).collect();
    for route in &api {
        requests.push((route.method.as_str().to_owned(), concrete(route.path)));
    }
    let api_routes = requests.len();
    for path in WEB_ROUTES.iter().chain(EXTENSION_PATHS).chain(UNROUTED) {
        for method in METHODS {
            requests.push(((*method).to_owned(), concrete(path)));
        }
    }
    // The API's routes also with a method they do not take.
    for route in &api {
        for method in ["PUT", "DELETE", "PATCH"] {
            if route.method.as_str() != method {
                requests.push((method.to_owned(), concrete(route.path)));
            }
        }
    }
    assert!(requests.len() > api_routes);
    requests
}

#[test]
fn the_tables_of_this_test_hold_every_route_the_hub_mounts() {
    // A route added to the Hub and not to the tables above would be
    // missed here. The API's routes are counted in the source that mounts
    // them, and so are the pages'.
    let pages = include_str!("../src/web/mod.rs");
    assert_eq!(
        pages.matches("\n        .route(").count() + pages.matches("\n            .route(").count(),
        WEB_ROUTES.len(),
        "a route of src/web/mod.rs is missing from WEB_ROUTES, or the other way round"
    );
    let api = include_str!("../src/api/mod.rs");
    assert_eq!(
        api.matches("\n        .mount(").count() + api.matches("\n        .route(").count(),
        ROUTES.len() + more_api_routes().len(),
        "a route of src/api/mod.rs is missing from ROUTES and from `more_api_routes`"
    );
    assert!(ROUTES.iter().any(|r| r.method == Method::Get));
}

#[test]
fn every_answer_of_a_route_of_the_hub_host_is_marked() {
    let hub = PlainHub::start("[extensions.connect]\nenabled = true\n");
    let admin_cookie = hub.cookie_of("admin");
    let people = [
        Who {
            name: "signed out",
            admin: None,
        },
        Who {
            name: "signed in",
            admin: Some((&hub.admin, &admin_cookie, hub.origin())),
        },
    ];
    let requests = every_request();
    let mut unmarked = Vec::new();
    let mut checked = 0;
    let mut statuses = std::collections::BTreeMap::<u16, usize>::new();
    for who in &people {
        for (method, path) in &requests {
            let reply = send(&hub, who, method, path);
            checked += 1;
            *statuses.entry(reply.status).or_default() += 1;
            let missing = missing_marks(&reply);
            if !missing.is_empty() {
                unmarked.push(format!(
                    "{} {method} {path}: {} {missing:?}",
                    who.name, reply.status
                ));
            }
        }
    }
    eprintln!("MARKING checked {checked} answers; statuses {statuses:?}");
    assert!(checked > 700, "{checked}");
    assert!(
        unmarked.is_empty(),
        "answers that are not marked:\n{}",
        unmarked.join("\n")
    );
    // The answers were not all one refusal: pages, errors and data.
    assert!(statuses.len() >= 6, "{statuses:?}");
}

/// What an answer that is marked less is marked with, and why it is not
/// marked like the rest.
struct Exception {
    what: &'static str,
    /// The marks it lacks.
    lacks: &'static [&'static str],
    why: &'static str,
}

#[test]
fn the_answers_that_are_not_marked_like_the_rest_are_these_and_here_is_why() {
    let hub = PlainHub::start("");
    let nobody = Who {
        name: "signed out",
        admin: None,
    };
    let mut seen = Vec::new();

    // Health: answered on any host before the Hub routes by host (C28,
    // C49). A fixed text, no sign-in, no database.
    for path in [
        openseat_hub::listener::LIVE_PATH,
        openseat_hub::listener::READY_PATH,
    ] {
        let reply = send(&hub, &nobody, "GET", path);
        assert_eq!(reply.status, 200, "{path}");
        assert_eq!(
            reply.header("content-type"),
            Some("text/plain; charset=utf-8")
        );
        // What it does carry: the type is not guessed and nothing is kept.
        assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(reply.header("cache-control"), Some("no-store"));
        seen.push((format!("GET {path}"), missing_marks(&reply)));
    }
    let reply = send(&hub, &nobody, "POST", openseat_hub::listener::LIVE_PATH);
    assert_eq!(reply.status, 405);
    seen.push(("POST /.openseat-hub/live".to_owned(), missing_marks(&reply)));

    // `421`: a request for a host this server does not serve.
    let reply = common::http(hub.port, "GET", "elsewhere.example", "/", &[], None);
    assert_eq!(reply.status, 421, "{}", reply.text());
    assert_eq!(reply.json()["code"], "request.invalid");
    seen.push(("421 for another host".to_owned(), missing_marks(&reply)));

    let table = [
        Exception {
            what: "GET /.openseat-hub/live",
            lacks: &[
                "x-frame-options",
                "referrer-policy",
                "content-security-policy",
                "cross-origin-resource-policy",
                "cross-origin-opener-policy",
            ],
            why: "a plain-text word for a load balancer, on any host, with no page in it; it \
                  has the type and cache marks, and a frame shows only the word",
        },
        Exception {
            what: "GET /.openseat-hub/ready",
            lacks: &[
                "x-frame-options",
                "referrer-policy",
                "content-security-policy",
                "cross-origin-resource-policy",
                "cross-origin-opener-policy",
            ],
            why: "as the live address",
        },
        Exception {
            what: "POST /.openseat-hub/live",
            lacks: &[
                "x-frame-options",
                "referrer-policy",
                "content-security-policy",
                "cross-origin-resource-policy",
                "cross-origin-opener-policy",
            ],
            why: "the `405` of the same health answer",
        },
        Exception {
            what: "421 for another host",
            lacks: &[
                "x-content-type-options",
                "x-frame-options",
                "referrer-policy",
                "cache-control",
                "content-security-policy",
                "cross-origin-resource-policy",
                "cross-origin-opener-policy",
            ],
            why: "given before the Hub knows whose request it is: a JSON error with no page and \
                  no bytes of anyone's, for a host that is not this Hub's",
        },
    ];
    for (what, lacks) in &seen {
        let exception = table
            .iter()
            .find(|e| e.what == what)
            .unwrap_or_else(|| panic!("`{what}` lacks {lacks:?} and has no reason"));
        assert_eq!(&exception.lacks, lacks, "{what}: {}", exception.why);
        eprintln!(
            "MARKING exception `{what}` lacks {lacks:?}: {}",
            exception.why
        );
    }
    assert_eq!(seen.len(), table.len());
}

#[test]
fn in_the_same_origin_mode_the_paths_of_spaces_are_the_spaces_to_mark() {
    let hub = PlainHub::start_in(
        "mode = \"same-origin\"\nallow_insecure_same_origin = true\n",
        "",
    );
    let nobody = Who {
        name: "signed out",
        admin: None,
    };
    // The Hub's own pages and API are marked in this mode as in the other.
    for path in ["/", "/auth/signin", "/api/v1/meta", "/auth/style.css"] {
        let reply = send(&hub, &nobody, "GET", path);
        assert_eq!(missing_marks(&reply), Vec::<&str>::new(), "{path}");
    }
    // `/s/<space>/` is answered by the proxy of the spaces, whose answers
    // are the application's own. The Hub does not mark an application's
    // answers: a space's page has to run. That is the point of the mode,
    // and the reason it is for a development machine only.
    let reply = send(&hub, &nobody, "GET", "/s/nothing-here/");
    assert_eq!(reply.status, 404, "{}", reply.text());
    let lacks = missing_marks(&reply);
    eprintln!("MARKING exception `GET /s/<space>/` lacks {lacks:?}");
    assert!(lacks.contains(&"content-security-policy"), "{lacks:?}");
    assert!(lacks.contains(&"x-frame-options"), "{lacks:?}");
}
