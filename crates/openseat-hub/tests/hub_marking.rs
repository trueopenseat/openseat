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

/// The routes of the pages of the Hub host, as `web::routes` mounts them.
const WEB_ROUTES: &[&str] = &[
    "/",
    openseat_hub::web::SIGNIN_PATH,
    openseat_hub::web::CHANGE_PATH,
    openseat_hub::web::SIGNOUT_PATH,
    openseat_auth::session::AUTHORIZE_PATH,
    openseat_hub::web::dashboard::DASHBOARD_PATH,
    openseat_hub::web::dashboard::FRESH_PATH,
    openseat_hub::web::review::REVIEW_ROUTE,
    openseat_hub::web::review::PROVE_ROUTE,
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
    openseat_hub::web::password::PASSWORD_ROUTE,
    openseat_hub::web::password::SIGN_OUT_OTHERS_ROUTE,
    openseat_hub::web::sessions::SESSIONS_ROUTE,
    openseat_hub::web::sessions::END_ROUTE,
    openseat_hub::web::sessions::END_OTHERS_ROUTE,
    openseat_hub::web::tokens::TOKENS_ROUTE,
    openseat_hub::web::tokens::REVOKE_ROUTE,
    openseat_hub::web::tokens::SIGN_IN_AGAIN_ROUTE,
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
    let api: Vec<_> = ROUTES.iter().collect();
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

/// How many routes a router source adds, counted as the lines that start
/// a `.route(` or a `.mount(` call, at any indent. The source must hold
/// nothing the count would miss: every `.route(` and `.mount(` of the text
/// is at the start of such a line (but for the one of the `Mount` trait),
/// and there is no `.nest(`, no `.route_service(`, no `.nest_service(` and
/// no `.merge(` other than the one that joins the pages to the API.
fn mounted_in(source: &str, name: &str) -> usize {
    let mut counted = 0;
    let mut other = 0;
    for line in source.lines() {
        let line = line.trim_start();
        let starts = line.starts_with(".route(") || line.starts_with(".mount(");
        let calls = line.matches(".route(").count() + line.matches(".mount(").count();
        if starts {
            counted += 1;
            assert_eq!(calls, 1, "{name}: two routes on a line: {line}");
        } else if line.starts_with("self.route(route.path") {
            // The body of `Mount::mount`, which is the call counted at its
            // users.
        } else if calls > 0 && !line.starts_with("//") {
            other += 1;
            eprintln!("{name}: a route the count does not see: {line}");
        }
    }
    assert_eq!(
        other, 0,
        "{name}: a route is mounted in a way the count does not see"
    );
    for call in [
        ".nest(",
        ".nest_service(",
        ".route_service(",
        ".fallback_service(",
    ] {
        assert!(
            !source.contains(call),
            "{name}: `{call}` is not counted by this test"
        );
    }
    for line in source.lines().filter(|l| l.contains(".merge(")) {
        assert_eq!(
            line.trim(),
            ".merge(crate::web::routes())",
            "{name}: a `.merge(` this test does not count"
        );
    }
    counted
}

#[test]
fn the_tables_of_this_test_hold_every_route_the_hub_mounts() {
    // A route added to the Hub and not to the tables above would be
    // missed here. The API's routes are counted in the source that mounts
    // them, and so are the pages'.
    let pages = include_str!("../src/web/mod.rs");
    assert_eq!(
        mounted_in(pages, "src/web/mod.rs"),
        WEB_ROUTES.len(),
        "a route of src/web/mod.rs is missing from WEB_ROUTES, or the other way round"
    );
    // The API's source joins the pages' router, which is counted above.
    let api = include_str!("../src/api/mod.rs");
    assert_eq!(
        api.lines()
            .filter(|l| l.trim() == ".merge(crate::web::routes())")
            .count(),
        1
    );
    assert_eq!(
        mounted_in(api, "src/api/mod.rs"),
        ROUTES.len(),
        "a route of src/api/mod.rs is missing from ROUTES, or the other way round"
    );
    assert!(ROUTES.iter().any(|r| r.method == Method::Get));

    // The counter itself sees what it must refuse.
    let refused =
        |source: &'static str| std::panic::catch_unwind(|| mounted_in(source, "probe")).is_err();
    assert!(refused("x\n  .nest(\"/a\", b)\n"));
    assert!(refused("x.merge(other())\n"));
    assert!(refused("let r = base.route(\"/a\", get(h));\n"));
    assert_eq!(
        mounted_in("x\n    .route(\"/a\", get(h))\n  .mount(&A, h)\n", "probe"),
        2
    );
}

#[test]
fn every_answer_of_a_route_of_the_hub_host_is_marked() {
    every_route_is_marked("[extensions.connect]\nenabled = true\n");
}

/// The same with the dashboard on: its cross-origin answers and its second
/// guard must not unmark an answer, and the dashboard's own host marks its
/// answers too.
#[test]
fn every_answer_is_marked_with_the_dashboard_on_and_so_are_the_dashboards_own() {
    let on = "[extensions.connect]\nenabled = true\n\
              [dashboard]\nenabled = true\nhost = \"dash.test\"\n";
    every_route_is_marked(on);
    let hub = PlainHub::start(on);
    let host = format!("dash.test:{}", hub.port);
    let mut paths = vec![
        "/".to_owned(),
        "/csp-report".to_owned(),
        "/nothing-here".to_owned(),
    ];
    let page = common::http(hub.port, "GET", &host, "/", &[], None);
    paths.extend(
        page.text()
            .split('"')
            .filter(|p| p.starts_with("/assets/"))
            .map(str::to_owned),
    );
    // The page names two style sheets, the tokens and its own, and one script.
    assert_eq!(paths.len(), 6, "{paths:?}");
    for path in &paths {
        for method in METHODS {
            let body: Option<&[u8]> = if matches!(*method, "GET" | "DELETE") {
                None
            } else {
                Some(b"{}")
            };
            let reply = common::http(hub.port, method, &host, path, &[], body);
            let has = |name: &str| reply.header(name).is_some();
            assert!(
                has("x-content-type-options")
                    && has("content-security-policy")
                    && has("referrer-policy")
                    && has("cross-origin-resource-policy")
                    && has("cache-control"),
                "{method} {path}: {} {:?}",
                reply.status,
                reply.headers
            );
        }
    }
}

fn every_route_is_marked(extra: &str) {
    let hub = PlainHub::start(extra);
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

/// A `tar.gz` of regular files.
fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// A request of the API as the administrator, with a body and headers.
fn as_admin(
    hub: &PlainHub,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    content_type: &str,
) -> Reply {
    let bearer = format!("Bearer {}", hub.admin);
    let headers = [
        ("Authorization", bearer.as_str()),
        ("Content-Type", content_type),
    ];
    common::http(hub.port, method, &hub.host(), path, &headers, body)
}

/// Makes the space `site` of the `static` type with a real bundle and a
/// real deployment, and waits until the deployment has ended. Returns the
/// deployment's id.
fn deployed_site(hub: &PlainHub) -> String {
    hub.recover();
    let made = as_admin(
        hub,
        "POST",
        "/api/v1/spaces",
        Some(br#"{"name":"site"}"#),
        "application/json",
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let bundle = archive(&[
        (
            "openseat.toml",
            "schema_version = 1\n[space]\nname = \"site\"\ntype = \"static\"\n\
             [runtime]\ndirectory = \"public\"\nindex = \"home.html\"\n",
        ),
        ("public/home.html", "<p>BUNDLE-PAGE</p>\n"),
        ("public/notes.txt", "BUNDLE-NOTES\n"),
    ]);
    let uploaded = as_admin(
        hub,
        "POST",
        "/api/v1/spaces/site/bundles",
        Some(&bundle),
        "application/gzip",
    );
    assert!(
        matches!(uploaded.status, 200 | 201),
        "{}: {}",
        uploaded.status,
        uploaded.text()
    );
    let bundle_id = uploaded.json()["id"].as_str().unwrap().to_owned();
    let body = serde_json::json!({ "bundle_id": bundle_id }).to_string();
    let started = as_admin(
        hub,
        "POST",
        "/api/v1/spaces/site/deployments",
        Some(body.as_bytes()),
        "application/json",
    );
    assert_eq!(started.status, 202, "{}", started.text());
    let id = started.json()["id"].as_str().unwrap().to_owned();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let shown = as_admin(
            hub,
            "GET",
            &format!("/api/v1/deployments/{id}"),
            None,
            "application/json",
        )
        .json();
        match shown["state"].as_str().unwrap_or_default() {
            "succeeded" => return id,
            "failed" | "cancelled" => panic!("the deployment did not succeed: {shown}"),
            _ => {}
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the deployment did not end: {shown}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The answers that carry what a publisher wrote are marked too, and where
/// a handler sets a header itself, its own wins. The answers here are real:
/// a space with a bundle and a finished deployment, so each is a `200`.
#[test]
fn the_answers_with_a_publishers_bytes_are_marked_when_they_are_real() {
    let hub = PlainHub::start("");
    let id = deployed_site(&hub);

    // The deployment's log: a stream the handler marks itself (its type,
    // and no caching), and the Hub adds the rest.
    let log = as_admin(
        &hub,
        "GET",
        &format!("/api/v1/deployments/{id}/log"),
        None,
        "application/json",
    );
    assert_eq!(log.status, 200, "{}", log.text());
    assert!(log.text().contains("id:"), "{}", log.text());
    eprintln!("MARKING real deployment log: {:?}", log.headers);
    assert_eq!(
        log.header("content-type"),
        Some(openseat_types::api::EVENT_STREAM)
    );
    // The handler's own `no-store` and its proxy hint stay as it set them.
    assert_eq!(log.header("cache-control"), Some("no-store"));
    assert_eq!(log.header("x-accel-buffering"), Some("no"));
    assert_eq!(missing_marks(&log), Vec::<&str>::new(), "{:?}", log.headers);

    // The space's own log and its events (empty or not, they are answers
    // of the same kind), and the deployment and the space as records.
    for path in [
        "/api/v1/spaces/site/logs".to_owned(),
        "/api/v1/spaces/site/events".to_owned(),
        "/api/v1/spaces/site/outputs".to_owned(),
        format!("/api/v1/deployments/{id}"),
        "/api/v1/spaces/site".to_owned(),
        "/api/v1/spaces".to_owned(),
    ] {
        let answer = as_admin(&hub, "GET", &path, None, "application/json");
        assert_eq!(answer.status, 200, "{path}: {}", answer.text());
        assert_eq!(
            missing_marks(&answer),
            Vec::<&str>::new(),
            "{path}: {:?}",
            answer.headers
        );
    }

    // A file of the bundle, as the space's address serves it. It is the
    // space's answer, not the Hub's page: it has the marks of an output
    // (`nosniff`, kept only by the viewer) and its own type.
    let bearer = format!("Bearer {}", hub.admin);
    let space_host = format!("site.{}", hub.app.config.content.domain.clone().unwrap());
    for (path, text, kind) in [
        ("/", "BUNDLE-PAGE", "text/html"),
        ("/notes.txt", "BUNDLE-NOTES", "text/plain"),
    ] {
        let file = common::http(
            hub.port,
            "GET",
            &space_host,
            path,
            &[("Authorization", bearer.as_str())],
            None,
        );
        assert_eq!(file.status, 200, "{path}: {}", file.text());
        assert!(file.text().contains(text), "{path}: {}", file.text());
        eprintln!("MARKING real bundle file {path}: {:?}", file.headers);
        assert!(
            file.header("content-type")
                .is_some_and(|t| t.starts_with(kind)),
            "{path}: {:?}",
            file.headers
        );
        assert_eq!(file.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(file.header("cache-control"), Some("private, no-cache"));
    }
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
        openseat_hub::listener::SERVING_PATH,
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
    let reply = common::http(hub.port, "GET", "other.invalid", "/", &[], None);
    assert_eq!(reply.status, 421, "{}", reply.text());
    assert_eq!(reply.json()["code"], "request.invalid");
    // What it does carry: the type is not guessed and nothing is kept.
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(reply.header("cache-control"), Some("no-store"));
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
            what: "GET /.openseat-hub/serving",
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
                "x-frame-options",
                "referrer-policy",
                "content-security-policy",
                "cross-origin-resource-policy",
                "cross-origin-opener-policy",
            ],
            why: "given before the Hub knows whose request it is: a JSON error with no page and \
                  no bytes of anyone's, for a host that is not this Hub's; it has the type and \
                  cache marks, like the health answers",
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
    // The exact set: what it lacks, and what it carries and with which
    // value. The marks are those of the proxy's own error answer.
    let lacks = missing_marks(&reply);
    eprintln!("MARKING exception `GET /s/<space>/` lacks {lacks:?}");
    assert_eq!(
        lacks,
        [
            "x-frame-options",
            "content-security-policy",
            "cross-origin-resource-policy",
            "cross-origin-opener-policy"
        ]
    );
    for lacked in lacks {
        assert_eq!(reply.header(lacked), None, "{lacked}");
    }
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(reply.header("referrer-policy"), Some("no-referrer"));
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    let names: std::collections::BTreeSet<&str> =
        reply.headers.iter().map(|(n, _)| n.as_str()).collect();
    let allowed = [
        "content-type",
        "content-length",
        "x-content-type-options",
        "referrer-policy",
        "cache-control",
        "x-openseat-request-id",
        "connection",
        "date",
    ];
    for name in names {
        assert!(
            allowed.contains(&name),
            "a header this test does not know: {name}"
        );
    }
}
