//! Dashboard piece D3a1: the dashboard's own address, its page and policy,
//! the one cross-origin permission of the API, and the second guard of the
//! Hub's own pages (decisions DB-19 to DB-22).
//!
//! Host names are made up, under a reserved test domain: the Hub is
//! `localhost`, spaces are under `apps.test`, the dashboard is `dash.test`
//! and a stranger is `other.test`.

mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use common::Reply;
use openseat_hub::dashboard::Dashboard;
use openseat_store::model::Address;
use openseat_store::repo::AddressRepo;
use openseat_types::api::addresses::AddressKind;
use openseat_types::config::HubConfig;
use openseat_types::id::AddressId;
use plain_hub::PlainHub;

/// What a post to the address of a provider the Hub does not have answers.
const SAML_STATUS: u16 = 404;
const ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.test\"\n";
const CONTENT: &str = "mode = \"subdomain\"\ndomain = \"apps.test\"\n";

fn dash_host(hub: &PlainHub) -> String {
    format!("dash.test:{}", hub.port)
}

fn dash_origin(hub: &PlainHub) -> String {
    format!("http://dash.test:{}", hub.port)
}

fn other_origin(hub: &PlainHub) -> String {
    format!("http://other.test:{}", hub.port)
}

fn get_dash(hub: &PlainHub, path: &str) -> Reply {
    common::http(hub.port, "GET", &dash_host(hub), path, &[], None)
}

const BASE: &str = "[server]\nhub_host = \"localhost\"\n\
    [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
    [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n";

fn refused(extra: &str, key: &str, part: &str) {
    let text = format!("{BASE}{extra}");
    let message = HubConfig::parse(&text).expect_err("refused").message;
    assert!(
        message.contains(key) && message.contains(part),
        "expected `{key}` and `{part}` in: {message}"
    );
}

#[test]
fn the_configuration_refuses_each_clash_of_the_dashboards_name() {
    // The Hub's own host.
    refused(
        "[dashboard]\nenabled = true\nhost = \"localhost\"\n",
        "dashboard.host",
        "must differ from server.hub_host",
    );
    // The content domain, and a name under it.
    refused(
        "[dashboard]\nenabled = true\nhost = \"apps.test\"\n",
        "dashboard.host",
        "content.domain",
    );
    refused(
        "[dashboard]\nenabled = true\nhost = \"dash.apps.test\"\n",
        "dashboard.host",
        "name under it",
    );
    // The content host, and a name under it.
    let host_mode = BASE.replace(
        "mode = \"subdomain\"\ndomain = \"apps.test\"",
        "mode = \"host\"\nhost = \"content.test\"",
    );
    for name in ["content.test", "dash.content.test"] {
        let text = format!("{host_mode}[dashboard]\nenabled = true\nhost = \"{name}\"\n");
        let message = HubConfig::parse(&text).expect_err("refused").message;
        assert!(
            message.contains("dashboard.host") && message.contains("content.host"),
            "{message}"
        );
    }
    // On, with no host; and in the mode where spaces share the Hub's host.
    refused(
        "[dashboard]\nenabled = true\n",
        "dashboard.host",
        "is required",
    );
    let same_origin = BASE.replace(
        "mode = \"subdomain\"\ndomain = \"apps.test\"",
        "mode = \"same-origin\"\nallow_insecure_same_origin = true",
    );
    let text = format!("{same_origin}[dashboard]\nenabled = true\nhost = \"dash.test\"\n");
    let message = HubConfig::parse(&text).expect_err("refused").message;
    assert!(
        message.contains("dashboard.enabled") && message.contains("same-origin"),
        "{message}"
    );
    // A name beside the Hub's is accepted.
    assert!(HubConfig::parse(&format!("{BASE}{ON}")).is_ok());
}

#[test]
fn a_start_refuses_a_host_that_is_an_address_of_a_space() {
    let hub = PlainHub::start("");
    let owner = hub.person("owner", "publisher");
    let space = hub.add_space(
        "site",
        &owner.name,
        openseat_types::project::Visibility::Private,
        None,
        "static",
        plain_hub::T0,
    );
    let now = plain_hub::T0;
    let address = |kind, value: &str| Address {
        id: AddressId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        space_id: space,
        kind,
        value: value.to_owned(),
        is_primary: false,
    };
    hub.runtime.block_on(async {
        for (kind, value) in [
            (AddressKind::Domain, "dash.test"),
            (AddressKind::Domain, "other-dash.test"),
        ] {
            hub.app
                .store
                .insert_address(&address(kind, value), 10)
                .await
                .unwrap();
        }
    });
    let config = |host: &str| {
        HubConfig::parse(&format!(
            "{BASE}[dashboard]\nenabled = true\nhost = \"{host}\"\n"
        ))
        .unwrap()
    };
    hub.runtime.block_on(async {
        let why = Dashboard::open(&config("dash.test"), &hub.app.store)
            .await
            .err()
            .expect("refused");
        assert!(
            why.contains("dashboard.host") && why.contains("domain"),
            "{why}"
        );
        let free = Dashboard::open(&config("free.test"), &hub.app.store).await;
        assert!(free.is_ok());
        // Off, the database is not looked at.
        let off = HubConfig::parse(&format!("{BASE}[dashboard]\nhost = \"dash.test\"\n")).unwrap();
        assert!(Dashboard::open(&off, &hub.app.store).await.is_ok());
    });
}

#[test]
fn a_space_cannot_take_the_dashboards_host_as_a_custom_domain() {
    let hub = PlainHub::start_in(
        &format!("{CONTENT}custom_domains = \"admin\"\n"),
        &format!("{ON}\n"),
    );
    let made = hub.api(
        "POST",
        "/api/v1/spaces",
        Some(&hub.admin),
        Some(r#"{"name":"site"}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let taken = hub.api(
        "POST",
        "/api/v1/spaces/site/addresses",
        Some(&hub.admin),
        Some(r#"{"kind":"domain","value":"dash.test"}"#),
    );
    assert_eq!(taken.status, 400, "{}", taken.text());
    assert!(taken.text().contains("dashboard"), "{}", taken.text());
}

#[test]
fn the_placeholder_page_carries_the_policy_and_its_files_are_hashed_and_kept() {
    let hub = PlainHub::start(ON);
    let page = get_dash(&hub, "/");
    assert_eq!(page.status, 200);
    let has = |name: &str, value: &str| page.header(name) == Some(value);
    assert_eq!(
        page.header("content-security-policy"),
        Some(
            format!(
                "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
                 font-src 'self'; connect-src {}; base-uri 'none'; form-action 'none'; \
                 frame-ancestors 'none'; frame-src 'none'; worker-src 'none'; \
                 object-src 'none'; require-trusted-types-for 'script'; \
                 trusted-types openseat-dash; report-uri /csp-report",
                hub.origin()
            )
            .as_str()
        )
    );
    assert!(has("referrer-policy", "no-referrer"));
    assert!(has("x-content-type-options", "nosniff"));
    assert!(has("cross-origin-opener-policy", "same-origin"));
    assert!(has("cache-control", "no-store"));
    assert!(has("x-frame-options", "DENY"));
    assert!(has("cross-origin-resource-policy", "same-origin"));
    assert!(has(
        "permissions-policy",
        "camera=(), microphone=(), geolocation=()"
    ));
    assert!(
        page.header("content-type")
            .is_some_and(|t| t.starts_with("text/html"))
    );
    let html = page.text();
    assert!(!html.contains("{{") && !html.contains("<script>"), "{html}");
    // No cookie is set or read, and the page makes no API answer.
    assert!(page.set_cookies().is_empty());

    // Each file the page names is served under its hashed name, to be kept.
    let mut seen = 0;
    for attribute in ["href=\"", "src=\""] {
        for part in html.split(attribute).skip(1) {
            let path = part.split('"').next().unwrap();
            if !path.starts_with("/assets/") {
                continue;
            }
            seen += 1;
            let file = get_dash(&hub, path);
            assert_eq!(file.status, 200, "{path}");
            assert_eq!(
                file.header("cache-control"),
                Some("public, max-age=31536000, immutable")
            );
            assert_eq!(file.header("x-content-type-options"), Some("nosniff"));
            assert!(!file.body.is_empty());
            let kind = file.header("content-type").unwrap();
            assert!(
                kind.starts_with(if path.ends_with(".js") {
                    "text/javascript"
                } else {
                    "text/css"
                }),
                "{path}: {kind}"
            );
        }
    }
    assert_eq!(seen, 2, "{html}");
    // Nothing else is served.
    for path in [
        "/assets/app.0000000000000000.js",
        "/index.html",
        "/api/v1/meta",
        "/auth/signin",
    ] {
        let answer = get_dash(&hub, path);
        assert_eq!(answer.status, 404, "{path}");
        assert_eq!(answer.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(answer.header("cache-control"), Some("no-store"));
    }
    let posted = common::http(hub.port, "POST", &dash_host(&hub), "/", &[], Some(b"x"));
    assert_eq!(posted.status, 405);
    assert!(posted.header("allow").is_some());
    let head = common::http(hub.port, "HEAD", &dash_host(&hub), "/", &[], None);
    assert_eq!(head.status, 200);
    // The Hub's own host is unchanged.
    assert_eq!(hub.page(None, "/auth/signin").status, 200);
}

#[test]
fn reports_of_violations_are_counted_by_rule_and_blocked_origin() {
    let hub = PlainHub::start(ON);
    let host = dash_host(&hub);
    let send = |body: &str| {
        common::http(
            hub.port,
            "POST",
            &host,
            "/csp-report",
            &[("Content-Type", "application/csp-report")],
            Some(body.as_bytes()),
        )
    };
    let report = r#"{"csp-report":{"effective-directive":"script-src-elem","blocked-uri":"https://evil.test/a.js?x=1"}}"#;
    assert_eq!(send(report).status, 204);
    assert_eq!(send(report).status, 204);
    assert_eq!(
        send(r#"{"csp-report":{"effective-directive":"made-up","blocked-uri":"inline"}}"#).status,
        204
    );
    assert_eq!(send("nonsense").status, 400);
    let too_large = "x".repeat(40 * 1024);
    assert_eq!(send(&too_large).status, 413);
    let counted = hub.app.dashboard.violations();
    let found = |directive: &str, blocked: &str| {
        counted
            .iter()
            .find(|v| v.directive == directive && v.blocked == blocked)
            .map(|v| v.count)
    };
    assert_eq!(found("script-src-elem", "https://evil.test"), Some(2));
    assert_eq!(found("other", "inline"), Some(1));
    assert_eq!(counted.len(), 2, "{counted:?}");
    // Only the dashboard's host takes reports; the page is not a place to
    // list them.
    assert_eq!(get_dash(&hub, "/csp-report").status, 405);
}

#[test]
fn with_the_dashboard_off_nothing_is_served_and_no_cors_header_is_sent() {
    let cases = [
        ("", false),
        // A host without `enabled`.
        ("[dashboard]\nhost = \"dash.test\"\n", false),
        (
            "[dashboard]\nenabled = false\nhost = \"dash.test\"\n",
            false,
        ),
    ];
    for (extra, _) in cases {
        let hub = PlainHub::start(extra);
        let answer = get_dash(&hub, "/");
        assert_eq!(answer.status, 421, "{extra:?}");
        assert_eq!(get_dash(&hub, "/csp-report").status, 421);
        let origin = dash_origin(&hub);
        let preflight = common::http(
            hub.port,
            "OPTIONS",
            &hub.host(),
            "/api/v1/spaces",
            &[
                ("Origin", &origin),
                ("Access-Control-Request-Method", "GET"),
                ("Access-Control-Request-Headers", "authorization"),
            ],
            None,
        );
        let call = common::http(
            hub.port,
            "GET",
            &hub.host(),
            "/api/v1/spaces",
            &[
                ("Origin", &origin),
                ("Authorization", &format!("Bearer {}", hub.admin)),
            ],
            None,
        );
        assert_eq!(call.status, 200);
        for reply in [&preflight, &call] {
            assert!(
                reply
                    .headers
                    .iter()
                    .all(|(name, _)| !name.to_ascii_lowercase().starts_with("access-control-")),
                "{:?}",
                reply.headers
            );
        }
        assert_eq!(call.header("vary"), None);
    }
}

#[test]
fn the_api_allows_the_dashboards_origin_alone_and_never_credentials() {
    let hub = PlainHub::start(ON);
    let dash = dash_origin(&hub);
    let other = other_origin(&hub);
    let preflight = |origin: &str, path: &str| {
        common::http(
            hub.port,
            "OPTIONS",
            &hub.host(),
            path,
            &[
                ("Origin", origin),
                ("Access-Control-Request-Method", "POST"),
                (
                    "Access-Control-Request-Headers",
                    "authorization, content-type",
                ),
            ],
            None,
        )
    };
    let allowed = preflight(&dash, "/api/v1/spaces");
    assert_eq!(allowed.status, 204);
    assert_eq!(
        allowed.header("access-control-allow-origin"),
        Some(dash.as_str())
    );
    assert_eq!(allowed.header("access-control-allow-credentials"), None);
    assert!(
        allowed
            .header("access-control-allow-headers")
            .unwrap()
            .to_ascii_lowercase()
            .contains("authorization")
    );
    assert!(allowed.header("access-control-allow-methods").is_some());
    assert_eq!(allowed.header("vary"), Some("origin"));
    // Any other origin, and a preflight with no origin, is refused.
    for refused in [
        preflight(&other, "/api/v1/spaces"),
        preflight(
            &hub.origin().replace("localhost", "evil.test"),
            "/api/v1/spaces",
        ),
        preflight("null", "/api/v1/spaces"),
    ] {
        assert_eq!(refused.status, 403, "{}", refused.text());
        assert_eq!(refused.header("access-control-allow-origin"), None);
        assert!(refused.text().contains("auth.origin_refused"));
    }
    let bare = common::http(
        hub.port,
        "OPTIONS",
        &hub.host(),
        "/api/v1/spaces",
        &[("Access-Control-Request-Method", "GET")],
        None,
    );
    assert_eq!(bare.status, 403, "{}", bare.text());
    assert!(bare.text().contains("auth.origin_refused"));
    assert_eq!(bare.header("access-control-allow-origin"), None);
    // The call itself, with a token and without a cookie.
    let bearer = format!("Bearer {}", hub.admin);
    let call = |origin: &str| {
        common::http(
            hub.port,
            "GET",
            &hub.host(),
            "/api/v1/spaces",
            &[("Origin", origin), ("Authorization", &bearer)],
            None,
        )
    };
    let from_dash = call(&dash);
    assert_eq!(from_dash.status, 200);
    assert_eq!(
        from_dash.header("access-control-allow-origin"),
        Some(dash.as_str())
    );
    assert_eq!(from_dash.header("access-control-allow-credentials"), None);
    assert!(
        from_dash
            .headers
            .iter()
            .all(|(_, value)| value.trim() != "*")
    );
    let changing = common::http(
        hub.port,
        "POST",
        &hub.host(),
        "/api/v1/spaces",
        &[
            ("Origin", &dash),
            ("Sec-Fetch-Site", "same-site"),
            ("Authorization", &bearer),
            ("Content-Type", "application/json"),
        ],
        Some(br#"{"name":"made-by-dashboard"}"#),
    );
    assert_eq!(changing.status, 201, "{}", changing.text());
    assert_eq!(
        changing.header("access-control-allow-origin"),
        Some(dash.as_str())
    );
    // A refusal of the API carries the header too, so the script can read it.
    let refused = common::http(
        hub.port,
        "GET",
        &hub.host(),
        "/api/v1/spaces",
        &[("Origin", &dash)],
        None,
    );
    assert_eq!(refused.status, 401);
    assert_eq!(
        refused.header("access-control-allow-origin"),
        Some(dash.as_str())
    );
    // Another origin gets the answer and no permission to read it.
    let from_other = call(&other);
    assert_eq!(from_other.status, 200);
    assert_eq!(from_other.header("access-control-allow-origin"), None);
    // The Hub's pages are not the API: no permission there.
    let page = common::http(
        hub.port,
        "GET",
        &hub.host(),
        "/auth/signin",
        &[("Origin", &dash)],
        None,
    );
    assert_eq!(page.header("access-control-allow-origin"), None);
}

/// The pages of the Hub that change something, with a path to ask for.
fn changing_pages() -> Vec<String> {
    use openseat_hub::web;
    [
        web::SIGNIN_PATH,
        web::CHANGE_PATH,
        web::SIGNOUT_PATH,
        web::PROVIDER_SIGNIN_ROUTE,
        web::DEVICE_PATH,
        web::account::CONNECT_ROUTE,
        web::account::CONFIRM_ROUTE,
        web::account::DECLINE_ROUTE,
        web::account::DISCONNECT_ROUTE,
        web::account::MAIL_ROUTE,
        web::connect_tokens::CREATE_ROUTE,
        web::connect_tokens::REVOKE_ROUTE,
        web::password::PASSWORD_ROUTE,
        web::password::SIGN_OUT_OTHERS_ROUTE,
        web::sessions::END_ROUTE,
        web::sessions::END_OTHERS_ROUTE,
        web::tokens::TOKENS_ROUTE,
        web::tokens::REVOKE_ROUTE,
        web::tokens::SIGN_IN_AGAIN_ROUTE,
        web::consent::CONSENT_ROUTE,
        web::consent::WITHDRAW_ROUTE,
        web::review::REVIEW_ROUTE,
        web::review::PROVE_ROUTE,
        web::dashboard::FRESH_PATH,
    ]
    .iter()
    .map(|template| {
        let mut out = String::new();
        let mut rest = *template;
        while let Some(start) = rest.find('{') {
            out.push_str(&rest[..start]);
            let end = rest[start..].find('}').unwrap() + start;
            out.push('1');
            rest = &rest[end + 1..];
        }
        out.push_str(rest);
        out
    })
    .collect()
}

#[test]
fn no_page_that_changes_something_takes_a_request_from_the_dashboards_origin() {
    // Every route of the pages that takes a `POST` is in the list below,
    // and the one exemption is SAML's.
    let source = include_str!("../src/web/mod.rs");
    // No other method changes anything here, so a route that takes one
    // would have to be handled first.
    for other in ["put(", "patch(", "delete("] {
        assert!(
            !source
                .lines()
                .any(|l| l.contains(&format!(".{other}")) || l.contains(&format!(" {other}"))),
            "the pages have a route with `{other}`: add it to `changing_pages`"
        );
    }
    let posting = source.lines().filter(|l| l.contains("post(")).count();
    assert_eq!(
        posting,
        changing_pages().len() + 1,
        "a route that takes POST is not in `changing_pages`, or the other way round"
    );

    let hub = PlainHub::start(ON);
    let person = hub.person("sam", "publisher");
    let dash = dash_origin(&hub);
    let own = hub.origin();
    let form = ("Content-Type", "application/x-www-form-urlencoded");
    let before = hub.page(Some(&person.cookie), "/");
    assert_eq!(before.status, 200);
    for path in changing_pages() {
        for (origin, site, why) in [
            // What a browser sends for a script of the dashboard.
            (
                &dash,
                Some("same-site"),
                "the dashboard, as a browser sends it",
            ),
            // The origin rule alone, as a client that sends no such header.
            (&dash, None, "the dashboard, with no Sec-Fetch-Site"),
            // The header alone: the Hub's origin, but not from its pages.
            (&own, Some("same-site"), "Sec-Fetch-Site same-site"),
            (&own, Some("cross-site"), "Sec-Fetch-Site cross-site"),
            (&own, Some("none"), "Sec-Fetch-Site none"),
        ] {
            let mut headers = vec![
                form,
                ("Cookie", person.cookie.as_str()),
                ("Origin", origin.as_str()),
            ];
            if let Some(site) = site {
                headers.push(("Sec-Fetch-Site", site));
            }
            let answer = common::http(hub.port, "POST", &hub.host(), &path, &headers, Some(b"x=y"));
            assert_eq!(answer.status, 403, "{path} ({why}): {}", answer.text());
            assert!(
                answer.text().contains("auth.origin_refused"),
                "{path} ({why}): {}",
                answer.text()
            );
        }
    }
    // The sign-out was refused, so the session still stands.
    let after = hub.page(Some(&person.cookie), "/");
    assert_eq!(after.status, 200);
    assert!(after.text().contains("sam"), "still signed in");

    // The changes of the API with a cookie and no token are refused by the
    // same rule; with a token and no cookie they are the dashboard's calls.
    let by_cookie = common::http(
        hub.port,
        "POST",
        &hub.host(),
        "/api/v1/spaces",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &person.cookie),
            ("Origin", &dash),
            ("Sec-Fetch-Site", "same-site"),
        ],
        Some(br#"{"name":"by-cookie"}"#),
    );
    assert_eq!(by_cookie.status, 403);

    // The Hub's own pages still work: the same request from the Hub's own
    // page, with the header a browser adds, is not refused by the guard.
    let signed_out = common::http(
        hub.port,
        "POST",
        &hub.host(),
        openseat_hub::web::SIGNOUT_PATH,
        &[
            form,
            ("Cookie", &person.cookie),
            ("Origin", &own),
            ("Sec-Fetch-Site", "same-origin"),
        ],
        Some(b""),
    );
    assert!(
        matches!(signed_out.status, 200 | 303),
        "{} {}",
        signed_out.status,
        signed_out.text()
    );
    let gone = hub.page(Some(&person.cookie), "/");
    assert_ne!(gone.status, 200, "signed out by its own page");
}

#[test]
fn a_saml_post_from_the_dashboards_origin_signs_nobody_in() {
    // The one change the origin rule lets through by design: the response
    // of a provider, bound by its signature and the flow's own cookie.
    let hub = PlainHub::start(ON);
    let answer = common::http(
        hub.port,
        "POST",
        &hub.host(),
        "/auth/saml/corp/acs",
        &[
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Origin", &dash_origin(&hub)),
            ("Sec-Fetch-Site", "same-site"),
        ],
        Some(b"SAMLResponse=AAAA"),
    );
    assert_eq!(answer.status, SAML_STATUS, "{}", answer.text());
    assert!(
        answer.set_cookies().is_empty(),
        "{:?}",
        answer.set_cookies()
    );
}

#[test]
fn the_list_page_and_the_account_pages_still_work_with_the_dashboard_on() {
    let hub = PlainHub::start(ON);
    let person = hub.person("lee", "publisher");
    let list = hub.page(Some(&person.cookie), "/");
    assert_eq!(list.status, 200);
    assert_eq!(list.header("access-control-allow-origin"), None);
    assert!(
        list.header("content-security-policy")
            .is_some_and(|p| p.contains("default-src 'none'"))
    );
    let account = hub.page(
        Some(&person.cookie),
        openseat_hub::web::account::ACCOUNT_ROUTE,
    );
    assert_eq!(account.status, 200);
    // A request typed into the address bar carries `Sec-Fetch-Site: none`.
    let typed = common::http(
        hub.port,
        "GET",
        &hub.host(),
        "/",
        &[("Cookie", &person.cookie), ("Sec-Fetch-Site", "none")],
        None,
    );
    assert_eq!(typed.status, 200);
}
