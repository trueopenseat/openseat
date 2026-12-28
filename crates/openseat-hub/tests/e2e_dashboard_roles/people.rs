//! The server roles of accounts and groups.

use crate::browser::{drive, require_playwright, skipped};
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, input, role};
use serde_json::{Value, json};

/// The names of the roles a picker showed, sorted.
fn names(choices: &Value) -> Vec<&str> {
    let mut names: Vec<&str> = choices
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["role"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    names
}

/// The names of those that `state` (`disabled` or `checked`) is true of.
fn those<'a>(choices: &'a Value, state: &str) -> Vec<&'a str> {
    choices
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c[state] == true)
        .map(|c| c["role"].as_str().unwrap())
        .collect()
}

#[test]
fn an_administrator_and_an_account_manager_give_roles_from_the_hubs_list() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let admin = hub.admin_person();
    role(
        &hub,
        "server",
        "account-manager",
        &[
            "server.spaces.create",
            "server.users.read",
            "server.users.manage",
        ],
        json!({"description": "Creates and changes accounts.", "reach": "*"}),
    );
    let mgr = hub.person("mgr", "account-manager");
    hub.person("vwr", "viewer");
    hub.group("team", &["vwr"]);
    let seen = drive(
        "roles_people.cjs",
        &input(&hub, &[("admin", &admin.cookie), ("mgr", &mgr.cookie)]),
        String::new,
    );
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();

    // The picker lists every server role of the Hub, the custom one too, with
    // the present one marked. An administrator may give each of them.
    let all = ["account-manager", "admin", "publisher", "viewer"];
    let choices = &seen["admin_choices"];
    assert_eq!(names(choices), all, "{seen}");
    assert_eq!(those(choices, "checked"), ["viewer"], "{seen}");
    assert!(those(choices, "disabled").is_empty(), "{seen}");
    let review = text("user_review");
    assert!(
        review.contains("vwr") && review.contains("account-manager"),
        "{seen}"
    );
    let row = text("user_row");
    assert!(row.contains("account-manager"), "{seen}");
    assert!(!row.contains("through"), "{seen}");

    // A group: "No server role" first, and marked while it has none.
    let choices = &seen["group_choices"];
    assert_eq!(choices[0]["role"], "No server role", "{seen}");
    assert_eq!(choices.as_array().unwrap().len(), all.len() + 1, "{seen}");
    assert_eq!(those(choices, "checked"), ["No server role"], "{seen}");
    assert!(text("group_before").contains("None"), "{seen}");
    // `admin` for a group is the operator's to allow: the Hub's own words.
    assert!(
        text("refusal").contains("auth.groups_may_hold_admin"),
        "{seen}"
    );
    assert_eq!(seen["refused_here"], true, "{seen}");
    for key in ["group_review", "group_loss_review"] {
        let review = text(key);
        assert!(
            review.contains("team") && review.contains("publisher"),
            "{key}: {seen}"
        );
    }
    assert!(text("group_with").contains("publisher"), "{seen}");
    // The member keeps its own role, and has the group's under it.
    let member = text("member_row");
    assert!(member.contains("account-manager"), "{seen}");
    assert!(member.contains("publisher through team"), "{seen}");
    let after = text("group_after");
    assert!(
        after.contains("None") && !after.contains("publisher"),
        "{seen}"
    );
    assert!(!text("member_after").contains("through"), "{seen}");

    // An account manager: the users, and no other part of the administration.
    assert_eq!(seen["mgr_links"], json!(["Users"]), "{seen}");
    let choices = &seen["mgr_choices"];
    assert_eq!(names(choices), all, "{seen}");
    assert_eq!(those(choices, "disabled"), ["admin"], "{seen}");
    // The reason belongs to the button and names what is missing: 3 of the 18
    // server permissions are held, 3 are named.
    assert_eq!(seen["mgr_described"], "role-admin.why", "{seen}");
    let why = text("mgr_why");
    assert!(
        why.starts_with("This role can do more than you can: server.")
            && why.ends_with(" and 12 more."),
        "{seen}"
    );
    assert_eq!(seen["new_user_role"], "new-user-role-viewer", "{seen}");
    let review = text("create_review");
    assert!(
        review.contains("newcomer") && review.contains("viewer"),
        "{seen}"
    );
    assert!(text("new_row").contains("viewer"), "{seen}");

    // The one refused request is the group's `admin`.
    complaints_are(
        &seen,
        vec![
            "Failed to load resource: the server responded with a status of 400 (Bad Request)"
                .to_owned(),
        ],
    );
}
