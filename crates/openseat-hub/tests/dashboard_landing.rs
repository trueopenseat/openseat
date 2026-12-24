//! Where a sign-in ends when no address was asked for (FE-37): whoever may
//! make spaces lands on the dashboard, when it is on, and everyone else on
//! the list of spaces. The Hub is the real one behind its real listener;
//! the tests post its forms as a browser does.

mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use common::{Reply, http};
use openseat_types::api::encode_segment;
use plain_hub::{PASSWORD, PlainHub};

const ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.test\"\n";
/// The name the example configuration gives, beside a Hub with another name.
const LEFT_FROM_THE_EXAMPLE: &str =
    "[dashboard]\nenabled = true\nhost = \"dashboard.hub.example.com\"\n";
const LINK_TEXT: &str = "Open the dashboard";

fn post(hub: &PlainHub, path: &str, form: &[(&str, &str)]) -> Reply {
    let body = form
        .iter()
        .map(|(name, value)| format!("{name}={}", encode_segment(value)))
        .collect::<Vec<_>>()
        .join("&");
    http(
        hub.port,
        "POST",
        &hub.host(),
        path,
        &[
            ("Origin", &hub.origin()),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(body.as_bytes()),
    )
}

/// Signs in with the form of the sign-in page, with a return or without,
/// and gives the address the Hub sends the browser to.
#[track_caller]
fn lands(hub: &PlainHub, name: &str, return_to: Option<&str>) -> String {
    let mut form = vec![("username", name), ("password", PASSWORD)];
    if let Some(return_to) = return_to {
        form.push(("return", return_to));
    }
    let reply = post(hub, "/auth/signin", &form);
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert!(
        reply
            .set_cookies()
            .iter()
            .any(|c| c.starts_with("openseat_session=")),
        "the sign-in sets its session"
    );
    reply.header("location").unwrap().to_owned()
}

fn policy(reply: &Reply) -> String {
    reply.header("content-security-policy").unwrap().to_owned()
}

/// The dashboard's address in these tests, as a browser reaches it.
fn dashboard(hub: &PlainHub) -> String {
    format!("http://dash.test:{}", hub.port)
}

/// The policy of a page with a sign-in form: the hosts of spaces, and
/// `more` after them.
fn form_policy(hub: &PlainHub, more: &str) -> String {
    format!(
        "default-src 'none'; style-src 'self'; frame-ancestors 'none'; \
         form-action 'self' http://*.apps.test:{}{more}",
        hub.port
    )
}

/// The policy of a page that leads nowhere else.
const PLAIN_POLICY: &str =
    "default-src 'none'; style-src 'self'; frame-ancestors 'none'; form-action 'self'";

#[test]
fn a_publisher_lands_on_the_dashboard_and_a_viewer_on_the_list() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let vera = hub.person("vera", "viewer");
    let there = format!("{}/", dashboard(&hub));
    assert_eq!(lands(&hub, "alice", None), there);
    // The page's own form sends the front page's path.
    assert_eq!(lands(&hub, "alice", Some("/")), there);
    assert_eq!(lands(&hub, "admin", None), there);
    assert_eq!(lands(&hub, "vera", None), "/");
    assert_eq!(lands(&hub, "vera", Some("/")), "/");

    // The front page and the account page link to it for who lands there.
    let link = format!("href=\"{there}\">{LINK_TEXT}</a>");
    for path in ["/", "/auth/account"] {
        let page = hub.page(Some(&alice.cookie), path);
        assert_eq!(page.status, 200, "{path}: {}", page.text());
        assert!(page.text().contains(&link), "{path}: {}", page.text());
        let page = hub.page(Some(&vera.cookie), path);
        assert_eq!(page.status, 200, "{path}: {}", page.text());
        assert!(!page.text().contains(LINK_TEXT), "{path}: {}", page.text());
        assert!(!page.text().contains("dash.test"), "{path}");
    }
}

#[test]
fn a_role_a_group_gives_counts_and_a_role_without_the_permission_does_not() {
    let hub = PlainHub::start(ON);
    hub.person("greta", "viewer");
    hub.person("vera", "viewer");
    for (name, role, member) in [
        ("makers", "publisher", "greta"),
        ("lookers", "viewer", "vera"),
    ] {
        let body = serde_json::json!({"name": name, "members": [member], "role": role}).to_string();
        let made = hub.api("POST", "/api/v1/groups", Some(&hub.admin), Some(&body));
        assert_eq!(made.status, 201, "{}", made.text());
    }
    assert_eq!(
        lands(&hub, "greta", None),
        format!("{}/", dashboard(&hub)),
        "the group's role lets her make spaces"
    );
    assert_eq!(lands(&hub, "vera", None), "/");
}

#[test]
fn an_address_that_was_asked_for_is_kept() {
    let hub = PlainHub::start(ON);
    hub.person("alice", "publisher");
    let exchange = format!("/auth/dashboard?challenge={}&state=abc", "A".repeat(43));
    for asked in ["/?q=x", "/auth/account", exchange.as_str()] {
        assert_eq!(lands(&hub, "alice", Some(asked)), asked);
    }
    // A hostile address becomes the landing, never its own host.
    for hostile in [
        "https://evil.example/",
        "//evil.example/",
        "/\\evil.example",
        "evil",
        "",
        "/a\r\nSet-Cookie: x=y",
    ] {
        assert_eq!(
            lands(&hub, "alice", Some(hostile)),
            format!("{}/", dashboard(&hub)),
            "{hostile:?}"
        );
    }
}

#[test]
fn a_one_time_password_is_changed_and_the_next_sign_in_lands() {
    let hub = PlainHub::start(ON);
    let made = hub.api(
        "POST",
        "/api/v1/users",
        Some(&hub.admin),
        Some("{\"name\":\"nora\",\"role\":\"publisher\"}"),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    let asked = post(
        &hub,
        "/auth/signin",
        &[("username", "nora"), ("password", &otp)],
    );
    assert_eq!(asked.status, 200, "{}", asked.text());
    // The page has no sign-in form: the Hub answers its form with a page,
    // not with a redirect, so it gains no target.
    assert_eq!(policy(&asked), form_policy(&hub, ""));
    let text = asked.text();
    let (_, rest) = text.split_once("name=\"change_token\" value=\"").unwrap();
    let token = rest.split('"').next().unwrap();
    let changed = post(
        &hub,
        "/auth/password",
        &[
            ("username", "nora"),
            ("change_token", token),
            ("new_password", PASSWORD),
            ("new_password_again", PASSWORD),
            ("return", "/"),
        ],
    );
    assert_eq!(changed.status, 200, "{}", changed.text());
    assert!(changed.text().contains("The password is changed."));
    // That page has the sign-in form again.
    assert_eq!(
        policy(&changed),
        form_policy(&hub, &format!(" {}", dashboard(&hub)))
    );
    assert_eq!(
        lands(&hub, "nora", Some("/")),
        format!("{}/", dashboard(&hub))
    );
}

#[test]
fn with_the_dashboard_off_everyone_lands_on_the_list_and_no_page_links_to_it() {
    // No table, and a table that names a host and is not switched on.
    for off in ["", "[dashboard]\nhost = \"dash.test\"\n"] {
        let hub = PlainHub::start(off);
        let alice = hub.person("alice", "publisher");
        for name in ["alice", "admin"] {
            assert_eq!(lands(&hub, name, None), "/");
            assert_eq!(lands(&hub, name, Some("//evil.example/")), "/");
        }
        let signin = hub.page(None, "/auth/signin");
        assert_eq!(policy(&signin), form_policy(&hub, ""));
        let home = hub.page(Some(&alice.cookie), "/");
        assert_eq!(policy(&home), form_policy(&hub, ""));
        let account = hub.page(Some(&alice.cookie), "/auth/account");
        assert_eq!(policy(&account), PLAIN_POLICY);
        for page in [signin, home, account] {
            assert_eq!(page.status, 200);
            assert!(!page.text().contains("dash"), "{}", page.text());
        }
    }
}

#[test]
fn the_sign_in_page_allows_the_dashboard_as_a_target_only_when_it_is_on() {
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let with = form_policy(&hub, &format!(" {}", dashboard(&hub)));
    let page = hub.page(None, "/auth/signin");
    assert_eq!(policy(&page), with);
    // The page of a refused sign-in has the form again.
    let refused = post(
        &hub,
        "/auth/signin",
        &[("username", "alice"), ("password", "not the password")],
    );
    assert_eq!(refused.status, 401, "{}", refused.text());
    assert_eq!(policy(&refused), with);
    // No other page gains a target.
    let home = hub.page(Some(&alice.cookie), "/");
    assert_eq!(policy(&home), form_policy(&hub, ""));
    let account = hub.page(Some(&alice.cookie), "/auth/account");
    assert_eq!(policy(&account), PLAIN_POLICY);

    let off = PlainHub::start("");
    assert_eq!(
        policy(&off.page(None, "/auth/signin")),
        form_policy(&off, "")
    );
}

#[test]
fn a_name_left_from_the_example_is_never_a_landing() {
    let hub = PlainHub::start(LEFT_FROM_THE_EXAMPLE);
    let alice = hub.person("alice", "publisher");
    assert_eq!(lands(&hub, "alice", None), "/");
    assert_eq!(lands(&hub, "admin", Some("/")), "/");
    assert_eq!(lands(&hub, "alice", Some("/auth/account")), "/auth/account");
    for path in ["/", "/auth/account"] {
        let page = hub.page(Some(&alice.cookie), path);
        assert_eq!(page.status, 200, "{path}: {}", page.text());
        assert!(!page.text().contains(LINK_TEXT), "{path}: {}", page.text());
        assert!(!page.text().contains("example.com"), "{path}");
    }
}
