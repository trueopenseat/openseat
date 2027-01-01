//! The role picker of an access rule.

use crate::browser::{drive, require_playwright, skipped};
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, input, role, rule};
use openseat_types::project::Visibility;
use serde_json::{Value, json};

#[test]
fn the_picker_disables_a_role_beyond_the_persons_own_and_says_why() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let owner = hub.person("pub-owner", "publisher");
    let manager = hub.person("pub-plain", "publisher");
    let reader = hub.person("mgr", "publisher");
    hub.person("vwr", "publisher");
    hub.add_space("sales", "pub-owner", Visibility::Private, None, "static", 1);
    let markup = "<img src=x onerror=\"window.__pwned=1\"><b>loud</b>";
    for (name, permissions, description) in [
        (
            "access-manager",
            &[
                "space.open",
                "space.logs.read",
                "space.deployments.read",
                "space.access.read",
                "space.access.manage",
            ][..],
            "Manages the access.",
        ),
        (
            "access-reader",
            &["space.open", "space.access.read"][..],
            "Reads the access.",
        ),
        (
            "log-reader",
            &["space.open", "space.logs.read", "space.deployments.read"][..],
            "Reads the logs.",
        ),
        (
            "deployer",
            &[
                "space.open",
                "space.deployments.read",
                "space.settings.read",
                "space.deploy",
            ][..],
            "Deploys.",
        ),
        ("loud", &["space.open"][..], markup),
    ] {
        role(
            &hub,
            "space",
            name,
            permissions,
            json!({"description": description}),
        );
    }
    rule(&hub, "sales", ("user", "pub-owner"), "owner");
    rule(&hub, "sales", ("user", "pub-plain"), "access-manager");
    rule(&hub, "sales", ("user", "mgr"), "access-reader");

    let mut given = input(
        &hub,
        &[
            ("manager", &manager.cookie),
            ("reader", &reader.cookie),
            ("owner", &owner.cookie),
        ],
    );
    given["space"] = json!("sales");
    given["user"] = json!("vwr");
    given["role"] = json!("log-reader");
    let seen = drive("roles_access.cjs", &given, String::new);
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();

    // The manager may give what they hold, and reads what they lack.
    let picker = &seen["manager_picker"];
    for may in ["log-reader", "access-reader", "access-manager", "loud"] {
        assert_eq!(picker[may]["disabled"], false, "{may}: {picker:#}");
        assert_eq!(picker[may]["why"], Value::Null, "{may}: {picker:#}");
    }
    for beyond in ["deployer", "owner", "viewer", "collaborator"] {
        assert_eq!(picker[beyond]["disabled"], true, "{beyond}: {picker:#}");
    }
    let why = |role: &str| picker[role]["why"].as_str().unwrap_or_default();
    assert!(why("deployer").contains("space.deploy"), "{picker:#}");
    assert!(
        !why("deployer").contains("space.deployments.read"),
        "{picker:#}"
    );
    assert!(why("owner").contains(" more."), "{picker:#}");
    // Nothing is marked from the start, and no role is no review.
    for (name, choice) in picker.as_object().unwrap() {
        assert_eq!(choice["checked"], false, "{name}: {picker:#}");
    }
    assert_eq!(seen["no_role_stays_here"], true, "{seen:#}");
    // A description that holds markup is text.
    assert!(
        picker["loud"]["label"].as_str().unwrap().contains(markup),
        "{picker:#}"
    );
    assert_eq!(seen["manager_images"], 0, "{seen:#}");
    assert_eq!(seen["manager_pwned"], false, "{seen:#}");

    // A rule beyond the manager has no button and says so; their own has both.
    let rules = &seen["manager_rules"];
    assert_eq!(rules["pub-owner"]["buttons"], json!([]), "{rules:#}");
    assert!(
        rules["pub-owner"]["last"]
            .as_str()
            .unwrap()
            .contains("holds more than you do"),
        "{rules:#}"
    );
    assert_eq!(
        rules["mgr"]["buttons"],
        json!(["Change the role", "Take away"]),
        "{rules:#}"
    );

    // Opening the space gives everyone the role `viewer`, which is beyond the
    // manager and not beyond the owner.
    // Each state is shown to both; what the person may not set says why.
    let opening = |key: &str, state: &str| seen[key][state].clone();
    for (key, disabled) in [("manager_opening", true), ("owner_opening", false)] {
        assert_eq!(opening(key, "private")["checked"], true, "{seen:#}");
        assert_eq!(opening(key, "private")["disabled"], false, "{seen:#}");
        for state in ["all_users", "public"] {
            let choice = opening(key, state);
            assert_eq!(choice["disabled"], disabled, "{key}: {seen:#}");
            assert_eq!(
                choice["label"]
                    .as_str()
                    .unwrap()
                    .contains("does not let you open it to all users or the public."),
                disabled,
                "{key}: {seen:#}"
            );
        }
    }

    // The role given: the review says it, and the list shows it.
    let review = text("give_review");
    assert!(
        review.contains("vwr") && review.contains("log-reader"),
        "{review}"
    );
    assert_eq!(
        seen["manager_rules_after"]["vwr"]["role"], "log-reader",
        "{seen:#}"
    );

    // Who only reads the access sees each rule and changes none.
    let rules = &seen["reader_rules"];
    assert_eq!(rules["vwr"]["role"], "log-reader", "{rules:#}");
    assert_eq!(rules["vwr"]["cells"], 3, "{rules:#}");
    assert_eq!(seen["reader_buttons"], json!([]), "{seen:#}");
    assert!(
        text("reader_text").contains("does not let you change this")
            && !text("reader_text").contains("Give a user or a group a role"),
        "{seen:#}"
    );

    // The owner may choose every role. The present one is marked, and the
    // button closes the picker again.
    let picker = seen["owner_picker"].as_object().unwrap();
    assert_eq!(picker.len(), 8, "{picker:#?}");
    for (name, choice) in picker {
        assert_eq!(choice["disabled"], false, "{name}: {picker:#?}");
    }
    assert_eq!(seen["owner_marked"], json!(["log-reader"]), "{seen:#}");
    assert_eq!(seen["owner_closed"], 0, "{seen:#}");
    assert_eq!(
        seen["owner_expanded"],
        json!(["false", "true", "false"]),
        "{seen:#}"
    );
    let review = text("change_review");
    assert!(
        review.contains("vwr") && review.contains("as owner"),
        "{review}"
    );
    assert_eq!(
        seen["owner_rules_after"]["vwr"]["role"], "owner",
        "{seen:#}"
    );
    let access = hub.api("GET", "/api/v1/spaces/sales/access", Some(&hub.admin), None);
    assert_eq!(access.status, 200, "{}", access.text());
    let access = access.json();
    let rules = access["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 4, "{access}");
    assert!(
        rules
            .iter()
            .any(|r| r["principal"] == "vwr" && r["role"] == "owner"),
        "{access}"
    );

    // Without the list of roles, the rules are still there.
    assert_eq!(seen["unread_rules"]["vwr"]["role"], "owner", "{seen:#}");
    assert_eq!(
        seen["unread_rules"]["vwr"]["buttons"],
        json!(["Take away"]),
        "{seen:#}"
    );
    assert!(
        text("unread_text").contains("the Hub's roles could not be read"),
        "{seen:#}"
    );
    assert_eq!(seen["unread_radios"], 0, "{seen:#}");
    // The one request the script itself stopped.
    complaints_are(
        &seen,
        vec!["Failed to load resource: net::ERR_FAILED".to_owned()],
    );
}
