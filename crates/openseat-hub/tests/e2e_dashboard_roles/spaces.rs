//! The parts and buttons of a space by the person's permissions.

use crate::browser::{drive, require_playwright, skipped};
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, cookie_aged, input, role, rule};
use openseat_types::project::Visibility;
use serde_json::{Value, json};

/// Two versions of a space, the second serving.
fn two_versions(hub: &PlainHub, space: openseat_types::id::SpaceId) {
    use openseat_store::conformance::{bundle, version};
    use openseat_store::repo::{BackendRepo, DeploymentRepo, SpaceRepo};
    hub.runtime.block_on(async {
        let store = &hub.app.store;
        let mut row = store.space(space).await.unwrap().unwrap();
        let bundle = bundle(&row, &"a".repeat(64));
        store.insert_bundle(&bundle).await.unwrap();
        for _ in 0..2 {
            let mut made = version(&bundle);
            made.backend = Some("testing".to_owned());
            store.insert_version(&made).await.unwrap();
            row.active_version_id = Some(made.id);
        }
        store.update_space(&row).await.unwrap();
        store.record_space_backend(space, "testing").await.unwrap();
    });
}

/// Three jobs that `pub-owner` can deploy to: one with nothing connected, one
/// with `gh` connected for viewers, and one of a galaxy of theirs.
fn jobs(hub: &PlainHub) {
    use openseat_store::model::{Attachment, Owner, SpaceKind};
    use openseat_store::repo::{IntegrationRepo, SpaceRepo, UserRepo};
    use openseat_types::api::hub_socket::AttachedAs;
    for name in ["nightly", "hourly", "shared-job"] {
        let id = hub.add_space(name, "pub-owner", Visibility::Private, None, "script", 1);
        hub.runtime.block_on(async {
            let store = &hub.app.store;
            let mut row = store.space(id).await.unwrap().unwrap();
            row.kind = SpaceKind::Job;
            store.update_space(&row).await.unwrap();
            if name == "hourly" {
                let owner = store.user_by_name("pub-owner").await.unwrap().unwrap();
                let gh = store.integration_by_name("gh").await.unwrap().unwrap();
                let attachment = Attachment {
                    space_id: id,
                    integration_id: gh.id,
                    attached_as: AttachedAs::Viewer,
                    attached_by: owner.id,
                    attached_at: crate::plain_hub::T0,
                };
                store
                    .put_attachment(&attachment, Owner::User(owner.id))
                    .await
                    .unwrap();
            }
        });
    }
    for (path, body) in [
        (
            "/api/v1/galaxies",
            json!({"name": "analytics", "title": "Analytics", "owner": "pub-owner"}),
        ),
        (
            "/api/v1/galaxies/analytics/spaces/shared-job/adopt",
            json!({}),
        ),
    ] {
        let made = hub.api("POST", path, Some(&hub.admin), Some(&body.to_string()));
        assert!(made.status < 300, "{path}: {}", made.text());
    }
}

fn holds(list: &Value, word: &str) -> bool {
    list.as_array().unwrap().iter().any(|v| v == word)
}

fn says(screen: &Value, words: &str) -> bool {
    screen["text"].as_str().unwrap().contains(words)
}

#[test]
fn a_log_reader_sees_no_deploy_and_a_secrets_editor_sees_its_button() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let owner = hub.person("pub-owner", "publisher");
    // The server role `viewer` would reach no more than opening a space, so
    // the three who hold a rule are publishers.
    let reader = hub.person("vwr", "publisher");
    let secrets = hub.person("pub-plain", "publisher");
    let deployer = hub.person("mgr", "publisher");
    // Owns a space, and a server role that reaches no `space.deploy` in it.
    role(
        &hub,
        "space",
        "settings-reader",
        &["space.open", "space.settings.read"],
        Value::Null,
    );
    role(
        &hub,
        "server",
        "bounded",
        &[],
        json!({"reach": "settings-reader"}),
    );
    let bounded = hub.person("adm2", "bounded");
    hub.add_space("own", "adm2", Visibility::Private, None, "static", 1);
    let sales = hub.add_space(
        "sales",
        "pub-owner",
        Visibility::Private,
        None,
        "fastapi",
        1,
    );
    two_versions(&hub, sales);
    hub.runtime
        .block_on(async {
            use openseat_store::conformance::integrations::integration;
            use openseat_store::repo::IntegrationRepo;
            hub.app.store.insert_integration(&integration("gh")).await
        })
        .unwrap();
    jobs(&hub);
    let roles: [(&str, &[&str]); 3] = [
        (
            "log-reader",
            &["space.open", "space.logs.read", "space.deployments.read"],
        ),
        (
            "secrets-editor",
            &["space.open", "space.settings.read", "space.secrets.edit"],
        ),
        (
            "deployer",
            &[
                "space.open",
                "space.deployments.read",
                "space.settings.read",
                "space.deploy",
            ],
        ),
    ];
    for (name, permissions) in roles {
        role(&hub, "space", name, permissions, Value::Null);
    }
    rule(&hub, "sales", ("user", "vwr"), "log-reader");
    rule(&hub, "sales", ("user", "pub-plain"), "secrets-editor");
    rule(&hub, "sales", ("user", "mgr"), "deployer");
    let mut given = input(
        &hub,
        &[
            ("reader", &reader.cookie),
            ("secrets", &secrets.cookie),
            ("deployer", &deployer.cookie),
            ("owner", &owner.cookie),
            ("bounded", &bounded.cookie),
            ("old_admin", &cookie_aged(&hub, "admin", 20)),
            ("admin", &hub.admin_person().cookie),
        ],
    );
    given["space"] = json!("sales");
    given["own"] = json!("own");
    let seen = drive("roles_spaces.cjs", &given, String::new);

    // The log reader: four screens, and no button on any.
    let reader = &seen["reader"];
    assert_eq!(
        reader["screens"],
        json!(["Status", "Versions", "Deployments", "Logs"]),
        "{seen:#}"
    );
    assert_eq!(
        reader["parts"],
        json!(["Overview", "Deploys", "Logs"]),
        "{seen:#}"
    );
    for screen in ["status", "versions", "deployments"] {
        assert_eq!(reader[screen]["buttons"], json!([]), "{screen}: {seen:#}");
        assert!(!says(&reader[screen], "openseat "), "{screen}: {seen:#}");
    }
    assert!(says(&reader["status"], "By permissions"), "{seen:#}");
    assert!(
        holds(&reader["status"]["links"], "Open the log"),
        "{seen:#}"
    );

    // The secrets editor: its own form, and no other.
    let secrets = &seen["secrets"];
    assert_eq!(
        secrets["screens"],
        json!([
            "Status",
            "Source",
            "Settings",
            "Secrets",
            "Integrations",
            "Mail",
            "Notifications"
        ]),
        "{seen:#}"
    );
    assert_eq!(
        secrets["secrets"]["buttons"],
        json!(["Review the change"]),
        "{seen:#}"
    );
    assert_eq!(
        secrets["secrets"]["forms"],
        json!(["Set a secret"]),
        "{seen:#}"
    );
    for (screen, words) in [
        ("status", "does not let you see its instances."),
        ("settings", "does not let you change the settings."),
        ("mail", "does not let you change its mail settings."),
    ] {
        assert_eq!(secrets[screen]["buttons"], json!([]), "{screen}: {seen:#}");
        assert!(says(&secrets[screen], words), "{screen}: {seen:#}");
    }

    // The deployer: rolls back, and sets no secret and no setting.
    let deployer = &seen["deployer"];
    assert_eq!(
        deployer["screens"],
        json!([
            "Status",
            "Versions",
            "Deployments",
            "Source",
            "Settings",
            "Secrets",
            "Integrations",
            "Mail",
            "Notifications"
        ]),
        "{seen:#}"
    );
    assert_eq!(
        deployer["versions"]["buttons"],
        json!(["Roll back"]),
        "{seen:#}"
    );
    let review = seen["rollback_review"].as_str().unwrap();
    assert!(review.contains("sales"), "{seen:#}");
    for (screen, words) in [
        ("settings", "does not let you change the settings."),
        ("secrets", "does not let you change the secrets."),
    ] {
        assert_eq!(deployer[screen]["buttons"], json!([]), "{screen}: {seen:#}");
        assert_eq!(deployer[screen]["forms"], json!([]), "{screen}: {seen:#}");
        assert!(says(&deployer[screen], words), "{screen}: {seen:#}");
    }

    // The owner, and an administrator after a fresh sign-in: every screen of a
    // service and every button. Attaching an integration is for the owner in
    // person.
    let changes = [
        ("versions", "Roll back"),
        ("settings", "Review the change"),
        ("secrets", "Review the change"),
        ("access", "Save"),
        ("addresses", "Review adding the alias"),
        ("mail", "Review the change"),
    ];
    for who in ["owner", "admin"] {
        assert_eq!(
            seen[who]["screens"],
            json!([
                "Status",
                "Versions",
                "Deployments",
                "Source",
                "Logs",
                "Access",
                "Addresses",
                "Settings",
                "Secrets",
                "Integrations",
                "Mail",
                "Notifications"
            ]),
            "{who}: {seen:#}"
        );
        for (screen, button) in changes {
            assert!(
                holds(&seen[who][screen]["buttons"], button),
                "{who}, {screen}: {seen:#}"
            );
        }
    }
    let attach = "Connect";
    assert!(
        holds(&seen["owner"]["integrations"]["buttons"], attach),
        "{seen:#}"
    );
    assert_eq!(
        seen["admin"]["integrations"]["buttons"],
        json!([]),
        "{seen:#}"
    );
    // A job has no viewer: its owner connects their own account, and is told
    // before the click what that approves.
    let jobs = &seen["jobs"];
    let nightly = &jobs["nightly"];
    assert_eq!(nightly["buttons"], json!(["Connect"]), "{seen:#}");
    for words in [
        "The owner's, in the runs of this job",
        "Connecting it approves the state of the space that you see now.",
        "Not connected",
    ] {
        assert!(says(nightly, words), "{words}: {seen:#}");
    }
    let review = seen["job_review"].as_str().unwrap();
    assert!(
        review.contains("nightly") && review.contains("owner"),
        "{seen:#}"
    );
    // One connected for viewers stays, and can be disconnected.
    let hourly = &jobs["hourly"];
    assert_eq!(hourly["buttons"], json!(["Disconnect"]), "{seen:#}");
    for words in ["Each viewer's own", "its runs get no token this way."] {
        assert!(says(hourly, words), "{words}: {seen:#}");
    }
    // In a galaxy nobody is the owner, so nothing can be connected, and no
    // administrator could do it.
    let shared = &jobs["shared-job"];
    assert_eq!(shared["buttons"], json!([]), "{seen:#}");
    assert!(
        says(shared, "so it can only use a shared account.")
            && !says(shared, "An administrator of the Hub connects it."),
        "{seen:#}"
    );

    // The Hub asks the owner for `space.deploy` too, to prepare the review.
    let bounded = &seen["bounded"]["integrations"];
    assert_eq!(bounded["buttons"], json!([]), "{seen:#}");
    assert_eq!(bounded["forms"], json!([]), "{seen:#}");
    assert!(
        says(
            bounded,
            "does not let you connect or disconnect an integration."
        ),
        "{seen:#}"
    );

    // The administrator with an old sign-in: the Hub refuses the space, and the
    // page offers the sign-in and nothing of the space.
    let old = &seen["old_admin"];
    assert_eq!(old["parts"], json!([]), "{seen:#}");
    assert_eq!(old["buttons"], json!(["Sign in again"]), "{seen:#}");
    assert!(says(old, "auth.fresh_signin_required"), "{seen:#}");

    // Nobody else was shown a screen that asks for what the Hub refuses.
    complaints_are(&seen, vec![]);
}
