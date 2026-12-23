//! Review of piece 5.2c2, Low 2 (C144): the status of each node of a space
//! (`nodes` in the space's API answer) is for collaborators and above. A
//! viewer of the space gets none, a collaborator and the owner do. Needs a
//! Hub that is a member with a heartbeat, so PostgreSQL; skipped on SQLite,
//! where the Hub is the one member and publishes nothing.

mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use openseat_store::model::SpaceRole;
use openseat_store::repo::MemberRepo;
use openseat_types::id::VersionId;
use openseat_types::project::Visibility;
use plain_hub::{PlainHub, T0};

fn nodes_seen(hub: &PlainHub, token: &str, space: &str) -> usize {
    let reply = hub.api("GET", &format!("/api/v1/spaces/{space}"), Some(token), None);
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["nodes"].as_array().map_or(0, Vec::len)
}

/// A token of the account that made `token`, with this entry.
fn entry_token(hub: &PlainHub, token: &str, entry: &str) -> String {
    let body = serde_json::json!({"label": "entries", "scopes": [entry]});
    let made = hub.api(
        "POST",
        "/api/v1/tokens",
        Some(token),
        Some(&body.to_string()),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    made.json()["value"].as_str().unwrap().to_owned()
}

/// How many nodes the answer of a change to the space's title names.
fn nodes_after_a_change(hub: &PlainHub, token: &str, space: &str) -> usize {
    let path = format!("/api/v1/spaces/{space}");
    let read = hub.api("GET", &path, Some(token), None);
    assert_eq!(read.status, 200, "{}", read.text());
    let revision = read.json()["revision"].to_string();
    let bearer = format!("Bearer {token}");
    let reply = common::http(
        hub.port,
        "PATCH",
        &hub.host(),
        &path,
        &[
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
            ("If-Match", revision.as_str()),
        ],
        Some(br#"{"title": "renamed"}"#),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["nodes"].as_array().map_or(0, Vec::len)
}

#[test]
fn the_status_of_each_node_is_for_collaborators_and_above() {
    if !common::on_postgres() {
        eprintln!("skipped: the nodes of a space need a heartbeat, which SQLite has none of");
        return;
    }
    let hub = PlainHub::start("");
    let owner = hub.person("olive", "publisher");
    let viewer = hub.person("vera", "viewer");
    let collaborator = hub.person("carl", "publisher");
    let space = hub.add_space(
        "shared-app",
        "olive",
        Visibility::Private,
        None,
        "fastapi",
        T0,
    );
    hub.grant_user(space, "vera", SpaceRole::Viewer);
    hub.grant_user(space, "carl", SpaceRole::Collaborator);
    let id = hub.app.holding.member().expect("a member").id();
    let published = serde_json::json!({
        "spaces": [{
            "space": space.to_string(),
            "versions": [[VersionId::new().to_string(), 1]],
            "free_slots": 2,
        }],
        "can_start": true,
    })
    .to_string();
    // The Hub's own heartbeat writes its row every few seconds; a look
    // that finds the row as written here is made within one beat. The
    // viewer is asked first and the collaborator after: when the
    // collaborator sees the node, the row held through the viewer's look.
    let mut checked = false;
    for _ in 0..20 {
        hub.runtime
            .block_on(hub.app.store.beat(&id, Some(&published)))
            .unwrap();
        let seen_by_viewer = nodes_seen(&hub, &viewer.token, "shared-app");
        let seen_by_collaborator = nodes_seen(&hub, &collaborator.token, "shared-app");
        if seen_by_collaborator > 0 {
            assert_eq!(seen_by_viewer, 0, "a viewer is not shown the nodes");
            assert_eq!(nodes_seen(&hub, &owner.token, "shared-app"), 1);
            assert_eq!(seen_by_collaborator, 1);
            // A token shows the nodes only where its scope reads the log.
            for (entry, seen) in [
                ("space.runs.read:shared-app", 0),
                ("space.logs.read:shared-app", 1),
            ] {
                let token = entry_token(&hub, &owner.token, entry);
                hub.runtime
                    .block_on(hub.app.store.beat(&id, Some(&published)))
                    .unwrap();
                assert_eq!(nodes_seen(&hub, &token, "shared-app"), seen, "{entry}");
            }
            // So does the answer of a change.
            for (entries, seen) in [("space.settings.edit:shared-app", 0), ("admin", 1)] {
                let token = if entries == "admin" {
                    owner.token.clone()
                } else {
                    entry_token(&hub, &owner.token, entries)
                };
                hub.runtime
                    .block_on(hub.app.store.beat(&id, Some(&published)))
                    .unwrap();
                let got = nodes_after_a_change(&hub, &token, "shared-app");
                assert_eq!(got, seen, "{entries}");
            }
            checked = true;
            break;
        }
    }
    assert!(checked, "the collaborator was never shown the node");
}
