//! Dashboard piece D4b: the server-wide event log, `GET /events`, which an
//! administrator reads with the filters of a space's events but `follow`.

mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use openseat_store::repo::EventRepo;
use openseat_types::event::Event;
use openseat_types::id::{SpaceId, UserId};
use openseat_types::project::Visibility;
use plain_hub::PlainHub;
use serde_json::Value;

fn put(hub: &PlainHub, events: &[Event]) {
    hub.runtime
        .block_on(hub.app.store.insert_events(events))
        .unwrap();
}

/// Events made in time order, with a pause that keeps their ids apart.
fn made(kind: &str, at: i64, space: Option<SpaceId>) -> Event {
    std::thread::sleep(std::time::Duration::from_millis(3));
    let event = Event::new(kind, at);
    match space {
        Some(space) => event.space(space),
        None => event,
    }
}

fn items(body: &Value) -> Vec<(String, Option<String>)> {
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap().to_owned(),
                e["space"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

#[test]
fn an_administrator_reads_the_events_of_every_space_and_the_hub_s_own() {
    let hub = PlainHub::start("");
    let id = hub.add_space(
        "report",
        "admin",
        Visibility::Private,
        None,
        "static",
        plain_hub::T0 + 1,
    );
    let gone = SpaceId::new();
    put(
        &hub,
        &[
            made("t.first", 1_000, Some(id)),
            made("t.hub", 2_000, None),
            made("t.gone", 3_000, Some(gone)),
            made("t.last", 4_000, Some(id)),
        ],
    );
    let reply = hub.api(
        "GET",
        "/api/v1/events?since=1970-01-01T00:00:00Z",
        Some(&hub.admin),
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let all = items(&reply.json());
    let ours: Vec<_> = all
        .iter()
        .filter(|(k, _)| k.starts_with("t."))
        .cloned()
        .collect();
    assert_eq!(
        ours,
        [
            ("t.first".to_owned(), Some("report".to_owned())),
            ("t.hub".to_owned(), None),
            ("t.gone".to_owned(), None),
            ("t.last".to_owned(), Some("report".to_owned())),
        ],
        "oldest first, a space by its name, none for the Hub's own or a space that is gone"
    );
    // The events the Hub recorded when it made the space's owner are there too.
    assert!(all.len() >= ours.len());
}

#[test]
fn the_filters_are_since_after_and_limit_and_a_page_says_where_the_next_begins() {
    let hub = PlainHub::start("");
    let kinds = ["t.a", "t.b", "t.c", "t.d", "t.e"];
    let events: Vec<Event> = kinds
        .iter()
        .enumerate()
        .map(|(n, k)| made(k, 4_102_444_800_000 + n as i64, None))
        .collect();
    put(&hub, &events);
    let get = |query: &str| -> Value {
        let reply = hub.api(
            "GET",
            &format!("/api/v1/events?since=2100-01-01T00:00:00Z{query}"),
            Some(&hub.admin),
            None,
        );
        assert_eq!(reply.status, 200, "{query}: {}", reply.text());
        reply.json()
    };
    let first = get("&limit=2");
    assert_eq!(
        items(&first)
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>(),
        ["t.a", "t.b"]
    );
    let next = first["next"].as_str().expect("more follow").to_owned();
    let second = get(&format!("&limit=2&after={next}"));
    assert_eq!(
        items(&second)
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>(),
        ["t.c", "t.d"]
    );
    let third = get(&format!(
        "&limit=2&after={}",
        second["next"].as_str().unwrap()
    ));
    assert_eq!(
        items(&third)
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>(),
        ["t.e"]
    );
    assert!(third["next"].is_null());
    // `since` leaves out what is older.
    let later = hub.api(
        "GET",
        "/api/v1/events?since=2100-01-01T00:00:00.003Z",
        Some(&hub.admin),
        None,
    );
    assert_eq!(
        items(&later.json())
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>(),
        ["t.d", "t.e"]
    );
}

#[test]
fn the_log_cannot_be_followed_and_a_bad_filter_is_refused() {
    let hub = PlainHub::start("");
    for query in [
        "follow=true",
        "after=not-an-id",
        "since=yesterday",
        "limit=x",
        "kind=a",
    ] {
        let reply = hub.api(
            "GET",
            &format!("/api/v1/events?{query}"),
            Some(&hub.admin),
            None,
        );
        assert_eq!(reply.status, 400, "{query}: {}", reply.text());
    }
}

#[test]
fn only_an_administrator_with_the_admin_scope_reads_it() {
    let hub = PlainHub::start("");
    let alice = hub.person("alice", "publisher");
    let reply = hub.api("GET", "/api/v1/events", Some(&alice.token), None);
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(reply.json()["code"], "auth.forbidden");
    let reply = hub.api("GET", "/api/v1/events", None, None);
    assert_eq!(reply.status, 401, "{}", reply.text());
}

#[test]
fn an_administrator_s_token_without_the_admin_scope_does_not_read_it() {
    let hub = PlainHub::start("");
    let made = hub.api(
        "POST",
        "/api/v1/tokens",
        Some(&hub.admin),
        Some(r#"{"label":"r","scopes":["read"]}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let read_only = made.json()["value"].as_str().unwrap().to_owned();
    let reply = hub.api("GET", "/api/v1/events", Some(&read_only), None);
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(reply.json()["code"], "auth.forbidden");
    // The same person's token with every scope reads it.
    assert_eq!(
        hub.api("GET", "/api/v1/events", Some(&hub.admin), None)
            .status,
        200
    );
}

#[test]
fn no_client_address_is_shown_and_an_event_of_a_deleted_space_says_so() {
    let hub = PlainHub::start("");
    let id = hub.add_space(
        "report",
        "admin",
        Visibility::Private,
        None,
        "static",
        plain_hub::T0 + 1,
    );
    let gone = SpaceId::new();
    let mut own = made("t.hub", 1_000, None);
    own.detail = serde_json::json!({
        "label": "laptop", "from": "203.0.113.9",
        "nested": { "peer": "198.51.100.7:4433", "list": ["192.0.2.1", "kept"] },
        "state": "open",
    });
    let mut stated = made("t.state", 2_000, Some(id));
    stated.detail = serde_json::json!({ "from": "open", "to": "stopped" });
    put(&hub, &[own, stated, made("t.gone", 3_000, Some(gone))]);
    let body = hub
        .api("GET", "/api/v1/events", Some(&hub.admin), None)
        .json();
    let text = body.to_string();
    for address in ["203.0.113.9", "198.51.100.7", "192.0.2.1"] {
        assert!(!text.contains(address), "{address} shown: {text}");
    }
    let find = |kind: &str| {
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == kind)
            .unwrap_or_else(|| panic!("{kind} in {text}"))
            .clone()
    };
    let own = find("t.hub");
    assert_eq!(own["detail"]["label"], "laptop");
    assert_eq!(own["detail"]["state"], "open");
    assert_eq!(own["detail"]["nested"]["list"], serde_json::json!(["kept"]));
    assert_eq!(own["space_gone"], false);
    // A word that is not an address stays, whatever its name.
    let stated = find("t.state");
    assert_eq!(stated["detail"]["from"], "open");
    assert_eq!(stated["space"], "report");
    assert_eq!(stated["space_gone"], false);
    // A deleted space is told apart from the Hub's own events.
    let gone = find("t.gone");
    assert!(gone["space"].is_null());
    assert_eq!(gone["space_gone"], true);
}

/// An event of an account that was deleted is told apart from the Hub's own,
/// in the log of the server and in that of a space.
#[test]
fn an_event_of_a_deleted_account_says_so() {
    let hub = PlainHub::start("");
    let id = hub.add_space(
        "report",
        "admin",
        Visibility::Private,
        None,
        "static",
        plain_hub::T0 + 1,
    );
    hub.person("bob", "publisher");
    let bob = {
        use openseat_store::repo::UserRepo;
        let found = hub
            .runtime
            .block_on(hub.app.store.user_by_name("bob"))
            .unwrap();
        found.unwrap().id
    };
    put(
        &hub,
        &[
            made("t.own", 1_000, Some(id)),
            made("t.bob", 2_000, Some(id)).actor(bob, None),
            made("t.gone", 3_000, Some(id)).actor(UserId::new(), None),
        ],
    );
    for path in ["/api/v1/events", "/api/v1/spaces/report/events"] {
        let body = hub.api("GET", path, Some(&hub.admin), None).json();
        for (kind, actor, gone) in [
            ("t.own", None, false),
            ("t.bob", Some("bob"), false),
            ("t.gone", None, true),
        ] {
            let all = body["items"].as_array().unwrap();
            let event = all.iter().find(|e| e["kind"] == kind);
            let event = event.unwrap_or_else(|| panic!("{path}: no {kind}: {body}"));
            assert_eq!(event["actor"].as_str(), actor, "{path}: {event}");
            let said = event["actor_gone"].as_bool().unwrap_or(false);
            assert_eq!(said, gone, "{path}: {event}");
        }
    }
}
