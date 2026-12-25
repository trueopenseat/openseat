//! The parts of the server by the person's permissions.

use crate::browser::{drive, require_playwright, skipped};
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, input, role};
use serde_json::{Value, json};

#[test]
fn who_only_reads_the_status_sees_no_button_on_the_backends_and_the_nodes() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    for (name, permissions) in [
        ("status-reader", &["server.status.read"][..]),
        (
            "backend-manager",
            &["server.status.read", "server.backends.manage"][..],
        ),
        (
            "node-manager",
            &["server.status.read", "server.nodes.manage"][..],
        ),
    ] {
        role(&hub, "server", name, permissions, Value::Null);
    }
    hub.runtime.block_on(async {
        use openseat_store::conformance::integrations::integration;
        use openseat_store::repo::IntegrationRepo;
        let gh = integration("gh");
        hub.app.store.insert_integration(&gh).await.unwrap();
    });
    let reader = hub.person("vwr", "status-reader");
    let backends = hub.person("mgr", "backend-manager");
    let nodes = hub.person("adm2", "node-manager");
    let seen = drive(
        "roles_server.cjs",
        &input(
            &hub,
            &[
                ("reader", &reader.cookie),
                ("backends", &backends.cookie),
                ("nodes", &nodes.cookie),
                ("admin", &hub.admin_person().cookie),
            ],
        ),
        String::new,
    );

    let of_backends = ["Open", "Close", "Stop"].map(|b| json!(b));
    for (who, manages_backends, manages_nodes) in [
        ("reader", false, false),
        ("backends", true, false),
        ("nodes", false, true),
        ("admin", true, true),
    ] {
        let screens = &seen[who];
        let case = format!("{who}: {seen:#}");
        for (part, manages) in [("backends", manages_backends), ("nodes", manages_nodes)] {
            let screen = &screens[part];
            // The list itself is there for each of them.
            assert!(screen["rows"].as_u64().unwrap() > 0, "{case}");
            let headers = screen["headers"].as_array().unwrap();
            assert_eq!(headers.contains(&json!("Actions")), manages, "{case}");
        }
        let buttons = screens["backends"]["buttons"].as_array().unwrap();
        if manages_backends {
            assert_eq!(buttons[..3], of_backends, "{case}");
        } else {
            assert!(buttons.is_empty(), "{case}");
        }
        let (drains, deadline) = if manages_nodes {
            (json!(["Drain", "Drain"]), json!(["drain-deadline"]))
        } else {
            (json!([]), json!([]))
        };
        assert_eq!(screens["nodes"]["buttons"], drains, "{case}");
        assert_eq!(screens["nodes"]["fields"], deadline, "{case}");
    }

    let manage = seen["manage"].as_str().unwrap();
    assert!(
        manage.contains("names the spaces that use it, and counts those you cannot open."),
        "{manage}"
    );
    complaints_are(&seen, vec![]);
}
