//! The Roles screens.

use crate::browser::{drive, require_playwright, skipped};
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, cookie_aged, input};
use openseat_types::project::Visibility;
use serde_json::{Value, json};

/// The rows of a list as the script read them, by the name in the first cell.
/// A name that more than one kind has is there once for each.
fn rows_of<'a>(seen: &'a Value, key: &str, name: &str) -> Vec<&'a Vec<Value>> {
    seen[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row.as_array().unwrap())
        .filter(|row| row[0] == name)
        .collect()
}

#[test]
fn an_administrator_makes_changes_and_deletes_a_role_by_reviews() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    hub.person("pub-owner", "publisher");
    let plain = hub.person("pub-plain", "publisher");
    hub.add_space("sales", "pub-owner", Visibility::Private, None, "static", 1);
    // The administrator's session signed in twenty minutes ago.
    let old = cookie_aged(&hub, "admin", 20);
    let mut given = input(&hub, &[("admin", &old), ("pub-plain", &plain.cookie)]);
    given["token"] = json!(hub.admin);
    given["space"] = json!("sales");
    let seen = drive("roles_roles.cjs", &given, String::new);
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();
    let holds = |key: &str, words: &[&str]| {
        for word in words {
            assert!(text(key).contains(word), "{key} lacks `{word}`: {seen:#}");
        }
    };

    // An old sign-in: the ten seeded roles, not who holds them, and the offer.
    assert_eq!(seen["old_rows"].as_array().unwrap().len(), 10, "{seen:#}");
    for (name, times) in [
        ("admin", 2),
        ("publisher", 2),
        ("viewer", 2),
        ("collaborator", 1),
        ("owner", 2),
        ("member", 1),
    ] {
        let rows = rows_of(&seen, "old_rows", name);
        assert_eq!(rows.len(), times, "{name}: {seen:#}");
        for row in rows {
            assert_eq!(row.len(), 3, "{name}: {seen:#}");
            assert_eq!(row[2], "Seeded", "{name}: {seen:#}");
        }
    }
    let headers = seen["old_headers"].as_array().unwrap();
    assert!(!headers.contains(&json!("Held by")), "{seen:#}");
    holds("old_view", &["Sign in again to see who holds each role."]);
    // After the sign-in the browser is on the list again, with the holders.
    assert_eq!(seen["fresh_hash"], "#/admin/roles", "{seen:#}");
    assert_eq!(seen["fresh_buttons"], 0, "{seen:#}");
    let admin = rows_of(&seen, "fresh_rows", "admin");
    assert_eq!(admin[0][3], "1 account", "{seen:#}");
    let publisher = rows_of(&seen, "fresh_rows", "publisher");
    assert_eq!(publisher[0][3], "2 accounts", "{seen:#}");

    // A locked role has no form. A seeded one keeps its name and stays.
    holds("locked_view", &["Everything; cannot be changed."]);
    assert_eq!(seen["locked_parts"], 0, "{seen:#}");
    assert_eq!(seen["seeded_parts"], json!(["Edit", "Copy"]), "{seen:#}");
    assert_eq!(seen["seeded_name_fields"], 0, "{seen:#}");
    holds(
        "seeded_edit",
        &["A seeded role keeps its name.", "openseat admin roles edit"],
    );

    // A new space role. `space.open` is part of it and cannot be left out.
    assert_eq!(seen["open_box"][0], true, "{seen:#}");
    assert_eq!(seen["open_box"][1], true, "{seen:#}");
    let why = seen["open_box"][2].as_str().unwrap();
    assert!(why.contains("Every space role holds it."), "{seen:#}");
    holds("bad_name", &["role.invalid"]);
    holds("create_review", &["deployer", "space.deploy"]);
    assert_eq!(seen["create_review_back"], "#/admin/roles", "{seen:#}");
    let made = &seen["made"];
    assert_eq!(made["description"], "Deploys.", "{seen:#}");
    let first = json!(["space.deploy", "space.deployments.read", "space.open"]);
    assert_eq!(made["permissions"], first, "{seen:#}");
    let row = rows_of(&seen, "made_rows", "deployer");
    assert_eq!(row.len(), 1, "{seen:#}");
    assert_eq!(row[0][2], "Yours", "{seen:#}");
    assert_eq!(row[0][3], "Nobody", "{seen:#}");

    // A server role: the permission of roles is not to be had, the reach may be
    // any space role, and the every-space role one that only reads.
    assert_eq!(seen["reserved_box"][0], false, "{seen:#}");
    assert_eq!(seen["reserved_box"][1], true, "{seen:#}");
    let why = seen["reserved_box"][2].as_str().unwrap();
    assert!(why.contains("Only the role admin holds it."), "{seen:#}");
    let reaches = seen["reaches"].as_array().unwrap();
    for id in ["role-reach-*", "role-reach-owner", "role-reach-deployer"] {
        assert!(reaches.contains(&json!(id)), "{id}: {seen:#}");
    }
    assert_eq!(
        seen["every_spaces"],
        json!(["role-every-", "role-every-viewer"]),
        "{seen:#}"
    );
    assert_eq!(seen["server_made"]["reach"], "*", "{seen:#}");
    assert_eq!(seen["server_made"]["every_space"], "viewer", "{seen:#}");
    holds("server_view", &["Everything", "server.users.manage"]);
    let cleared = &seen["server_cleared"];
    assert!(cleared.get("every_space").is_none(), "{seen:#}");
    assert_eq!(cleared["reach"], "*", "{seen:#}");
    let kept = &seen["server_made"]["permissions"];
    assert_eq!(&cleared["permissions"], kept, "{seen:#}");

    // CUJ-R4: the edit says what the role gains and whom it reaches.
    holds(
        "held_view",
        &[
            "1 rule in 1 space, 2 tokens",
            "ci-one of pub-owner",
            "<b>ci-two</b> of pub-owner",
        ],
    );
    holds("no_change", &["request.invalid"]);
    holds(
        "edit_review",
        &[
            "It gains space.secrets.edit",
            "Set and delete the secrets of the space.",
            "1 space",
            "2 tokens follow it",
            "ci-one",
            "ci-two",
        ],
    );
    assert_eq!(
        seen["edit_review_back"], "#/admin/roles/space/deployer",
        "{seen:#}"
    );
    holds(
        "edited_view",
        &["space.secrets.edit", "2 tokens", "ci-one", "ci-two"],
    );
    let second = json!([
        "space.deploy",
        "space.deployments.read",
        "space.open",
        "space.secrets.edit"
    ]);
    assert_eq!(seen["edited"]["permissions"], second, "{seen:#}");

    // The role changed while its form was open: nothing is made.
    holds("too_late", &["conflict.revision"]);
    let after = &seen["after_too_late"];
    assert_eq!(after["permissions"], second, "{seen:#}");
    assert_eq!(after["revision"], seen["behind"]["revision"], "{seen:#}");
    // Markup in a description and in a token's label is text.
    holds("markup_view", &["<img src=x onerror=", "<b>ci-two</b>"]);
    assert_eq!(seen["markup_images"], 0, "{seen:#}");
    assert_eq!(seen["pwned"], false, "{seen:#}");

    // Another name comes back to the list, not to a page that is gone.
    assert_eq!(seen["rename_review_back"], "#/admin/roles", "{seen:#}");
    let row = rows_of(&seen, "renamed_rows", "releaser");
    assert_eq!(row.len(), 1, "{seen:#}");
    assert_eq!(row[0][3], "1 rule in 1 space, 2 tokens", "{seen:#}");
    assert!(
        rows_of(&seen, "renamed_rows", "deployer").is_empty(),
        "{seen:#}"
    );

    // A role that a server role names goes with nothing in its place either.
    holds(
        "named_view",
        &["first change or delete the server roles that name it: auditor."],
    );
    assert_eq!(seen["named_parts"], json!(["Edit", "Copy"]), "{seen:#}");

    // A held role goes only with another one in its place, never itself. The
    // review says what the holders gain and lose by it.
    let moves = seen["moves"].as_array().unwrap();
    assert!(moves.contains(&json!("role-move-viewer")), "{seen:#}");
    assert!(!moves.contains(&json!("role-move-releaser")), "{seen:#}");
    holds("in_use", &["role.in_use"]);
    assert_eq!(seen["delete_review_back"], "#/admin/roles", "{seen:#}");
    assert!(
        rows_of(&seen, "deleted_rows", "releaser").is_empty(),
        "{seen:#}"
    );
    let rules = seen["access_after"].as_array().unwrap();
    let moved = rules.iter().find(|r| r["principal"] == "pub-plain");
    assert_eq!(moved.unwrap()["role"], "viewer", "{seen:#}");
    holds(
        "delete_review",
        &[
            "The space role viewer takes its place",
            "They gain space.runs.read",
            "They lose space.deploy:",
            "These 2 tokens are revoked",
        ],
    );
    assert_eq!(seen["free_moves"], 0, "{seen:#}");
    holds(
        "widen_review",
        &[
            "They gain server.groups.manage",
            "Their reach changes from the space role owner to every space role.",
            "becomes an administrator.",
        ],
    );
    assert_eq!(seen["widened"], "admin", "{seen:#}");

    // A role that is not there: the Hub's refusal, and the way back.
    holds("missing_view", &["request.not_found", "All roles"]);
    assert!(
        seen["overflow_at_320"].as_i64().unwrap() <= 0,
        "{}",
        seen["overflow_at_320"]
    );
    // A publisher is shown no part of it, and nothing is asked of the Hub.
    assert_eq!(seen["other_links"], 0, "{seen:#}");
    assert_eq!(seen["other_requests"], json!([]), "{seen:#}");

    let refused = |status: &str| {
        format!("Failed to load resource: the server responded with a status of {status}")
    };
    complaints_are(
        &seen,
        vec![
            // The name, and the change of nothing.
            refused("400 (Bad Request)"),
            refused("400 (Bad Request)"),
            // The revision, and the role that is held.
            refused("409 (Conflict)"),
            refused("409 (Conflict)"),
            // The role that is not there.
            refused("404 (Not Found)"),
        ],
    );
}

#[test]
fn an_administrator_makes_copies_changes_and_deletes_a_galaxy_role_by_reviews() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    hub.person("pub-owner", "publisher");
    let plain = hub.person("pub-plain", "publisher");
    let opens = ["space.open", "space.runs.read"];
    crate::role(&hub, "space", "helper", &opens, Value::Null);
    let galaxy = json!({"name": "analytics", "owner": "pub-plain"}).to_string();
    let made = hub.api("POST", "/api/v1/galaxies", Some(&hub.admin), Some(&galaxy));
    assert_eq!(made.status, 201, "{}", made.text());
    let admin = hub.cookie_of("admin");
    let mut given = input(&hub, &[("admin", &admin), ("pub-plain", &plain.cookie)]);
    given["token"] = json!(hub.admin);
    given["galaxy"] = json!("analytics");
    let seen = drive("roles_roles.cjs", &given, String::new);
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();
    let holds = |key: &str, words: &[&str]| {
        for word in words {
            assert!(text(key).contains(word), "{key} lacks `{word}`: {seen:#}");
        }
    };

    // The list has the third kind, with who holds each.
    let titles = json!(["Server roles", "Space roles", "Galaxy roles"]);
    assert_eq!(seen["titles"], titles, "{seen:#}");
    let member = rows_of(&seen, "rows", "member");
    assert_eq!(member[0][2], "Seeded", "{seen:#}");
    let owners = rows_of(&seen, "rows", "owner");
    let held: Vec<&Value> = owners.iter().map(|row| &row[3]).collect();
    assert!(held.contains(&&json!("1 member in 1 galaxy")), "{seen:#}");

    // The form has the permissions of a galaxy alone, `galaxy.open` fixed, and
    // every space role to give, or none.
    assert_eq!(seen["open_box"][0], true, "{seen:#}");
    assert_eq!(seen["open_box"][1], true, "{seen:#}");
    let why = seen["open_box"][2].as_str().unwrap();
    assert!(why.contains("Every galaxy role holds it."), "{seen:#}");
    let boxes = seen["boxes"].as_array().unwrap();
    assert!(boxes.contains(&json!("galaxy.members.manage")), "{seen:#}");
    let of_galaxies = |b: &Value| b.as_str().unwrap().starts_with("galaxy.");
    assert!(boxes.iter().all(of_galaxies), "{seen:#}");
    let gives = seen["gives"].as_array().unwrap();
    assert!(gives.contains(&json!(["role-gives-", true])), "{seen:#}");
    for name in ["owner", "viewer", "helper"] {
        let choice = json!([format!("role-gives-{name}"), false]);
        assert!(gives.contains(&choice), "{name}: {seen:#}");
    }
    holds("bad_name", &["role.invalid"]);
    holds(
        "create_review",
        &[
            "The galaxy role keeper is created.",
            "It gives the space role helper in every space of the galaxy",
        ],
    );
    let made = &seen["made"];
    assert_eq!(made["description"], "Keeps the volumes.", "{seen:#}");
    let first = json!(["galaxy.events.read", "galaxy.open"]);
    assert_eq!(made["permissions"], first, "{seen:#}");
    assert_eq!(made["space_role"], "helper", "{seen:#}");
    let row = rows_of(&seen, "made_rows", "keeper");
    assert_eq!(
        (&row[0][2], &row[0][3]),
        (&json!("Yours"), &json!("Nobody"))
    );

    // The space role it gives says so, and cannot be deleted.
    holds(
        "given_view",
        &["first change or delete the galaxy roles that give it: keeper."],
    );
    assert_eq!(seen["given_parts"], json!(["Edit", "Copy"]), "{seen:#}");

    holds(
        "held_view",
        &[
            "Role in every space of the galaxy",
            "helper",
            "1 member in 1 galaxy",
            "galaxy.events.read",
        ],
    );
    holds(
        "edit_review",
        &[
            "It gains galaxy.volumes.manage",
            "It reaches 1 member in 1 galaxy.",
        ],
    );
    // The form begins with the space role that the role gives now.
    assert_eq!(seen["edit_gives"], json!(["role-gives-helper"]), "{seen:#}");
    let back = "#/admin/roles/galaxy/keeper";
    assert_eq!(seen["edit_review_back"], back, "{seen:#}");
    let edited = &seen["edited"];
    assert!(edited.get("space_role").is_none(), "{seen:#}");
    let second = json!(["galaxy.events.read", "galaxy.open", "galaxy.volumes.manage"]);
    assert_eq!(edited["permissions"], second, "{seen:#}");
    assert_eq!(edited["description"], "Keeps the volumes.", "{seen:#}");
    holds("edited_view", &["galaxy.volumes.manage", "None"]);

    // A copy has its own name and what the role had, but for what is changed.
    assert_eq!(seen["copy_name"], "", "{seen:#}");
    assert_eq!(seen["same_ids"], json!([]), "{seen:#}");
    let copied = &seen["copied"];
    let third = json!(["galaxy.open", "galaxy.volumes.manage"]);
    assert_eq!(copied["permissions"], third, "{seen:#}");
    assert_eq!(copied["description"], "Keeps the volumes.", "{seen:#}");
    assert_eq!(copied["space_role"], "viewer", "{seen:#}");
    for key in ["permissions", "reach", "every_space", "description"] {
        let (copy, of) = (&seen["server_copied"][key], &seen["publisher"][key]);
        assert_eq!(copy, of, "{key}: {seen:#}");
    }

    // Held, it goes only with another galaxy role in its place.
    assert!(!text("delete_part").contains("tokens"), "{seen:#}");
    let moves = seen["moves"].as_array().unwrap();
    assert!(moves.contains(&json!("role-move-member")), "{seen:#}");
    for other in ["keeper", "viewer", "helper"] {
        let id = json!(format!("role-move-{other}"));
        assert!(!moves.contains(&id), "{other}: {seen:#}");
    }
    holds("in_use", &["role.in_use"]);
    holds(
        "delete_review",
        &[
            "The galaxy role member takes its place",
            "They lose galaxy.volumes.manage",
        ],
    );
    let gone = rows_of(&seen, "deleted_rows", "keeper");
    assert!(gone.is_empty(), "{seen:#}");
    let members = seen["members"].as_array().unwrap();
    let moved = members.iter().find(|m| m["name"] == "pub-owner");
    assert_eq!(moved.unwrap()["role"], "member", "{seen:#}");
    assert_eq!(seen["free_moves"], 0, "{seen:#}");
    let free = json!(["Edit", "Copy", "Delete"]);
    assert_eq!(seen["free_parts"], free, "{seen:#}");
    assert_eq!(seen["locked_parts"], 0, "{seen:#}");
    assert!(seen["overflow_at_320"].as_i64().unwrap() <= 0, "{seen:#}");

    // The owner of a galaxy may not: no page here, and the Hub refuses too.
    assert_eq!(seen["other_links"], 0, "{seen:#}");
    assert_eq!(seen["other_requests"], json!([]), "{seen:#}");
    let mine = json!({"kind": "galaxy", "name": "mine", "permissions": ["galaxy.open"]});
    let refused = hub.api(
        "POST",
        "/api/v1/roles",
        Some(&plain.token),
        Some(&mine.to_string()),
    );
    assert_eq!(refused.status, 403, "{}", refused.text());

    let refused = |status: &str| {
        format!("Failed to load resource: the server responded with a status of {status}")
    };
    complaints_are(
        &seen,
        vec![refused("400 (Bad Request)"), refused("409 (Conflict)")],
    );
}
