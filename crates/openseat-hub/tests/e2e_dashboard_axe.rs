//! The dashboard's screens checked by axe-core in Chromium (FE-P1, K9): the
//! rules of WCAG 2.0 A and AA, 2.1 A and AA, and 2.2 AA, in both colour schemes,
//! at 320 and at 1280 pixels, with no sideways scroll.
//!
//! It runs only with `OPENSEAT_TEST_AXE=1`, so that the full `ci` run does not
//! grow; the weekly job `axe` of `.github/workflows/browsers.yml` sets it.
//! Needs `npm ci --ignore-scripts` in `tests/browser/` (axe is a tool of the
//! tests; nothing of it is served or shipped), and Node with Playwright and its
//! Chromium, as the other browser tests do.

#[path = "common/browser.rs"]
mod browser;
mod common;
#[path = "common/galaxy_volumes.rs"]
mod galaxy_volumes;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use browser::{drive, require_playwright};
use openseat_types::project::Visibility;
use plain_hub::PlainHub;
use serde_json::json;

const ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.localhost\"\n";

/// A finding that is accepted, each with the reason in words: the rule's id,
/// the address (as the script names it) and why it stays. It starts empty and a
/// row is a decision, not a shortcut.
const EXCEPTIONS: &[(&str, &str, &str)] = &[];

#[test]
fn axe_finds_nothing_on_any_screen_in_both_schemes_at_320_and_1280_pixels() {
    if std::env::var("OPENSEAT_TEST_AXE").as_deref() != Ok("1") {
        eprintln!("SKIPPED: set OPENSEAT_TEST_AXE=1 to run axe over the dashboard's screens");
        return;
    }
    require_playwright();
    let hub = PlainHub::start(&format!("{ON}{}", galaxy_volumes::ROOM));
    let admin = hub.person("alice", "admin");
    let reader = hub.person("bob", "viewer");
    let id = hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    hub.runtime.block_on(async {
        use openseat_store::conformance::runs::run;
        use openseat_store::conformance::{bundle, deployment, version};
        use openseat_store::model::{AccessRule, Owner, Principal, Space, SpaceKind, SpaceRole};
        use openseat_store::repo::{
            AccessRepo, DeploymentRepo, IntegrationRepo, RunRepo, SpaceRepo, UserRepo,
        };
        use openseat_types::api::runs::RunState;
        use openseat_types::id::SpaceId;
        use openseat_types::plan::{
            CheckedBinary, EnvironmentPlan, JobMark, JobPlan, PLAN_VERSION, RunPlan, VersionPlan,
            Workdir,
        };
        use openseat_types::settings::SpaceSettings;
        let owner = hub.app.store.user_by_name("alice").await.unwrap().unwrap();
        // An integration, so that the Integrations screen has a row to manage.
        hub.app
            .store
            .insert_integration(&openseat_store::conformance::integrations::integration(
                "gh",
            ))
            .await
            .unwrap();
        // The service: a version and a deployment, so that its tables have rows.
        let service = hub.app.store.space(id).await.unwrap().unwrap();
        let bundle_of = bundle(&service, &"a".repeat(64));
        hub.app.store.insert_bundle(&bundle_of).await.unwrap();
        hub.app
            .store
            .insert_version(&version(&bundle_of))
            .await
            .unwrap();
        // And one that serves, whose program was uploaded: its marker in the
        // table of versions, and the words on the Overview (RS7).
        let mut uploaded = version(&bundle_of);
        uploaded.interpreter_version = Some(String::new());
        let VersionPlan::Service(plan) = &mut uploaded.plan else {
            panic!("not the plan of a service");
        };
        plan.environment = EnvironmentPlan::PrebuiltBinary {
            path: "dist/hello".to_owned(),
            checked: Some(CheckedBinary {
                sha256: "0123456789abcdef".repeat(4),
                size: 6_501_171,
                arch: "x86_64".to_owned(),
                linking: "static".to_owned(),
                glibc: None,
            }),
        };
        hub.app.store.insert_version(&uploaded).await.unwrap();
        let mut service = hub.app.store.space(id).await.unwrap().unwrap();
        service.active_version_id = Some(uploaded.id);
        hub.app.store.update_space(&service).await.unwrap();
        hub.app
            .store
            .lock_space(&deployment(&bundle_of, &owner))
            .await
            .unwrap();
        // The job: a plan that makes the space a job, and a run that succeeded.
        let mut space = Space {
            id: SpaceId::new(),
            created_at: plain_hub::T0,
            updated_at: plain_hub::T0 + 1,
            revision: 1,
            name: "weekly".parse().unwrap(),
            content_type: "script".to_owned(),
            kind: SpaceKind::Job,
            title: None,
            external: None,
            owner: Owner::User(owner.id),
            visibility: Visibility::Private,
            settings: SpaceSettings::default(),
            active_version_id: None,
            secrets_revision: 0,
            node_id: "node-1".to_owned(),
            backend: None,
        };
        hub.app.store.insert_space(&space).await.unwrap();
        hub.app
            .store
            .put_access_rule(&AccessRule {
                created_at: plain_hub::T0,
                space_id: space.id,
                principal: Principal::User(owner.id),
                role: SpaceRole::Owner,
                galaxy_bound: false,
            })
            .await
            .unwrap();
        let job_bundle = bundle(&space, &"b".repeat(64));
        hub.app.store.insert_bundle(&job_bundle).await.unwrap();
        let mut made = version(&job_bundle);
        made.plan = VersionPlan::Job(JobPlan {
            kind: JobMark::Job,
            plan_version: PLAN_VERSION,
            environment: None,
            run: RunPlan {
                command: vec!["true".to_owned()],
                env: Default::default(),
                workdir: Workdir::default(),
                loopback: false,
            },
            outputs: None,
            run_on_deploy: false,
            defaults: SpaceSettings::default(),
            build: Vec::new(),
            params: None,
        });
        hub.app.store.insert_version(&made).await.unwrap();
        let version = hub.app.store.version(made.id).await.unwrap().unwrap();
        space.active_version_id = Some(version.id);
        hub.app.store.update_space(&space).await.unwrap();
        let mut done = run(&version, &owner);
        done.state = RunState::Succeeded;
        done.exit_code = Some(0);
        done.started_at = Some(plain_hub::T0 + 10);
        done.finished_at = Some(plain_hub::T0 + 20);
        hub.app.store.insert_run(&done).await.unwrap();
    });
    // A galaxy of the administrator with a space in it, and an offer to them.
    for (path, body) in [
        (
            "/galaxies",
            json!({"name": "analytics", "title": "Analytics", "description": "Reports.", "owner": "alice"}),
        ),
        ("/galaxies/analytics/spaces/board/adopt", json!({})),
        ("/galaxies/analytics/spaces/given/adopt", json!({})),
    ] {
        if path.ends_with("/adopt") {
            let name = path.split('/').nth(4).unwrap();
            hub.add_space(name, "alice", Visibility::Private, None, "static", 1);
        }
        let made = hub.api(
            "POST",
            &format!("/api/v1{path}"),
            Some(&hub.admin),
            Some(&body.to_string()),
        );
        assert!(made.status < 300, "{path}: {}", made.text());
    }
    galaxy_volumes::add_volumes(&hub, ["given", "board"]);
    let offered = hub.api(
        "PUT",
        "/api/v1/galaxies/analytics/spaces/given/offer",
        Some(&hub.admin),
        Some(&json!({"to_user": "alice"}).to_string()),
    );
    assert_eq!(offered.status, 200, "{}", offered.text());
    let seen = drive(
        "dashboard_axe.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "admin": admin.cookie,
            "reader": reader.cookie,
            "other": "bob",
            "service": "report",
            "job": "weekly",
        }),
        String::new,
    );
    assert_eq!(seen["ok"], true, "{seen:#}");
    // The screens that were checked: 2 schemes x 2 widths of each address.
    let addresses = seen["addresses"].as_array().unwrap();
    assert!(addresses.len() >= 34, "{seen}");
    for new in [
        "#/tokens",
        "#/admin/roles",
        "#/admin/roles/space/viewer",
        "#/admin/roles/server/admin",
        "#/admin/roles/galaxy/publisher",
        "#/galaxies",
        "#/galaxies/analytics",
        "#/galaxies/analytics/members",
        "#/galaxies/analytics/volumes",
        "#/galaxies/analytics/events",
        "#/spaces/board",
        "#/spaces/board/access",
    ] {
        assert!(addresses.contains(&json!(new)), "{new}: {seen}");
    }
    assert_eq!(seen["screens"].as_u64().unwrap() % 4, 0, "{seen}");
    let findings: Vec<&serde_json::Value> = seen["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| {
            !EXCEPTIONS
                .iter()
                .any(|(rule, address, _)| f["rule"] == *rule && f["address"] == *address)
        })
        .collect();
    assert!(
        findings.is_empty(),
        "axe found {} problems: {findings:#?}",
        findings.len()
    );
    assert_eq!(seen["scrolls"], json!([]), "{seen}");
    // Nothing else on the console, but the refusals the screens that say no
    // asked for.
    for error in seen["console_errors"].as_array().unwrap() {
        let error = error.as_str().unwrap();
        assert!(
            error.starts_with("Failed to load resource: the server responded with a status of 4"),
            "{error}"
        );
    }
}
