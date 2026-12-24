//! The list of the person's own tokens.

use crate::browser::{drive, require_playwright, skipped};
use crate::common::http;
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, input, role, rule};
use openseat_types::project::Visibility;
use serde_json::{Value, json};

/// A token made through the API by the holder of `maker`, for themselves.
fn make(hub: &PlainHub, maker: &str, label: &str, entries: &[&str]) {
    let body = json!({"label": label, "scopes": entries}).to_string();
    let made = hub.api("POST", "/api/v1/tokens", Some(maker), Some(&body));
    assert_eq!(made.status, 201, "{}", made.text());
}

/// Takes every rule of a space away.
fn no_rules(hub: &PlainHub, space: &str) {
    let path = format!("/api/v1/spaces/{space}/access");
    let now = hub.api("GET", &path, Some(&hub.admin), None).json();
    let body = json!({"visibility": now["visibility"], "rules": []}).to_string();
    let put = http(
        hub.port,
        "PUT",
        &hub.host(),
        &path,
        &[
            ("Authorization", &format!("Bearer {}", hub.admin)),
            ("Content-Type", "application/json"),
            ("If-Match", &now["revision"].to_string()),
        ],
        Some(body.as_bytes()),
    );
    assert_eq!(put.status, 200, "{}", put.text());
}

/// Revokes every API token of an account.
fn no_tokens(hub: &PlainHub, name: &str) {
    let path = format!("/api/v1/tokens?user={name}");
    let held = hub.api("GET", &path, Some(&hub.admin), None).json();
    for token in held["items"].as_array().unwrap() {
        let path = format!("/api/v1/tokens/{}", token["id"].as_str().unwrap());
        let gone = hub.api("DELETE", &path, Some(&hub.admin), None);
        assert_eq!(gone.status, 204, "{}", gone.text());
    }
}

/// The row of the token with this label.
fn row<'a>(person: &'a Value, label: &str) -> &'a Value {
    person["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["label"] == label)
        .unwrap_or_else(|| panic!("no row `{label}`: {person}"))
}

#[test]
fn a_person_reads_their_own_tokens_and_what_each_gives_now() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let owner = hub.person("pub-owner", "publisher");
    let plain = hub.person("pub-plain", "publisher");
    let none = hub.person("vwr", "viewer");
    hub.add_space("sales", "pub-owner", Visibility::Private, None, "static", 1);
    hub.add_space("other", "pub-owner", Visibility::Private, None, "static", 1);
    role(
        &hub,
        "space",
        "log-reader",
        &["space.open", "space.logs.read", "space.deployments.read"],
        Value::Null,
    );
    rule(&hub, "sales", ("user", "pub-plain"), "collaborator");
    let markup = "<img src=x> ci";
    make(
        &hub,
        &plain.token,
        markup,
        &["space.logs.read:sales", "read"],
    );
    make(&hub, &plain.token, "by role", &["space-role:log-reader"]);
    make(&hub, &owner.token, "of the owner", &["read"]);
    no_tokens(&hub, "vwr");

    let cookies = [
        ("pub-plain", plain.cookie.as_str()),
        ("vwr", none.cookie.as_str()),
    ];
    let seen = drive("roles_tokens.cjs", &input(&hub, &cookies), String::new);
    complaints_are(&seen, vec![]);
    let person = &seen["people"]["pub-plain"];
    assert_eq!(person["title"], "Tokens \u{b7} OpenSeat dashboard");
    // The two, and the one of the sign-in with a password; nobody else's, and
    // not the dashboard's own.
    assert_eq!(person["rows"].as_array().unwrap().len(), 3, "{person}");
    let ci = row(person, markup);
    assert_eq!(
        ci["entries"],
        json!(["read", "space.logs.read:sales"]),
        "{ci}"
    );
    assert_eq!(ci["used"], "Never", "{ci}");
    let expires = ci["expires"].as_str().unwrap();
    assert!(
        expires.starts_with("20") && expires.ends_with(" UTC"),
        "{ci}"
    );
    assert_eq!(
        ci["gives"][1],
        json!([
            "space.logs.read:sales",
            "space.logs.read, space.open. Spaces: sales"
        ]),
        "{ci}"
    );
    let by_role = row(person, "by role");
    assert_eq!(by_role["entries"], json!(["space-role:log-reader"]));
    assert_eq!(by_role["about"], "What it can do now: by role", "{by_role}");
    assert_eq!(
        by_role["gives"],
        json!([[
            "space-role:log-reader",
            "space.deployments.read, space.logs.read, space.open. Spaces: sales"
        ]]),
        "{by_role}"
    );
    // The label is text, and nothing was asked for before it was opened.
    assert_eq!(person["markup"], 0, "{person}");
    assert_eq!(person["unopened"], 0, "{person}");
    // Read only: tokens are made and revoked on the Hub's account page.
    assert_eq!(person["controls"], json!([]), "{person}");
    let account = format!("{}/auth/account", hub.origin());
    assert_eq!(person["links"], json!([account]), "{person}");

    // An account with no token.
    let person = &seen["people"]["vwr"];
    assert_eq!(person["rows"], json!([]), "{person}");
    let text = person["text"].as_str().unwrap();
    assert!(text.contains("You have no API tokens."), "{person}");

    // The rule is taken away: the tokens stay, and give nothing in the space.
    no_rules(&hub, "sales");
    let seen = drive("roles_tokens.cjs", &input(&hub, &cookies[..1]), String::new);
    complaints_are(&seen, vec![]);
    let person = &seen["people"]["pub-plain"];
    let ci = row(person, markup);
    assert_eq!(
        ci["gives"],
        json!([
            ["read", "account.read, account.tokens"],
            ["space.logs.read:sales", "Nothing now"]
        ]),
        "{ci}"
    );
    let by_role = row(person, "by role");
    assert_eq!(
        by_role["gives"],
        json!([["space-role:log-reader", "Nothing now"]]),
        "{by_role}"
    );
}
