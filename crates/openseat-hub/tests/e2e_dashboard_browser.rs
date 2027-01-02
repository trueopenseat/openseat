//! The dashboard in a real browser (order 037, D3b; DB-21): the exchange
//! for a token through the Hub, the list, a space's page (status, versions,
//! deployments, a followed log), the renewal, and sign-out, against a Hub
//! that serves the dashboard on its own host name. A title that is foreign
//! text with markup, a script and a control character in it must reach the
//! page as text.
//!
//! A second test drives the screens of a job space (D3c1): its runs, its
//! schedule, its parameters and variants. A third drives the stage 3 parts of
//! a space's page (D3c2): its addresses, its Git source and its mail. A
//! fourth drives its Notifications part (webhooks, W5a). Another drives the
//! parts that change by a review (stage 6): settings, secrets, access,
//! integrations and rolling back.
//!
//! Needs Node with Playwright and its Chromium, as `e2e_browser.rs` does.
//! Without them the test fails; `OPENSEAT_SKIP_BROWSER_TESTS=1` skips it and
//! says so. The browser is Chromium only; Firefox and WebKit are not run
//! here (DB-21 still owes them).

#[path = "common/browser.rs"]
mod browser;
mod common;
#[path = "common/galaxy_volumes.rs"]
mod galaxy_volumes;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use browser::{drive, require_playwright, skipped};
use openseat_types::project::Visibility;
use plain_hub::PlainHub;
use serde_json::json;

const ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.localhost\"\n";
/// Foreign text: markup, a script, a handler, a control character and a
/// character that turns the text round.
const TITLE: &str = "<img src=x onerror=\"window.__pwned=1\"><script>window.__pwned=2</script>\u{1b}[31m red \u{202e}gnp";

/// What the browser objected to, sorted: the script keeps only what a test
/// provoked on purpose, and each test names it.
fn complaints(seen: &serde_json::Value) -> Vec<String> {
    let mut all: Vec<String> = seen["console_errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap().to_owned())
        .collect();
    all.sort();
    all
}

/// What the console of this run may hold, given what the test provoked.
/// Chromium puts a refused request on its console, so its list is exact. The
/// others print no such line (and word a blocked script in their own way), so
/// they must only show nothing that was not provoked: no page error, and no
/// other complaint.
fn complaints_are(seen: &serde_json::Value, mut expected: Vec<String>) {
    expected.sort();
    let got = complaints(seen);
    if reports_refusals(seen) {
        assert_eq!(got, expected, "{seen}");
    } else {
        // A script the test blocked is worded per browser: net::ERR_FAILED
        // is Chromium's.
        let blocked = expected.iter().any(|e| e.contains("net::ERR_"));
        assert!(
            got.iter().all(|e| {
                expected.contains(e)
                    || e.starts_with("failed: /assets/app.js ")
                    || (blocked
                        && e.starts_with("Failed to load resource: ")
                        && !e.contains("status of"))
            }),
            "{seen}"
        );
    }
}

/// The browser's words for a refusal of the Hub that a screen asked for.
fn refused(status: &str) -> String {
    format!("Failed to load resource: the server responded with a status of {status}")
}

#[test]
fn the_dashboard_signs_in_by_the_exchange_and_shows_a_space_with_foreign_text_as_text() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let id = hub.add_space(
        "report",
        "alice",
        Visibility::Private,
        Some(TITLE),
        "static",
        1,
    );
    // A version and a deployment, so that the tables have rows. The
    // interpreter's name is foreign text too.
    hub.runtime.block_on(async {
        use openseat_store::conformance::{bundle, deployment, version};
        use openseat_store::repo::{DeploymentRepo, SpaceRepo, UserRepo};
        let space = hub.app.store.space(id).await.unwrap().unwrap();
        let owner = hub.app.store.user_by_name("alice").await.unwrap().unwrap();
        let bundle = bundle(&space, &"a".repeat(64));
        hub.app.store.insert_bundle(&bundle).await.unwrap();
        let mut made = version(&bundle);
        made.interpreter_version = Some("<b>3.13</b>".to_owned());
        hub.app.store.insert_version(&made).await.unwrap();
        hub.app
            .store
            .lock_space(&deployment(&bundle, &owner))
            .await
            .unwrap();
    });
    let seen = drive(
        "dashboard.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": alice.cookie,
            "space": "report",
            "title": TITLE,
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");

    // The exchange left nothing in the address or the storage; the token is
    // in memory only.
    let hash = seen["hash_after_exchange"].as_str().unwrap();
    assert!(
        !hash.contains("code=") && !hash.contains("state="),
        "{hash}"
    );
    let storage = &seen["storage"];
    for key in ["local", "session", "cookie"] {
        let text = storage[key].as_str().unwrap();
        assert!(!text.contains("osd_"), "{key}: {text}");
    }
    assert_eq!(storage["local"], "{}");
    // The secret and the state kept for the trip through the Hub are gone
    // once the first call has worked: nothing is left in the session storage.
    assert_eq!(storage["session"], "{}", "{storage}");
    assert_eq!(storage["cookie"], "");

    // The foreign text is text: no element made from it, no handler, no script
    // ran, and the control character is a visible mark.
    let foreign = &seen["foreign_elements"];
    assert_eq!(foreign["images"], 0, "{foreign}");
    assert_eq!(foreign["scripts_in_body"], 0, "{foreign}");
    assert_eq!(foreign["handlers"], 0, "{foreign}");
    assert!(foreign["pwned"].is_null(), "{foreign}");
    let cell = seen["title_cell"]
        .as_str()
        .expect("the title is in the list");
    assert!(
        cell.contains("<img src=x onerror=\"window.__pwned=1\">"),
        "{cell}"
    );
    assert!(cell.contains("<script>window.__pwned=2</script>"), "{cell}");
    assert!(
        !cell.contains('\u{1b}') && cell.contains('\u{241b}'),
        "{cell:?}"
    );
    assert!(!cell.contains('\u{202e}'), "{cell:?}");

    // The screens have addresses; a reload comes back to the same one.
    assert!(
        seen["status_url"]
            .as_str()
            .unwrap()
            .ends_with("#/spaces/report"),
        "{seen}"
    );
    assert!(
        seen["tab_logs_url"]
            .as_str()
            .unwrap()
            .ends_with("#/spaces/report/logs")
    );
    assert_eq!(seen["after_reload_url"], seen["tab_logs_url"]);
    let versions = seen["tab_versions"].as_str().unwrap();
    assert!(
        versions.contains("<b>3.13</b>") && !versions.contains("No version yet."),
        "{versions}"
    );
    let deployments = seen["tab_deployments"].as_str().unwrap();
    assert!(
        deployments.contains("queued") && !deployments.contains("No deployment yet."),
        "{deployments}"
    );
    assert_eq!(seen["version_bold_elements"], 0);
    assert!(
        seen["deployment_page"]
            .as_str()
            .unwrap()
            .contains("The log has ended."),
        "{seen}"
    );
    assert!(
        seen["status_text"]
            .as_str()
            .unwrap()
            .contains("Nothing is deployed yet.")
    );

    // The old token was renewed before the next call: exactly once for the one
    // token, and nothing at 320 pixels runs off the page.
    assert_eq!(seen["renewals_after_the_forced_one"], 1, "{seen}");
    assert!(seen["overflow_at_320"].as_i64().unwrap() <= 0, "{seen}");

    // Probes from the page itself: each is refused by the page's policy.
    let probes = &seen["probes"];
    for name in ["innerHTML", "eval", "script_src", "new_function"] {
        assert_ne!(probes[name], "allowed", "{name}: {probes}");
    }
    // The page's policy stopped nothing it needs and nothing was reported.
    assert_eq!(seen["policy_violations"], json!([]), "{seen}");
    assert_eq!(seen["console_errors_before_probes"], json!([]), "{seen}");
    // What the Hub was told of: the probes only, never what the page needs.
    for v in hub.app.dashboard.violations() {
        assert!(
            matches!(
                v.directive.as_str(),
                "require-trusted-types-for" | "script-src" | "script-src-elem" | "trusted-types"
            ),
            "{v:?}"
        );
    }
    // Three calls that come while a renewal is under way wait for it, and the
    // one token is renewed once.
    let queued = &seen["queued"];
    assert_eq!(
        queued["statuses"],
        json!(["fulfilled", "fulfilled", "fulfilled"]),
        "{queued}"
    );
    assert_eq!(queued["renewals"], 1, "{queued}");
    assert!(queued["ms"].as_f64().unwrap() >= 500.0, "{queued}");
    // A renewal whose answer was lost is not sent again: one request, one
    // trip through the Hub for the three calls that waited, a new token, and
    // nothing left in the session storage.
    let lost = &seen["lost"];
    assert_eq!(lost["renewals"], 1, "{lost}");
    assert_eq!(lost["trips"], 1, "{lost}");
    assert_eq!(lost["has_token"], true, "{lost}");
    assert_eq!(lost["session_storage"], "{}", "{lost}");
    // A Hub that keeps refusing the token: three trips, then the page says so
    // and leaves nothing in storage.
    let looped = &seen["loop"];
    assert_eq!(looped["trips"], 3, "{looped}");
    assert_eq!(looped["again_button"], 1, "{looped}");
    assert_eq!(looped["session_storage"], "{}", "{looped}");
    // An address that is not valid text is no screen; the skip link keeps its
    // target.
    assert!(
        seen["bad_route_text"]
            .as_str()
            .unwrap()
            .contains("There is no such screen."),
        "{seen}"
    );
    assert_eq!(seen["skip_href"], "#main", "{seen}");
    // A log: one text node per line, the oldest dropped, drawn once a frame.
    let log = &seen["log_view"];
    assert_eq!(log["frames"], 1, "{log}");
    assert_eq!(log["count"], 5, "{log}");
    assert_eq!(
        log["text"], "line 8\nline 9\nline 10\nline 11\nline 12\n",
        "{log}"
    );
    assert_eq!(log["only_text_nodes"], true, "{log}");
    assert_eq!(log["kept_nodes"], true, "{log}");
    assert_eq!(log["last"], "line 13\n", "{log}");
    assert_eq!(log["empty_at_start"], false, "{log}");
    assert_eq!(log["empty_after"], true, "{log}");
    assert_eq!(seen["signed_out_url"], format!("{}/", hub.origin()));
}

#[test]
fn the_dashboard_shows_runs_a_schedule_parameters_and_variants_and_changes_a_schedule_by_a_review()
{
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.person("bob", "publisher");
    // A document-like job space with an active version that declares two
    // parameters, a variant with a schedule of its own, a run that
    // succeeded with a value given for it, and a run that waits (its time
    // is far off, so that the Hub's runner leaves it alone).
    hub.runtime.block_on(async {
        use openseat_store::conformance::runs::run;
        use openseat_store::conformance::{bundle, version};
        use openseat_store::model::{AccessRule, Owner, Principal, Space, SpaceKind, SpaceRole};
        use openseat_store::repo::{AccessRepo, DeploymentRepo, RunRepo, SpaceRepo, UserRepo};
        use openseat_types::api::runs::RunState;
        use openseat_types::id::SpaceId;
        use openseat_types::params::{ParamDecls, VariantName};
        use openseat_types::plan::{JobMark, JobPlan, PLAN_VERSION, RunPlan, VersionPlan, Workdir};
        use openseat_types::settings::{SpaceSettings, VariantSettings};
        let owner = hub.app.store.user_by_name("alice").await.unwrap().unwrap();
        let mut settings = SpaceSettings::default();
        settings.variants.insert(
            VariantName::parse("apac").unwrap(),
            VariantSettings {
                params: [("region".to_owned(), json!("APAC"))].into(),
                schedule: Some("0 6 * * 1".to_owned()),
                timezone: Some("Asia/Singapore".to_owned()),
                missed: None,
            },
        );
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
            settings,
            active_version_id: None,
            secrets_revision: 0,
            node_id: "node-1".to_owned(),
            backend: None,
        };
        hub.app.store.insert_space(&space).await.unwrap();
        // The owner's role, as the Hub gives it when it makes a space.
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
        let bundle = bundle(&space, &"b".repeat(64));
        hub.app.store.insert_bundle(&bundle).await.unwrap();
        let mut made = version(&bundle);
        // A job's plan: what makes the space a job to the Hub.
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
        made.params = serde_json::from_value::<ParamDecls>(json!({
            "region": { "type": "string", "default": "EMEA", "choices": ["EMEA", "APAC"] },
            "year": { "type": "integer", "default": 2026 },
        }))
        .unwrap();
        hub.app.store.insert_version(&made).await.unwrap();
        let version = hub.app.store.version(made.id).await.unwrap().unwrap();
        space.active_version_id = Some(version.id);
        hub.app.store.update_space(&space).await.unwrap();
        let mut done = run(&version, &owner);
        done.state = RunState::Succeeded;
        done.exit_code = Some(0);
        done.started_at = Some(plain_hub::T0 + 10);
        done.finished_at = Some(plain_hub::T0 + 20);
        done.variant = "apac".to_owned();
        done.params = Some(
            json!({ "region": "APAC", "year": 2026 })
                .as_object()
                .cloned()
                .unwrap(),
        );
        done.params_given = true;
        hub.app.store.insert_run(&done).await.unwrap();
        let mut waits = run(&version, &owner);
        waits.not_before = Some(plain_hub::T0 * 2);
        hub.app.store.insert_run(&waits).await.unwrap();
        // A job space of bob's that alice sees only through its visibility:
        // she has no role in it, so `my_role` is absent.
        let bob = hub.app.store.user_by_name("bob").await.unwrap().unwrap();
        let open = Space {
            id: SpaceId::new(),
            created_at: plain_hub::T0,
            updated_at: plain_hub::T0 + 1,
            revision: 1,
            name: "bobs-open".parse().unwrap(),
            content_type: "script".to_owned(),
            kind: SpaceKind::Job,
            title: None,
            external: None,
            owner: Owner::User(bob.id),
            visibility: Visibility::AllUsers,
            settings: SpaceSettings::default(),
            active_version_id: None,
            secrets_revision: 0,
            node_id: "node-1".to_owned(),
            backend: None,
        };
        hub.app.store.insert_space(&open).await.unwrap();
    });
    let seen = drive(
        "dashboard_jobs.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": alice.cookie,
            "space": "weekly",
            "open_space": "bobs-open",
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();

    // A space seen only through its visibility has no action button on any
    // of the three parts.
    assert_eq!(seen["open_space_buttons"], json!({ "Runs": 0 }), "{seen}");
    let shown: Vec<&str> = seen["open_space_tabs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tab| tab.as_str().unwrap())
        .collect();
    assert!(shown.contains(&"Runs"), "{seen}");
    assert!(
        shown.contains(&"Parameters") && !shown.contains(&"Schedule"),
        "{seen}"
    );

    // Runs: listed with their state and variant; the queued one has a button
    // that cancels it, and then it is cancelled.
    assert!(text("runs_url").ends_with("#/spaces/weekly/runs"), "{seen}");
    let runs = text("runs_text");
    assert!(
        runs.contains("succeeded") && runs.contains("queued") && runs.contains("apac"),
        "{runs}"
    );
    assert_eq!(seen["cancel_buttons_before"], 1, "{seen}");
    assert_eq!(seen["cancel_buttons_after"], 0, "{seen}");
    assert!(text("runs_after_cancel").contains("cancelled"), "{seen}");
    // One run: its facts, its values and its log.
    assert!(text("run_url").contains("#/spaces/weekly/runs/"), "{seen}");
    let one = text("run_text");
    for want in [
        "succeeded",
        "apac",
        "region",
        "APAC",
        "year",
        "2026",
        "Exit code",
    ] {
        assert!(one.contains(want), "{want}: {one}");
    }
    // The form for a run has a field for each declared parameter; a value
    // typed in it is the run's value, and the screen of the new run shows it.
    assert_eq!(seen["start_fields"], 2, "{seen}");
    let started = &seen["after_start"];
    assert!(
        started["url"].as_str().unwrap().contains("/runs/"),
        "{started}"
    );
    let facts = started["text"].as_str().unwrap();
    assert!(
        facts.contains("year = 2031")
            && facts.contains("region = EMEA")
            && facts.contains("queued"),
        "{facts}"
    );

    // The schedule: none to begin with; a review on the Hub's own page, in
    // the Hub's words, that the dashboard cannot press for the person.
    assert!(
        text("schedule_empty").contains("No schedule is set."),
        "{seen}"
    );
    assert!(text("review_url").contains("/auth/review/"), "{seen}");
    let review = text("review_text");
    assert!(
        review.contains(
            "The space is given the schedule `0 7 * * *` in the time zone Europe/Warsaw, \
             missed firings made up once."
        ),
        "{review}"
    );
    assert!(review.contains("weekly"), "{review}");
    // What was kept for the trip is gone once the dashboard is back.
    assert!(
        text("back_url").ends_with("#/spaces/weekly/schedule"),
        "{seen}"
    );
    let back = text("back_text");
    assert!(
        back.contains("0 7 * * *")
            && back.contains("Europe/Warsaw")
            && back.contains("The newest runs, once"),
        "{back}"
    );
    assert_eq!(seen["back_storage"], "{}", "{seen}");
    assert_eq!(seen["note_gone"], "", "{seen}");
    assert!(
        text("paused_text").contains("Firings do not happen"),
        "{seen}"
    );
    assert_eq!(seen["paused_focus"], "schedule-state-paused", "{seen}");
    assert!(
        text("clear_review_text")
            .contains("is cleared, so the space no longer starts runs by itself"),
        "{seen}"
    );
    // A schedule the route would refuse is refused when it is prepared, and
    // the browser stays where it is.
    assert_eq!(seen["refused_stayed_here"], true, "{seen}");
    assert!(
        text("refused_at_preparation").contains("schedule.invalid"),
        "{seen}"
    );
    // Exactly these things were asked of the Hub, besides reads, in this
    // order: the exchange for a token (at the start and after each trip to
    // the Hub's page), the token's own actions, and the preparing of the
    // three reviews. Nothing else, and nothing the token may not do.
    let posts: Vec<String> = seen["posts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|post| {
            let path = post.as_str().unwrap();
            match path.strip_prefix("/api/v1/runs/") {
                Some(rest) => format!("/api/v1/runs/<id>/{}", rest.rsplit('/').next().unwrap()),
                None => path.to_owned(),
            }
        })
        .collect();
    assert_eq!(
        posts,
        [
            "/api/v1/auth/dashboard-token",
            "/api/v1/runs/<id>/cancel",
            "/api/v1/spaces/weekly/runs",
            "/api/v1/reviews",
            "/api/v1/auth/dashboard-token",
            "/api/v1/spaces/weekly/schedule/pause",
            "/api/v1/spaces/weekly/schedule/resume",
            // The one the test refuses: the control goes back.
            "/api/v1/spaces/weekly/schedule/pause",
            "/api/v1/reviews",
            "/api/v1/auth/dashboard-token",
            "/api/v1/reviews",
            "/api/v1/spaces/weekly/schedule/pause?variant=apac",
            "/api/v1/spaces/weekly/schedule/resume?variant=apac",
            "/api/v1/spaces/weekly/runs",
            "/api/v1/auth/dashboard-token",
        ],
        "{seen}"
    );

    // Parameters and variants.
    let params = text("params_text");
    for want in [
        "region",
        "string",
        "EMEA",
        "year",
        "integer",
        "2026",
        "apac",
        "Render now",
        "openseat deploy",
    ] {
        assert!(params.contains(want), "{want}: {params}");
    }
    // "Render now" asks for a run of the variant, and the screen of that run
    // says which variant it renders, with the variant's values.
    let rendered = &seen["after_render"];
    assert!(
        rendered["url"].as_str().unwrap().contains("/runs/"),
        "{rendered}"
    );
    let facts = rendered["text"].as_str().unwrap();
    assert!(
        facts.contains("Variant\napac") && facts.contains("region = APAC"),
        "{facts}"
    );
    assert!(seen["overflow_at_320"].as_i64().unwrap() <= 0, "{seen}");
    assert_eq!(seen["final_storage"], "{}", "{seen}");
    // The only things the browser objected to are the Hub's refusals that
    // the screens asked for and showed, by status: a schedule not set (2
    // x 404) and a schedule that is not valid (1 x 400). A space the person
    // sees only through its visibility asks for nothing the Hub would refuse.
    let mut errors: Vec<String> = seen["console_errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap().to_owned())
        .collect();
    errors.sort();
    let refused = |status: &str| {
        format!("Failed to load resource: the server responded with a status of {status}")
    };
    let mut expected = vec![
        refused("400 (Bad Request)"),
        // The pause that the script itself refuses.
        refused("409 (Conflict)"),
        // The space seen only through its visibility: its Status tab does not
        // ask for the instances, which the Hub shows to collaborators only, and
        // its Schedule and Parameters tabs are not shown, so they ask nothing.
        refused("404 (Not Found)"),
        refused("404 (Not Found)"),
    ];
    expected.sort();
    if reports_refusals(&seen) {
        assert_eq!(errors, expected, "{seen}");
    } else {
        // Only Chromium puts a refused request on the console; the others
        // must at least have nothing else there.
        assert!(errors.iter().all(|e| expected.contains(e)), "{seen}");
    }
}

#[test]
fn the_dashboard_shows_addresses_a_source_and_mail_and_changes_them_by_reviews() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(&format!(
        "{ON}[email]\nhost = \"127.0.0.1\"\nport = 9\nencryption = \"none\"\n\
         from = \"Open Seat Hub <hub@example.com>\"\nallowed_domains = [\"example.com\"]\n"
    ));
    let alice = hub.person("alice", "publisher");
    hub.runtime.block_on(async {
        use openseat_store::conformance::integrations::{connection, integration};
        use openseat_store::model::{Owner, Space, SpaceKind};
        use openseat_store::repo::{IntegrationRepo, SpaceRepo, UserRepo};
        use openseat_types::id::SpaceId;
        use openseat_types::settings::SpaceSettings;
        let owner = hub.app.store.user_by_name("alice").await.unwrap().unwrap();
        let space = Space {
            id: SpaceId::new(),
            created_at: plain_hub::T0,
            updated_at: plain_hub::T0 + 1,
            revision: 1,
            name: "nightly".parse().unwrap(),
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
        let gh = integration("gh");
        hub.app.store.insert_integration(&gh).await.unwrap();
        hub.app
            .store
            .put_connection(&connection(&owner, &gh))
            .await
            .unwrap();
    });
    let seen = drive(
        "dashboard_stage3.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": alice.cookie,
            "password": plain_hub::PASSWORD,
            "space": "nightly",
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();

    // Addresses: the one made from the name; an alias is a strong review on the
    // Hub's page (password and name), and shows once made; and goes again.
    assert!(
        text("addresses_before").contains("Made from the name"),
        "{seen}"
    );
    assert!(
        text("alias_review").contains("The alias nightly-two is added to the space."),
        "{seen}"
    );
    assert!(
        text("alias_review").contains("Type your password again"),
        "{seen}"
    );
    assert!(text("addresses_after").contains("nightly-two"), "{seen}");
    assert!(
        text("alias_off_review").contains("The address nightly-two is taken off the space."),
        "{seen}"
    );
    assert!(!text("addresses_end").contains("nightly-two"), "{seen}");
    // The source: set strongly, in words; followed no more and removed by the
    // first strength (no password asked).
    let review = text("source_review");
    assert!(
        review.contains(
            "The space is given the Git source the repository acme/site at main, directory docs"
        ) && review.contains("Type your password again"),
        "{review}"
    );
    let shown = text("source_after_set");
    assert!(
        shown.contains("acme/site")
            && shown.contains("The Hub deploys whenever the branch or tag moves"),
        "{shown}"
    );
    assert!(
        text("unfollow_review").contains("The space stops following its Git source")
            && !text("unfollow_review").contains("Type your password again"),
        "{seen}"
    );
    assert!(
        text("source_after_unfollow").contains("a person turned it off"),
        "{seen}"
    );
    assert!(
        text("follow_review").contains("The space follows it: the Hub deploys")
            && text("follow_review").contains("Type your password again"),
        "{seen}"
    );
    assert!(text("primary_review").contains("nightly-two"), "{seen}");
    assert!(
        text("clear_review").contains("is removed") && !text("clear_review").contains("password"),
        "{seen}"
    );
    // Mail: none, then set by a review of the first strength; a list the route
    // would refuse is refused when prepared, and the browser stays.
    assert!(text("mail_before").contains("Nobody"), "{seen}");
    assert!(
        text("mail_review").contains("mailed to viewers (to nobody now)"),
        "{seen}"
    );
    assert!(
        text("mail_after").contains("owner, ops@example.com"),
        "{seen}"
    );
    assert_eq!(seen["mail_refused_here"], true, "{seen}");
    // Nothing but reviews, and the token's own exchange, was asked of the Hub.
    for post in seen["posts"].as_array().unwrap() {
        let post = post.as_str().unwrap();
        assert!(
            post == "POST /api/v1/reviews"
                || post.ends_with("/dashboard-token")
                || post.ends_with("/dashboard-token/renew"),
            "{post}"
        );
    }
    assert!(seen["overflow_at_320"].as_i64().unwrap() <= 0, "{seen}");
    assert_eq!(seen["final_storage"], "{}", "{seen}");
    for error in seen["console_errors"].as_array().unwrap() {
        assert!(
            error
                .as_str()
                .unwrap()
                .starts_with("Failed to load resource: the server responded with a status of 4"),
            "{error}"
        );
    }
}

/// A made-up address whose path stands for the part of an address that is a
/// secret: no page may show it.
const NOTIFY_URL: &str = "https://127.0.0.1:9/hooks/pathsecret0123456789";

#[test]
fn the_dashboard_shows_a_notification_by_its_host_and_the_owner_clears_it_by_a_review() {
    use openseat_store::model::{Owner, Space, SpaceKind, SpaceRole};
    use openseat_store::repo::{SpaceRepo, UserRepo};
    use openseat_types::id::SpaceId;
    use openseat_types::settings::SpaceSettings;
    if skipped() {
        return;
    }
    require_playwright();
    let nightly = |hub: &PlainHub| {
        hub.runtime.block_on(async {
            let owner = hub.app.store.user_by_name("alice").await.unwrap().unwrap();
            let space = Space {
                id: SpaceId::new(),
                created_at: plain_hub::T0,
                updated_at: plain_hub::T0 + 1,
                revision: 1,
                name: "nightly".parse().unwrap(),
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
            space.id
        })
    };
    let hub = PlainHub::start(&format!(
        "{ON}[notifications]\nenabled = true\nallow_private_hosts = [\"127.0.0.1\"]\n"
    ));
    let alice = hub.person("alice", "publisher");
    let bob = hub.person("bob", "publisher");
    let carol = hub.person("carol", "publisher");
    let id = nightly(&hub);
    hub.grant_user(id, "bob", SpaceRole::Collaborator);
    hub.grant_user(id, "carol", SpaceRole::Viewer);
    // The owner sets it with the command line's own call.
    let set = common::http(
        hub.port,
        "PUT",
        &hub.host(),
        "/api/v1/spaces/nightly/notify",
        &[
            ("Authorization", &format!("Bearer {}", alice.token)),
            ("Content-Type", "application/json"),
            ("If-Match", "0"),
        ],
        Some(
            json!({ "url": NOTIFY_URL, "on": "always" })
                .to_string()
                .as_bytes(),
        ),
    );
    assert_eq!(set.status, 200, "{}", set.text());
    let secret = set.json()["secret"].as_str().unwrap().to_owned();
    let seen = drive(
        "dashboard_notify.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "owner": alice.cookie,
            "collaborator": bob.cookie,
            "viewer": carol.cookie,
            "space": "nightly",
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();
    let names = |key: &str| -> Vec<String> {
        seen[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    // A viewer has no such tab, and an address that leads to it shows the status.
    assert!(
        !names("viewer_tabs").contains(&"Notifications".to_owned()),
        "{seen}"
    );
    assert!(!text("viewer_address_text").contains("Posts to"), "{seen}");
    // A collaborator reads the host and the state, has no button, and is told
    // so.
    assert!(
        names("collaborator_tabs").contains(&"Notifications".to_owned()),
        "{seen}"
    );
    let read = text("collaborator_text");
    assert!(
        read.contains("127.0.0.1")
            && read.contains("Active")
            && read.contains("whatever the outcome")
            && read.contains("Nothing yet")
            && read.contains("Your role in this space does not let you clear its notification."),
        "{read}"
    );
    assert_eq!(seen["collaborator_buttons"], json!([]), "{seen}");
    // The owner has the button, and the commands for what the page does not do.
    let read = text("owner_text");
    assert!(
        read.contains("127.0.0.1")
            && read.contains("openseat notify -s nightly --url")
            && read.contains("--rotate-secret")
            && read.contains("--test"),
        "{read}"
    );
    assert_eq!(
        seen["owner_buttons"],
        json!(["Clear the notification"]),
        "{seen}"
    );
    // Neither the address, nor its path, nor the secret is on any page.
    for key in [
        "owner_text",
        "collaborator_text",
        "owner_html",
        "clear_review",
        "after_clear",
    ] {
        let page = text(key);
        assert!(
            !page.contains("pathsecret") && !page.contains(&secret) && !page.contains("oshn_"),
            "{key}: {page}"
        );
    }
    // Clear is a review of the first strength in words that name the space and the host.
    let review = text("clear_review");
    assert!(
        review.contains("The notification of the space nightly to 127.0.0.1 is cleared.")
            && !review.contains("password"),
        "{review}"
    );
    assert!(
        text("after_clear").contains("The space has no notification."),
        "{seen}"
    );
    let gone = common::http(
        hub.port,
        "GET",
        &hub.host(),
        "/api/v1/spaces/nightly/notify",
        &[("Authorization", &format!("Bearer {}", alice.token))],
        None,
    );
    assert_eq!(gone.status, 404, "{}", gone.text());
    // Nothing but a review, and the token's own exchange, was asked of the Hub.
    for post in seen["posts"].as_array().unwrap() {
        let post = post.as_str().unwrap();
        assert!(
            post == "POST /api/v1/reviews"
                || post.ends_with("/dashboard-token")
                || post.ends_with("/dashboard-token/renew"),
            "{post}"
        );
    }
    assert!(seen["overflow_at_320"].as_i64().unwrap() <= 0, "{seen}");
    assert_eq!(seen["final_storage"], "{}", "{seen}");
    for error in seen["console_errors"].as_array().unwrap() {
        assert!(
            error
                .as_str()
                .unwrap()
                .starts_with("Failed to load resource: the server responded with a status of 4"),
            "{error}"
        );
    }

    // A Hub with notifications off says so; nothing is set.
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    nightly(&hub);
    let seen = drive(
        "dashboard_notify.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "owner": alice.cookie,
            "collaborator": "",
            "viewer": "",
            "space": "nightly",
            "mode": "off",
        }),
        String::new,
    );
    assert_eq!(seen["ok"], true, "{seen:#}");
    let off = text_of(&seen, "off_text");
    assert!(
        off.contains("Notifications are off on this Hub")
            && off.contains("notifications.enabled")
            && off.contains("The space has no notification.")
            && off.contains("openseat notify -s nightly --url"),
        "{off}"
    );
    assert_eq!(seen["off_buttons"], json!([]), "{seen}");
}

fn text_of(seen: &serde_json::Value, key: &str) -> String {
    seen[key].as_str().unwrap_or_default().to_owned()
}

/// A session of `name` that signed in `age` ago by proof, with its cookie.
fn cookie_aged(hub: &PlainHub, name: &str, age: i64) -> String {
    use openseat_auth::session::CookieKind;
    use openseat_store::model::Session;
    use openseat_store::repo::{SessionRepo, UserRepo};
    use openseat_types::id::SessionId;
    let value = "o".repeat(43);
    hub.runtime.block_on(async {
        let user = hub.app.store.user_by_name(name).await.unwrap().unwrap();
        let now = hub.app.now();
        let session = Session {
            id: SessionId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            user_id: user.id,
            value_hash: openseat_secrets::token_hash(&value),
            expires_at: now + 3_600_000,
            last_seen_at: now,
            signed_in_at: Some(now - age),
            not_after: None,
        };
        hub.app.store.insert_session(&session).await.unwrap();
        let cookie = hub
            .app
            .auth
            .cookies()
            .set(CookieKind::Session, &value, false)
            .unwrap();
        cookie.split(';').next().unwrap().to_owned()
    })
}

#[test]
fn the_dashboard_asks_an_administrator_to_sign_in_again_and_changes_users_and_groups_by_reviews() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    // The administrator's session signed in twenty minutes ago.
    let cookie = cookie_aged(&hub, "admin", 20 * 60_000);
    let seen = drive(
        "dashboard_admin.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": cookie,
            "other": alice.cookie,
            "password": plain_hub::PASSWORD,
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();
    // An old sign-in is asked for again, on the Hub's page, and the browser
    // comes back to the same screen.
    assert!(
        text("stale_screen").contains("within the last 15 minutes"),
        "{seen}"
    );
    assert!(
        text("fresh_page").contains("Type your password again"),
        "{seen}"
    );
    assert!(text("after_fresh_url").contains("#/admin/users"), "{seen}");
    assert!(text("users_after_fresh").contains("admin"), "{seen}");
    // The reviews say what they do, name an account or a group, and ask for
    // the password and the name.
    for (key, words, named) in [
        (
            "create_review",
            "The account dora is created with the role viewer",
            "account",
        ),
        ("role_review", "changes from viewer to publisher", "account"),
        (
            "disable_review",
            "is disabled: it cannot sign in",
            "account",
        ),
        (
            "enable_review",
            "is enabled: it can sign in again",
            "account",
        ),
        (
            "group_review",
            "The group crew is created with the members dora",
            "group",
        ),
        ("remove_review", "loses dora (id", "group"),
        ("delete_review", "is deleted, with its memberships", "group"),
    ] {
        let page = text(key);
        assert!(page.contains(words), "{key}: {seen}");
        assert!(
            page.contains(&format!("type the name of the {named}")),
            "{key}: {seen}"
        );
        assert!(page.contains("Type your password again"), "{key}: {seen}");
    }
    // The one-time password is on the Hub's page and nowhere else.
    let otp = text("one_time_password");
    assert!(otp.len() >= 12, "{seen}");
    assert!(text("created_page").contains(&otp), "{seen}");
    assert!(!text("users_after_fresh").contains(&otp), "{seen}");
    assert!(!text("final_storage").contains(&otp), "{seen}");
    assert!(text("own_row").contains("Your account"), "{seen}");
    assert!(
        text("own_row").contains("Another administrator disables, demotes or deletes it"),
        "{seen}"
    );
    assert_eq!(seen["own_row_buttons"], 0, "{seen}");
    // Save, Change the role, Reset password.
    assert!(seen["other_row_buttons"].as_i64().unwrap() >= 3, "{seen}");
    assert_eq!(seen["refused_here"], true, "{seen}");
    assert_eq!(seen["other_links"], 0, "{seen}");
    // The count means something: an administrator has the ten links.
    assert_eq!(seen["admin_links"], 10, "{seen}");
    // Nothing but reviews, and the token's own exchange, was asked of the Hub.
    for post in seen["posts"].as_array().unwrap() {
        let post = post.as_str().unwrap();
        assert!(
            post == "POST /api/v1/reviews"
                || post.ends_with("/dashboard-token")
                || post.ends_with("/dashboard-token/renew"),
            "{post}"
        );
    }
    assert!(seen["overflow_at_320"].as_i64().unwrap() <= 0, "{seen}");
    assert_eq!(seen["final_storage"], "{}", "{seen}");
    for error in seen["console_errors"].as_array().unwrap() {
        assert!(
            error
                .as_str()
                .unwrap()
                .starts_with("Failed to load resource: the server responded with a status of 4"),
            "{error}"
        );
    }
}

/// The Kubernetes views (dashboard): the Administration's Backends part shows
/// the namespace, mode, route, credential, protections, `hub.lock` and sweep
/// of a `kubernetes` entry, and a space's Status shows its pods, with the node
/// for an administrator only; the cluster's words reach the page as text.
///
/// No cluster runs here (a Hub with a `kubernetes` backend needs the cluster's
/// API), so the browser takes the Hub's answers for the backends and for the
/// instances and gives them what a Kubernetes backend adds, as the Hub words
/// it (`crates/openseat-hub/src/api/backends.rs` and `instances.rs` prove the
/// Hub's side, and who may read what). What this proves is the page.
#[test]
fn the_dashboard_shows_a_kubernetes_backend_and_the_pods_of_a_space_as_text() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.add_space("web", "alice", Visibility::Private, None, "static", 1);
    let seen = drive(
        "dashboard_kube.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "admin": hub.cookie_of("admin"),
            "owner": alice.cookie,
            "space": "web",
            "hostile": TITLE,
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();
    let backends = text("backends");
    for words in [
        "Outside the cluster",
        "Route to the pods",
        "relay",
        "192.0.2.30:30444",
        "a client certificate",
        "below seven days",
        "gate shut, last confirmed 45 s ago",
        "Sweep of pods without a row",
        "openseat-pod-zzz",
        "fs_isolation",
        "network_policy",
        "pending",
    ] {
        assert!(backends.contains(words), "{words}: {backends}");
    }
    // The cluster's and the configuration's words are text: the markup is
    // there to read, nothing ran, and the control character is made visible.
    assert!(backends.contains("<img src=x"), "{backends}");
    assert!(!backends.contains('\u{1b}'), "{backends}");
    assert_eq!(seen["pwned_after_backends"], true, "{seen}");
    assert_eq!(seen["injected_elements"], 0, "{seen}");
    // The status says what the Hub did not read as unknown, never as absent,
    // and its warnings say why; the hostile warning is text.
    let status = text("status_unread");
    for words in [
        "was last confirmed 45 s ago",
        "shown as unknown: database, backends",
        "The backends were not read: what they show is not known.",
        "<img src=x",
    ] {
        assert!(status.contains(words), "{words}: {status}");
    }
    let rows: Vec<String> = seen["status_rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap().to_owned())
        .collect();
    let row = |name: &str| rows.iter().find(|r| r.starts_with(name)).cloned();
    assert_eq!(row("uv").as_deref(), Some("uv Unknown"), "{rows:?}");
    // The memory is the dispatcher's own: shown also when the database does not answer.
    assert_eq!(row("Memory").as_deref(), Some("Memory 0B"), "{rows:?}");
    let database = row("Database").unwrap();
    assert!(
        database.contains("unknown") && !database.contains("not available"),
        "{database}"
    );
    assert_eq!(seen["pwned_after_status"], true, "{seen}");
    let admin = text("pods_admin");
    assert!(admin.contains("openseat-pod-k3v7abcd2345"), "{admin}");
    assert!(admin.contains("Running") && admin.contains('3'), "{admin}");
    // A pod without a phase says unknown, and a stale list says so.
    assert!(admin.contains("Unknown"), "{admin}");
    assert!(
        admin.contains("As last seen at 2026-12-05 10:01:00 UTC"),
        "{admin}"
    );
    assert!(
        admin.contains("as last seen at the time it gives"),
        "{admin}"
    );
    assert!(
        admin.contains("<img src=x"),
        "the node is shown to an administrator: {admin}"
    );
    let headings = |key: &str| -> Vec<String> {
        seen[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h.as_str().unwrap().to_owned())
            .collect()
    };
    assert!(
        headings("pods_admin_headings").contains(&"Node".to_owned()),
        "{seen}"
    );
    let owner = text("pods_owner");
    assert!(owner.contains("openseat-pod-k3v7abcd2345"), "{owner}");
    assert!(
        !headings("pods_owner_headings").contains(&"Node".to_owned()),
        "{seen}"
    );
    assert!(
        !owner.contains("<img src=x"),
        "no node for the owner: {owner}"
    );
    assert_eq!(seen["pwned_after_pods"], true, "{seen}");
    assert_eq!(
        seen["posts"].as_array().unwrap().len(),
        seen["posts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| {
                let p = p.as_str().unwrap();
                p.ends_with("/dashboard-token") || p.ends_with("/dashboard-token/renew")
            })
            .count(),
        "nothing but the token's own exchange is sent: {seen}"
    );
    for error in seen["console_errors"].as_array().unwrap() {
        assert!(
            error
                .as_str()
                .unwrap()
                .starts_with("Failed to load resource: the server responded with a status of 4"),
            "{error}"
        );
    }
}

#[test]
fn the_dashboard_changes_integrations_and_backends_by_reviews_and_reads_the_servers_parts() {
    if skipped() {
        return;
    }
    require_playwright();
    // The hosts of the `github` template are listed so that the review of an
    // integration of it does not depend on what this machine's resolver
    // answers for them: nothing here calls them.
    let hub = PlainHub::start(&format!(
        "{ON}\n[integrations]\nallow_private_hosts = [\"api.github.com\", \"github.com\"]\n"
    ));
    let cookie = hub.cookie_of("admin");
    let secret = "TOPSECRET-typed-in-the-form";
    // On a database of the cluster a second node is a member, so that a drain
    // is offered for it; on SQLite there is one node and none is offered.
    let own_node = hub
        .app
        .holding
        .member()
        .map(|member| member.name().to_owned())
        .unwrap_or_default();
    let second_node = (hub.app.store.kind() != openseat_store::DatabaseKind::Sqlite)
        .then(|| join_second_node(&hub, "node-b"));
    if second_node.is_some() {
        publish_unavailable(&hub, "node-b");
    }
    let seen = drive(
        "dashboard_server.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": cookie,
            "password": plain_hub::PASSWORD,
            "secret": secret,
            "backend": "testing",
            "own_node": own_node,
            "second_node": second_node,
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();
    assert!(
        text("empty_integrations").contains("There are no integrations."),
        "{seen}"
    );
    // The reviews say what they do, name the object, and ask for the password
    // and the name; none shows a secret, and no screen does either.
    for (key, words, named) in [
        (
            "create_review",
            "The integration corp-git is registered: template oauth2, kind user, client id hub-client, display name Corp Git.",
            "integration",
        ),
        (
            "update_review",
            "changes from Corp Git to Git of the corporation.",
            "integration",
        ),
        (
            "delete_review",
            "The integration corp-git (id ",
            "integration",
        ),
        (
            "stop_review",
            "The state of the backend testing changes from open to stopped.",
            "backend",
        ),
        (
            "open_review",
            "The state of the backend testing changes from stopped to open.",
            "backend",
        ),
    ] {
        let page = text(key);
        assert!(page.contains(words), "{key}: {seen}");
        assert!(
            page.contains(&format!("type the name of the {named}")),
            "{key}: {seen}"
        );
        assert!(page.contains("Type your password again"), "{key}: {seen}");
    }
    assert!(
        text("update_review").contains("The client secret of the integration corp-git"),
        "{seen}"
    );
    for key in [
        "create_review",
        "update_review",
        "delete_review",
        "integrations_after_create",
        "integrations_after_update",
        "events_screen",
        "final_storage",
    ] {
        assert!(
            !text(key).contains(secret),
            "{key} shows the secret: {seen}"
        );
        assert!(!text(key).contains("REPLACEMENT-secret-2"), "{key}: {seen}");
    }
    assert!(
        text("integrations_after_create").contains("corp-git"),
        "{seen}"
    );
    assert_eq!(
        seen["manage_redirect"],
        format!("{}/auth/integrations/corp-git/callback", hub.origin()),
        "the redirect address to register is shown by Edit: {seen}"
    );
    assert!(
        text("delete_area").contains("every space source that uses it"),
        "the delete area says what is removed: {seen}"
    );
    // The screen says what it is for, and the panel opens at its heading.
    assert!(
        text("empty_integrations").contains("Add an integration"),
        "{seen}"
    );
    assert_eq!(seen["panel_focus"], "Add an integration", "{seen}");
    assert_eq!(seen["manage_focus"], "Edit Corp Git", "{seen}");
    assert_eq!(seen["focus_back"], "Edit corp-git", "{seen}");
    // Choosing a service shows only the fields of that service.
    let field = |key: &str, name: &str| seen[key][name].as_bool().unwrap();
    assert!(
        field("fields_github", "client") && !field("fields_github", "base"),
        "{seen}"
    );
    assert!(
        !field("fields_github", "authorize") && !field("fields_github", "discover"),
        "{seen}"
    );
    assert!(
        field("fields_gitlab", "base") && !field("fields_gitlab", "authorize"),
        "{seen}"
    );
    assert!(
        !field("fields_oauth2", "authorize") && field("fields_oauth2", "discover"),
        "{seen}"
    );
    // What few need is under Advanced: open only for a fault, or for what is
    // still to be filled in.
    assert_eq!(seen["advanced_closed"], true, "{seen}");
    assert_eq!(seen["advanced_with_faults"], true, "{seen}");
    assert_eq!(seen["advanced_after_discovery"], false, "{seen}");
    assert_eq!(seen["advanced_after_poor_discovery"], true, "{seen}");
    assert!(
        field("fields_oauth2", "kind") && !field("fields_oauth2", "base"),
        "{seen}"
    );
    assert!(
        !field("fields_github", "kind") && !field("fields_gitlab", "kind"),
        "{seen}"
    );
    // The redirect address follows the name and is the Hub's own origin's.
    let origin = hub.origin();
    assert_eq!(
        seen["redirect_empty"],
        format!("{origin}/auth/integrations/<name>/callback"),
        "{seen}"
    );
    assert_eq!(
        seen["redirect_named"],
        format!("{origin}/auth/integrations/corp-git/callback"),
        "{seen}"
    );
    assert_eq!(seen["copy_enabled"], true, "{seen}");
    assert_eq!(seen["copy_enabled_bad"], false, "{seen}");
    assert_eq!(seen["name_invalid"], "true", "{seen}");
    assert!(text("name_error").contains("lower-case letters"), "{seen}");
    // Problems: each under its field, the first focused, the count said.
    assert!(
        text("problem_message")
            .starts_with("6 things to fix; the first: Give the integration a name."),
        "{seen}"
    );
    assert_eq!(seen["problem_focus"], "new-integration-name", "{seen}");
    let problems = seen["problem_fields"].as_array().unwrap();
    let ids: Vec<&str> = problems.iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        [
            "new-integration-name",
            "new-integration-client",
            "new-integration-secret",
            "new-integration-authorize",
            "new-integration-token",
            "new-integration-userinfo",
        ],
        "{seen}"
    );
    for p in problems {
        let id = p["id"].as_str().unwrap();
        assert!(
            p["described"]
                .as_str()
                .unwrap()
                .contains(&format!("{id}-err")),
            "{seen}"
        );
        assert!(!p["error"].as_str().unwrap().is_empty(), "{seen}");
    }
    // Discovery: the Hub refused a private address and nothing changed; an
    // address that is not https never left the page; the answer fills every
    // field it gives, offers its scopes and prefills `openid` only.
    assert!(
        text("discover_refused").contains("private address"),
        "the Hub's reason is shown: {seen}"
    );
    assert_eq!(seen["authorize_after_refusal"], "", "{seen}");
    assert!(text("discover_http").contains("https://"), "{seen}");
    assert_eq!(
        seen["discover_request"],
        "/api/v1/integration-discovery?url=https%3A%2F%2Fgit.example.test",
        "only the https address was asked: {seen}"
    );
    assert_eq!(
        seen["discovered"],
        json!({
            "authorize": "https://git.example.test/authorize",
            "token": "https://git.example.test/token",
            "userinfo": "https://git.example.test/user",
            "revoke": "https://git.example.test/revoke",
            "id_field": "sub",
            "name_field": "preferred_username",
            "scopes": "openid",
        }),
        "{seen}"
    );
    assert!(
        text("discover_message")
            .starts_with("Filled in from https://git.example.test: 6 fields, 3 scopes offered."),
        "{seen}"
    );
    assert_eq!(seen["offered"], true, "{seen}");
    assert_eq!(seen["discover_error_cleared"], true, "{seen}");
    assert!(
        text("credentials_note").contains("client credentials"),
        "{seen}"
    );
    assert_eq!(
        seen["second_discovery"],
        json!({
            "authorize": "https://other.example.test/authorize",
            "userinfo": "",
            "revoke": "",
            "id_field": "",
            "name_field": "",
            "offered_read": 0,
            "message": "Filled in from https://other.example.test: 2 fields, 1 scope offered. It did not give every address: fill in the rest under Advanced.",
        }),
        "what the second answer leaves out is emptied: {seen}"
    );
    assert_eq!(
        seen["step_headings"],
        json!({"panel": 1, "steps": 4}),
        "{seen}"
    );
    assert_eq!(
        seen["manage_headings"],
        json!({"panel": 1, "parts": ["Change", "Delete"], "note_after_facts": true}),
        "{seen}"
    );
    assert!(
        text("manage_note_in_panel").starts_with("Nothing is different"),
        "{seen}"
    );
    assert!(
        text("refused_in_panel").contains("already an integration named"),
        "the message is under the button, in the panel: {seen}"
    );
    assert_eq!(seen["note_after_reopen"], "", "{seen}");
    assert_eq!(seen["scopes_ticked"], "openid read write", "{seen}");
    assert_eq!(seen["write_unticked"], false, "{seen}");
    assert_eq!(seen["read_still_ticked"], true, "{seen}");
    assert_eq!(seen["refused_here"], true, "{seen}");
    assert!(
        text("backends_screen").contains("The default backend."),
        "{seen}"
    );
    assert_eq!(seen["default_close_disabled"], true, "{seen}");
    assert!(
        text("default_close_why").contains("default backend"),
        "{seen}"
    );
    assert!(text("nodes_screen").contains("(this node)"), "{seen}");
    if second_node.is_some() {
        assert!(
            text("nodes_screen").contains("node-b"),
            "the second node is listed: {seen}"
        );
        assert_eq!(seen["drain_offered_for_this"], 1, "{seen}");
        let nodes = text("nodes_screen");
        assert!(nodes.contains("Cannot run version 1 of docs."), "{seen}");
        assert!(
            nodes.contains(
                "Cannot run version 2 of docs: a newer release wrote its plan, which this \
                 release cannot read."
            ),
            "{seen}"
        );
        let review = text("drain_review");
        assert!(
            review.contains("The node node-b is drained: it leaves the balancer"),
            "{seen}"
        );
        assert!(review.contains("1h after you agree is stopped"), "{seen}");
        assert!(review.contains("type the name of the node"), "{seen}");
        let after = text("nodes_after_drain");
        assert!(after.contains("Draining since"), "{seen}");
        assert!(after.contains("what is left stops at"), "{seen}");
        assert!(after.contains("The only active node"), "{seen}");
        assert_eq!(seen["drain_buttons_after"], 0, "{seen}");
    } else {
        assert!(
            text("nodes_screen").contains("The only active node: it cannot be drained."),
            "{seen}"
        );
    }
    assert!(text("images_screen").contains("Images"), "{seen}");
    assert!(
        text("types_screen").contains("Interpreters and tools"),
        "{seen}"
    );
    assert!(text("status_screen").contains("Version"), "{seen}");
    assert!(
        text("events_screen").contains("integration.created"),
        "{seen}"
    );
    assert!(
        text("events_screen").contains("backend.state_changed"),
        "{seen}"
    );
    let searched = text("events_searched");
    assert!(searched.contains("backend.state_changed"), "{seen}");
    assert!(
        !searched.contains("integration.created"),
        "the search narrows: {seen}"
    );
    assert!(
        text("events_hour").contains("integration.created"),
        "{seen}"
    );
    // Nothing but reviews, and the token's own exchange, was asked of the Hub.
    for post in seen["posts"].as_array().unwrap() {
        let post = post.as_str().unwrap();
        assert!(
            post == "POST /api/v1/reviews"
                || post.ends_with("/dashboard-token")
                || post.ends_with("/dashboard-token/renew"),
            "{post}"
        );
    }
    assert!(seen["overflow_at_320"].as_i64().unwrap() <= 0, "{seen}");
    assert_eq!(seen["final_storage"], "{}", "{seen}");
    for error in seen["console_errors"].as_array().unwrap() {
        assert!(
            error
                .as_str()
                .unwrap()
                .starts_with("Failed to load resource: the server responded with a status of 4"),
            "{error}"
        );
    }
}

/// A second member of the cluster, active, beside the Hub's own: its name.
fn join_second_node(hub: &PlainHub, name: &str) -> String {
    use openseat_store::model::{HostMark, JoinRule, Joined, NewMember, NodeId, Release};
    use openseat_store::repo::{MemberRepo, UserRepo};
    let store = &hub.app.store;
    let me = hub.app.holding.member().expect("the Hub is a member");
    hub.runtime.block_on(async {
        let id = NodeId::new();
        let joined = store
            .join_member(
                &NewMember {
                    id: id.clone(),
                    name: name.to_owned(),
                    release: Release {
                        text: "test".to_owned(),
                        serial: openseat_types::release::SERIAL,
                    },
                    platform: "test".to_owned(),
                    fingerprints: std::collections::BTreeMap::new(),
                    host: HostMark {
                        boot_id: format!("boot-of-{name}"),
                        lock_dev: 1,
                        lock_ino: 2,
                        pid: 4242,
                        process_started: 1,
                    },
                    proof: "test".to_owned(),
                },
                &JoinRule {
                    node_timeout: std::time::Duration::from_secs(30),
                    succeeds: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(joined, Joined::Member(_)), "{joined:?}");
        let admin = store.user_by_name("admin").await.unwrap().unwrap();
        store.confirm_several_nodes(admin.id).await.unwrap();
        store.witness_member(&id, &me.id()).await.unwrap();
        store.activate_member(&id).await.unwrap();
    });
    name.to_owned()
}

/// The node `name` publishes two versions of a space `docs` it cannot start;
/// the plan of the second is one this release cannot read.
fn publish_unavailable(hub: &PlainHub, name: &str) {
    use openseat_store::conformance::{bundle, version};
    use openseat_store::repo::{DeploymentRepo, MemberRepo, SpaceRepo};
    use openseat_types::project::Visibility;
    let space_id = hub.add_space("docs", "admin", Visibility::Private, None, "", 1);
    hub.runtime.block_on(async {
        let store = &hub.app.store;
        let space = store.space(space_id).await.unwrap().unwrap();
        let bundle = bundle(&space, &"a".repeat(64));
        store.insert_bundle(&bundle).await.unwrap();
        let (one, two) = (version(&bundle), version(&bundle));
        store.insert_version(&one).await.unwrap();
        store.insert_version(&two).await.unwrap();
        let table = std::fs::read_to_string(
            hub.dir
                .path()
                .join(openseat_store::testing_postgres::TABLE_FILE),
        )
        .unwrap();
        let schema = table
            .lines()
            .find_map(|l| l.strip_prefix("schema = \""))
            .and_then(|l| l.strip_suffix('"'))
            .expect("the schema of the test database");
        let server = openseat_store::testing_postgres::server().unwrap();
        let mut conn = server
            .admin(openseat_store::testing_postgres::DATABASE)
            .await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE \"{schema}\".versions SET plan = '{{\"kind\":\"from_the_next_release\"}}' \
             WHERE id = '{}'",
            two.id
        )))
        .execute(&mut conn)
        .await
        .unwrap();
        let published = json!({
            "storage": "answers",
            "can_start": true,
            "unavailable": [one.id.to_string(), two.id.to_string()],
        })
        .to_string();
        let id = store
            .members_named(name)
            .await
            .unwrap()
            .into_iter()
            .map(|(member, _)| member.id)
            .next()
            .unwrap();
        store.beat(&id, Some(&published)).await.unwrap();
    });
}

/// A space of the given kind and type, put straight into the store, with
/// `alice` as its owner and `bob` as a viewer.
async fn kind_space(
    hub: &PlainHub,
    name: &str,
    content_type: &str,
    kind: openseat_store::model::SpaceKind,
) -> openseat_store::model::Space {
    use openseat_store::model::{AccessRule, Owner, Principal, Space, SpaceRole};
    use openseat_store::repo::{AccessRepo, SpaceRepo, UserRepo};
    use openseat_types::id::SpaceId;
    use openseat_types::settings::SpaceSettings;
    let owner = hub.app.store.user_by_name("alice").await.unwrap().unwrap();
    let viewer = hub.app.store.user_by_name("bob").await.unwrap().unwrap();
    let space = Space {
        id: SpaceId::new(),
        created_at: plain_hub::T0,
        updated_at: plain_hub::T0 + 1,
        revision: 1,
        name: name.parse().unwrap(),
        content_type: content_type.to_owned(),
        kind,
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
    for (user, role) in [(owner.id, SpaceRole::Owner), (viewer.id, SpaceRole::Viewer)] {
        hub.app
            .store
            .put_access_rule(&AccessRule {
                created_at: plain_hub::T0,
                space_id: space.id,
                principal: Principal::User(user),
                role,
                galaxy_bound: false,
            })
            .await
            .unwrap();
    }
    space
}

/// DB-36: a space shows the tabs of its kind; a viewer reads the runs and the
/// log of a script, with no button and no values.
#[test]
fn the_dashboard_shows_a_space_the_tabs_of_its_kind_and_a_viewer_its_runs_and_log() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let bob = hub.person("bob", "publisher");
    hub.runtime.block_on(async {
        use openseat_store::conformance::runs::run;
        use openseat_store::conformance::{bundle, version};
        use openseat_store::model::SpaceKind;
        use openseat_store::repo::{DeploymentRepo, RunRepo};
        use openseat_types::api::runs::RunState;
        kind_space(&hub, "web", "python", SpaceKind::Service).await;
        kind_space(&hub, "report", "quarto", SpaceKind::Job).await;
        let script = kind_space(&hub, "tick", "script-bash", SpaceKind::Job).await;
        let bundle = bundle(&script, &"c".repeat(64));
        hub.app.store.insert_bundle(&bundle).await.unwrap();
        let made = version(&bundle);
        hub.app.store.insert_version(&made).await.unwrap();
        let version = hub.app.store.version(made.id).await.unwrap().unwrap();
        let owner = {
            use openseat_store::repo::UserRepo;
            hub.app.store.user_by_name("alice").await.unwrap().unwrap()
        };
        let mut done = run(&version, &owner);
        done.state = RunState::Succeeded;
        done.exit_code = Some(0);
        done.started_at = Some(plain_hub::T0 + 10);
        done.finished_at = Some(plain_hub::T0 + 20);
        done.params = Some(
            json!({ "key": "private-value" })
                .as_object()
                .cloned()
                .unwrap(),
        );
        done.params_given = true;
        hub.app.store.insert_run(&done).await.unwrap();
        let log = openseat_exec::runs::run_log(&hub.app.layout, done.id);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "the first line\nthe last line\n").unwrap();
    });
    let seen = drive(
        "dashboard_viewer.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "owner": alice.cookie,
            "viewer": bob.cookie,
            "service": "web",
            "document": "report",
            "script": "tick",
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();
    let tabs = |key: &str| -> Vec<String> {
        seen[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|tab| tab.as_str().unwrap().to_owned())
            .collect()
    };
    let job_tabs = ["Runs", "Schedule", "Parameters"];
    // A service has none of the three, and no address leads to them.
    let service = tabs_of(&seen, "service");
    assert!(
        job_tabs.iter().all(|t| !service.contains(&(*t).to_owned())),
        "{seen}"
    );
    assert!(service.contains(&"Logs".to_owned()), "{seen}");
    assert!(!text("service_runs_address").contains("Runs"), "{seen}");
    // A document and a script have the three.
    for kind in ["document", "script"] {
        let shown = tabs_of(&seen, kind);
        assert!(
            job_tabs.iter().all(|t| shown.contains(&(*t).to_owned())),
            "{kind}: {seen}"
        );
    }
    // A document has the button and no field for a value.
    assert_eq!(seen["document_fields"], 0, "{seen}");
    assert!(text("document_runs").contains("takes no values"), "{seen}");
    // The owner of a script sees the values of a run.
    assert!(
        text("owner_script_run").contains("key = private-value"),
        "{seen}"
    );
    // A viewer of a script has the Runs and Parameters tabs and not Schedule, sees the
    // run and its log, and no button and no value.
    // The parts are one list and the screens another: a part may share its
    // name with a screen. A viewer of a script is drawn the parts that hold a
    // screen it may open: Logs, Versions and the like are refused to it.
    let parts = |value: &serde_json::Value| -> Vec<String> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        parts(&seen["viewer_parts"]),
        ["Overview", "Deploys", "Settings"],
        "{seen}"
    );
    for kind in ["service", "document", "script"] {
        assert_eq!(
            parts(&seen["parts"][kind]),
            ["Overview", "Deploys", "Logs", "Access", "Settings"],
            "{kind}: {seen}"
        );
    }
    let viewer = tabs("viewer_tabs");
    assert!(viewer.contains(&"Runs".to_owned()), "{seen}");
    assert!(
        !viewer.contains(&"Schedule".to_owned()) && viewer.contains(&"Parameters".to_owned()),
        "{seen}"
    );
    // The notification is for collaborators and owners, of a service too.
    assert!(!viewer.contains(&"Notifications".to_owned()), "{seen}");
    for kind in ["service", "document", "script"] {
        assert!(
            tabs_of(&seen, kind).contains(&"Notifications".to_owned()),
            "{kind}: {seen}"
        );
    }
    // The Parameters tab says the declarations are not for a viewer, shows the
    // variants, and has no button.
    assert!(
        text("viewer_params").contains("does not let you read the parameters it declares")
            && text("viewer_params").contains("Variants"),
        "{seen}"
    );
    assert_eq!(seen["viewer_params_buttons"], json!([]), "{seen}");
    assert!(text("viewer_runs").contains("succeeded"), "{seen}");
    assert_eq!(seen["viewer_runs_buttons"], json!([]), "{seen}");
    assert_eq!(seen["viewer_run_buttons"], json!([]), "{seen}");
    let one = text("viewer_run");
    assert!(
        one.contains("the first line") && one.contains("the last line"),
        "{one}"
    );
    assert!(
        !one.contains("private-value") && !one.contains("Parameters"),
        "{one}"
    );
    assert!(
        !text("viewer_schedule_address").contains("Schedule"),
        "{seen}"
    );
    // The viewer opens the Status tab twice (the space, and the address of a
    // Schedule tab that is not shown, which falls back to Status). The Hub shows
    // the instances to collaborators only, so the page does not ask for them,
    // and nothing is refused.
    assert_eq!(seen["console_errors"], json!([]), "{seen}");
}

/// Whether the browser of this run says on its console that the Hub refused
/// a request (Chromium does; Firefox and WebKit do not).
fn reports_refusals(seen: &serde_json::Value) -> bool {
    seen["browser_name"] == "chromium"
}

fn tabs_of(seen: &serde_json::Value, kind: &str) -> Vec<String> {
    seen["tabs"][kind]
        .as_array()
        .unwrap()
        .iter()
        .map(|tab| tab.as_str().unwrap().to_owned())
        .collect()
}

/// What is typed for a secret: no page, address or storage of the browser may
/// ever hold it.
const SECRET_VALUE: &str = "hunter2-the-secret-value-9f3a";

#[test]
fn the_dashboard_changes_settings_secrets_access_integrations_and_rolls_back_by_reviews() {
    use openseat_store::conformance::integrations::integration;
    use openseat_store::conformance::{bundle, version};
    use openseat_store::model::SpaceRole;
    use openseat_store::repo::{
        AccessRepo, BackendRepo, DeploymentRepo, IntegrationRepo, SpaceRepo,
    };
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let bob = hub.person("bob", "publisher");
    let dave = hub.person("dave", "publisher");
    hub.person("carol", "publisher");
    hub.group("analysts", &["carol"]);
    let space = hub.add_space("report", "alice", Visibility::Private, None, "fastapi", 1);
    hub.grant_user(space, "alice", SpaceRole::Owner);
    let plain = hub.add_space("plain", "alice", Visibility::Private, None, "fastapi", 1);
    hub.grant_user(plain, "alice", SpaceRole::Owner);
    hub.grant_user(space, "bob", SpaceRole::Viewer);
    hub.grant_user(space, "dave", SpaceRole::Collaborator);
    // Three kept versions: the second serves; the third was built on no
    // backend, so the Hub cannot activate it.
    hub.runtime.block_on(async {
        let store = &hub.app.store;
        let mut row = store.space(space).await.unwrap().unwrap();
        let bundle = bundle(&row, &"a".repeat(64));
        store.insert_bundle(&bundle).await.unwrap();
        let mut ids = Vec::new();
        for backend in [Some("testing"), Some("testing"), None] {
            let mut made = version(&bundle);
            made.backend = backend.map(str::to_owned);
            store.insert_version(&made).await.unwrap();
            ids.push(made.id);
        }
        row.active_version_id = Some(ids[1]);
        store.update_space(&row).await.unwrap();
        store.record_space_backend(space, "testing").await.unwrap();
        store.insert_integration(&integration("gh")).await.unwrap();
    });
    let seen = drive(
        "dashboard_reviews.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "owner": alice.cookie,
            "viewer": bob.cookie,
            "collaborator": dave.cookie,
            "password": plain_hub::PASSWORD,
            "space": "report",
            "plain": "plain",
            "secret": SECRET_VALUE,
            "user": "carol",
            "group": "analysts",
            "integration": "gh",
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();
    let list = |key: &str| -> Vec<String> {
        seen[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap().to_owned())
            .collect()
    };

    // Who sees what. The owner has every part; a collaborator all but Access;
    // a viewer none of the four, and an address of one leads to the status.
    let four = ["Settings", "Secrets", "Access", "Integrations"];
    for part in four {
        assert!(list("owner_tabs").contains(&part.to_owned()), "{seen}");
        assert!(!list("viewer_tabs").contains(&part.to_owned()), "{seen}");
    }
    assert!(
        !list("collaborator_tabs").contains(&"Access".to_owned()),
        "{seen}"
    );
    for part in ["Settings", "Secrets", "Integrations"] {
        assert!(
            list("collaborator_tabs").contains(&part.to_owned()),
            "{seen}"
        );
    }
    assert!(
        list("viewer_version_buttons").is_empty(),
        "{}",
        seen["viewer_version_buttons"]
    );
    assert!(
        !text("viewer_secrets_address").contains("Set a secret"),
        "{seen}"
    );
    assert!(
        !text("collaborator_access_address").contains("Give a user or a group a role"),
        "{seen}"
    );

    // Rolling back: the buttons are on the versions that do not serve; one the
    // Hub refuses is refused where the person is; the other goes to the Hub's
    // page, says what changes, and the browser comes back to the versions.
    assert_eq!(
        list("version_buttons")
            .iter()
            .filter(|b| *b == "Roll back")
            .count(),
        2,
        "{seen}"
    );
    assert_eq!(seen["rollback_refused_here"], true, "{seen}");
    assert!(
        text("rollback_refused").contains("backend.mismatch"),
        "{seen}"
    );
    let review = text("rollback_review");
    assert!(
        review.contains("goes back to version 1, which serves instead of version 2")
            && !review.contains("Type your password again"),
        "{review}"
    );
    assert_eq!(seen["rollback_back_on_versions"], true, "{seen}");

    // Settings: a malformed value is stopped on the screen; a setting of the
    // first strength is agreed to with one button, one that needs the
    // password with the password.
    assert_eq!(seen["settings_malformed_here"], true, "{seen}");
    assert!(
        text("settings_review").contains("capacity.max_instances")
            && !text("settings_review").contains("Type your password again"),
        "{seen}"
    );
    assert_eq!(text("settings_after"), "3", "{seen}");
    assert!(
        text("settings_strong_review").contains("Type your password again"),
        "{seen}"
    );

    // A switch that is not set: Default, On and Off, and nothing to return from.
    assert_eq!(seen["flag_states"], 3, "{seen}");
    assert_eq!(seen["flag_return"], 0, "{seen}");

    // Secrets: strong; the value is on no page, address or storage; only the
    // one call that prepared the review carried it.
    let review = text("secret_review");
    assert!(
        review.contains("API_KEY") && review.contains("Type your password again"),
        "{review}"
    );
    assert!(!review.contains(SECRET_VALUE), "{review}");
    // A password manager is asked to leave both fields alone.
    let fields = seen["secret_fields"].as_array().unwrap();
    assert_eq!(fields[0]["autocomplete"], "off", "{seen}");
    assert_eq!(fields[1]["autocomplete"], "off", "{seen}");
    for field in fields {
        assert_eq!(field["onep"], true, "{seen}");
        assert_eq!(field["lp"], "true", "{seen}");
    }
    let leaks = &seen["secret_leaks"];
    for place in ["page", "session", "local", "url"] {
        assert_eq!(leaks[place], false, "{place}: {seen}");
    }
    assert!(!text("secrets_after").contains(SECRET_VALUE), "{seen}");
    // Nor is it in the HTML of the Hub's page of the review, nor of the one
    // that waits unagreed; and the row the Hub keeps for that one holds it
    // sealed, not as typed.
    for key in [
        "secret_review_html",
        "unsent_review_html",
        "unsent_review_text",
    ] {
        assert!(!text(key).contains(SECRET_VALUE), "{key}");
    }
    assert!(text("unsent_review_text").contains("UNSENT_KEY"), "{seen}");
    let row = hub.runtime.block_on(async {
        use openseat_store::repo::ReviewRepo;
        hub.app
            .store
            .review(&text("unsent_review_id"))
            .await
            .unwrap()
            .expect("the review waits")
    });
    assert!(row.used_at.is_none() && row.outcome.is_none());
    assert!(row.changes.contains("UNSENT_KEY"), "{}", row.changes);
    assert!(
        !row.changes.contains(SECRET_VALUE),
        "the review row holds the value as typed"
    );
    assert!(row.changes.contains("sealed"), "{}", row.changes);
    let carriers = seen["posts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["body"].as_str().unwrap().contains(SECRET_VALUE))
        .count();
    // The call of each of the two reviews, and no other.
    assert_eq!(carriers, 2, "{}", seen["posts"]);
    assert!(
        text("secret_delete_review").contains("API_KEY")
            && !text("secret_delete_review").contains("Type your password again"),
        "{seen}"
    );

    // Access: each change is strong and in words, and the Hub holds the result.
    assert!(
        text("access_visibility_review").contains("Type your password again"),
        "{seen}"
    );
    assert!(
        text("access_visibility_after").contains("All users"),
        "{seen}"
    );
    assert!(
        text("access_rule_review").contains("carol")
            && text("access_group_review").contains("analysts"),
        "{seen}"
    );
    assert!(
        text("access_after").contains("carol") && text("access_after").contains("analysts"),
        "{seen}"
    );
    assert!(!text("access_end").contains("analysts"), "{seen}");
    let (visibility, rules) = hub.runtime.block_on(async {
        let row = hub.app.store.space(plain).await.unwrap().unwrap();
        let rules = hub.app.store.list_access_rules(plain).await.unwrap();
        (row.visibility, rules.len())
    });
    assert_eq!(visibility, Visibility::AllUsers);
    // The owner and carol; the group's rule is taken away.
    assert_eq!(rules, 2);

    // Integrations: attached and detached by strong reviews.
    assert!(
        text("attach_review").contains("gh")
            && text("attach_review").contains("Type your password again"),
        "{seen}"
    );
    assert!(text("attach_review").contains("for its viewers"), "{seen}");
    assert!(
        text("row_before").contains("Not connected")
            && text("row_before").contains("Each viewer's own"),
        "{seen}"
    );
    assert!(text("integrations_after").contains("gh"), "{seen}");

    // Nothing but reviews, and the token's own exchange, was asked of the Hub;
    // every outcome was shown on the part that made the review.
    for post in seen["posts"].as_array().unwrap() {
        let post = post["line"].as_str().unwrap();
        assert!(
            post == "POST /api/v1/reviews"
                || post.ends_with("/dashboard-token")
                || post.ends_with("/dashboard-token/renew"),
            "{post}"
        );
    }
    assert!(seen["overflow_at_320"].as_i64().unwrap() <= 0, "{seen}");
    assert_eq!(seen["final_storage"], "{}", "{seen}");
    for error in seen["console_errors"].as_array().unwrap() {
        assert!(
            error
                .as_str()
                .unwrap()
                .starts_with("Failed to load resource: the server responded with a status of 4"),
            "{error}"
        );
    }
}

#[test]
fn the_dashboard_counts_the_tokens_life_by_expires_in_and_assumes_five_minutes_without_one() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let seen = drive(
        "dashboard_token_life.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": alice.cookie,
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    // The Hub's own answer carries the life in seconds.
    let hub_says = seen["exact"]["answer"]["expires_in"].as_u64();
    assert!(hub_says.is_some_and(|s| (1..=3600).contains(&s)), "{seen}");
    // 125 seconds, less the two minutes the dashboard renews before the end:
    // the call made after seven seconds renews the token, once.
    let renewals = seen["exact"]["renewals"].as_array().unwrap();
    assert_eq!(renewals.len(), 1, "{seen}");
    assert!(renewals[0].as_i64().unwrap() >= 5000, "{seen}");
    // With no `expires_in` (and no readable `Date`), five minutes are assumed:
    // nothing is renewed so soon.
    assert!(
        seen["assumed"]["answer"]["has_token"].as_bool().unwrap(),
        "{seen}"
    );
    assert_eq!(seen["assumed"]["renewals"], json!([]), "{seen}");
}

#[test]
fn the_dashboard_has_its_name_its_wordmark_and_a_title_for_each_screen() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    let seen = drive(
        "dashboard_shell.cjs",
        &json!({
            "part": "names",
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": alice.cookie,
            "admin": hub.cookie_of("admin"),
            "space": "report",
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");

    // The wordmark is a link to the first screen with three spans, as the
    // theme makes them, and nothing else.
    let wordmark = &seen["wordmark"];
    assert_eq!(wordmark["href"], "#/", "{seen}");
    assert_eq!(wordmark["text_nodes"], 0, "{seen}");
    assert!(
        seen["wordmark_gap"].as_f64().expect("the gap") >= 5.0,
        "{seen}"
    );
    let kids = wordmark["children"].as_array().expect("the wordmark");
    assert_eq!(kids.len(), 3, "{seen}");
    let want = [
        ("wordmark-name", None, None, "OpenSeat"),
        (
            "wordmark-ipa",
            Some("img"),
            Some("pronounced open seat"),
            "/\u{259}u.p\u{259}n'si:t/",
        ),
        ("product", None, None, "Dashboard"),
    ];
    for (kid, (class, role, label, text)) in kids.iter().zip(want) {
        assert_eq!(kid["tag"], "SPAN", "{kid}");
        assert_eq!(kid["class"], class, "{kid}");
        assert_eq!(kid["role"].as_str(), role, "{kid}");
        assert_eq!(kid["label"].as_str(), label, "{kid}");
        assert_eq!(kid["text"], text, "{kid}");
    }

    // A title for each screen.
    let titles = &seen["titles"];
    assert_eq!(titles["#/"], "Spaces \u{b7} OpenSeat dashboard", "{seen}");
    assert_eq!(
        titles["#/spaces/report/logs"], "Logs \u{b7} report \u{b7} OpenSeat dashboard",
        "{seen}"
    );
    assert_eq!(
        titles["#/admin/groups"], "Groups \u{b7} Administration \u{b7} OpenSeat dashboard",
        "{seen}"
    );
    assert_eq!(
        titles["#/nowhere/at/all"], "Not found \u{b7} OpenSeat dashboard",
        "{seen}"
    );
    // Foreign text in a title is made visible: no control character.
    let hostile = titles["#/spaces/%1b%5b31m"].as_str().unwrap();
    assert!(
        hostile.chars().all(|c| !c.is_control()) && hostile.contains('\u{241b}'),
        "{hostile:?}"
    );

    // At 320 px the pronunciation is one pixel wide and still named, and the
    // page does not scroll sideways.
    let narrow = &seen["at_320"];
    assert_eq!(narrow["ipa_width"], 1.0, "{seen}");
    assert_eq!(narrow["ipa_label"], "pronounced open seat", "{seen}");
    assert_eq!(narrow["product_width"], 1.0, "{seen}");
    assert_eq!(narrow["overflow"], 0, "{seen}");
    // The administrator's whole menu: 3 links, 10 of the administration and 2
    // of the account. In a low window the sidebar scrolls.
    for height in ["800", "600"] {
        let sidebar = &seen["sidebar"][height];
        assert_eq!(sidebar["links"], 15, "{height}: {seen:#}");
        assert_eq!(sidebar["over"], json!([]), "{height}: {seen:#}");
        assert_eq!(sidebar["end"], true, "{height}: {seen:#}");
        assert_eq!(sidebar["sideways"], 0, "{height}: {seen:#}");
    }
    // The one thing the browser objected to: the Hub's 404 for the space whose
    // name is a control character, which the page asked for and showed.
    complaints_are(&seen, vec![refused("404 (Not Found)")]);
}

#[test]
fn the_live_regions_are_there_from_the_first_paint_and_are_kept_across_screens() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    let seen = drive(
        "dashboard_shell.cjs",
        &json!({
            "part": "regions",
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": alice.cookie,
            "space": "report",
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");

    // Before the script runs the page has both regions and its heading.
    let shell = &seen["shell_without_script"];
    assert_eq!(shell["note_role"], "status", "{seen}");
    assert_eq!(shell["alert_role"], "alert", "{seen}");
    assert_eq!(shell["view_heading"], "OpenSeat dashboard", "{seen}");
    // The same two nodes stay in the page across the screens.
    assert_eq!(seen["kept"]["note"], true, "{seen}");
    assert_eq!(seen["kept"]["alert"], true, "{seen}");

    // A refusal is in the assertive region and once in the tab, which has no
    // role of its own; the next screen clears both.
    let said = &seen["refused"];
    assert_eq!(
        said["alert_text"], "The Hub is resting. (server.unavailable)",
        "{seen}"
    );
    assert_eq!(said["alert_role"], "alert", "{seen}");
    assert_eq!(said["tab_occurrences"], 1, "{seen}");
    assert_eq!(said["tab_alerts"], 0, "{seen}");
    assert_eq!(said["page_alerts"], 1, "{seen}");
    let after = &seen["after_next_screen"];
    assert_eq!(after["alert_text"], "", "{seen}");
    assert_eq!(after["page_text"], false, "{seen}");

    // Back from a review the outcome is in the status region and the keyboard
    // is there.
    let back = &seen["back_from_review"];
    assert_eq!(back["active"], "note", "{seen}");
    assert_eq!(back["note_tabindex"], "-1", "{seen}");
    assert_eq!(back["note_text"], "The change was made.", "{seen}");
    // What the test provoked: the blocked script (twice, as the request and as
    // the console says it), the 404 of a space that is not there and the 503 it
    // made the Hub give.
    let expected = vec![
        "failed: /assets/app.js net::ERR_FAILED".to_owned(),
        "Failed to load resource: net::ERR_FAILED".to_owned(),
        refused("404 (Not Found)"),
        refused("503 (Service Unavailable)"),
    ];
    complaints_are(&seen, expected);
}

#[test]
fn a_refusal_shows_the_hubs_message_its_code_and_a_link_to_its_entry() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    let seen = drive(
        "dashboard_shell.cjs",
        &json!({
            "part": "errors",
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": alice.cookie,
            "space": "report",
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let entry = "https://trueopenseat.github.io/openseat/dev/reference/troubleshooting/#";

    // A known code: the message, the code as a link to its entry, and nothing
    // that leaks the page's address.
    let known = &seen["forbidden"];
    assert_eq!(
        known["text"], "You may not do that. (auth.forbidden)",
        "{seen}"
    );
    assert_eq!(known["links"].as_array().unwrap().len(), 1, "{seen}");
    let link = &known["links"][0];
    assert_eq!(link["text"], "auth.forbidden", "{seen}");
    assert_eq!(link["href"], format!("{entry}authforbidden"), "{seen}");
    assert_eq!(link["rel"], "noreferrer noopener", "{seen}");
    // A code the dashboard does not know still has the form of a code: a link.
    let unknown = &seen["unknown"]["links"][0];
    assert_eq!(unknown["text"], "future.code", "{seen}");
    assert_eq!(unknown["href"], format!("{entry}futurecode"), "{seen}");
    // A code that is markup is text: no link, no element.
    let hostile = &seen["hostile"];
    assert_eq!(hostile["links"], json!([]), "{seen}");
    assert_eq!(hostile["images"], 0, "{seen}");
    assert!(
        hostile["text"].as_str().unwrap().contains("<img src=x>"),
        "{seen}"
    );
    // The refusal that asks for a new sign-in: the message, the hint, and the
    // button.
    let fresh = &seen["fresh"];
    assert_eq!(
        fresh["text"],
        "Sign in first. (auth.fresh_signin_required) This needs a sign-in within the last 15 minutes. Sign in again, and you come back to this screen. Sign in again",
        "{seen}"
    );
    assert_eq!(fresh["buttons"], json!(["Sign in again"]), "{seen}");
    // The four refusals the script made the Hub give: two 403 and two 500.
    let expected = vec![
        refused("403 (Forbidden)"),
        refused("403 (Forbidden)"),
        refused("500 (Internal Server Error)"),
        refused("500 (Internal Server Error)"),
    ];
    complaints_are(&seen, expected);
}

#[test]
fn an_empty_list_says_why_and_what_to_do() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let dave = hub.person("dave", "publisher");
    let bob = hub.person("bob", "viewer");
    let carol = hub.person("carol", "viewer");
    hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    hub.add_space("shared", "alice", Visibility::AllUsers, None, "static", 1);
    let seen = drive(
        "dashboard_shell.cjs",
        &json!({
            "part": "empty",
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "owner": alice.cookie,
            "publisher": dave.cookie,
            "viewer": bob.cookie,
            "reader": carol.cookie,
            "space": "report",
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let first = |key: &str| seen[key][0].clone();

    // A publisher is told how to make a space, with the command in code.
    let publisher = first("publisher_list");
    assert_eq!(
        publisher["text"],
        "You have no spaces. | Deploy one with openseat deploy from the project's folder.",
        "{seen}"
    );
    assert_eq!(publisher["commands"], json!(["openseat deploy"]), "{seen}");
    // A viewer is told whom to ask, and no command.
    let viewer = first("viewer_list");
    assert_eq!(
        viewer["text"], "You have no spaces. | Ask the owner of a space to give you access.",
        "{seen}"
    );
    assert_eq!(viewer["commands"], json!([]), "{seen}");

    // The owner's parts of a space with nothing in it.
    let deploy = "Deploy one with openseat deploy from the project's folder.";
    for (part, why) in [
        ("tab_versions", "No version yet."),
        ("tab_deployments", "No deployment yet."),
    ] {
        assert_eq!(
            first(part)["text"],
            format!("{why} | {deploy}"),
            "{part}: {seen}"
        );
    }
    assert_eq!(
        first("tab_status")["text"],
        format!("No instance runs. | {deploy}"),
        "{seen}"
    );
    assert_eq!(
        first("tab_access")["text"],
        "No rule gives a user or a group a role. | Give one here, or with openseat access grant.",
        "{seen}"
    );
    assert_eq!(
        first("tab_secrets")["text"],
        "The space has no secret. | Set one here, or with openseat secrets set.",
        "{seen}"
    );
    assert_eq!(
        first("tab_integrations")["text"],
        "This Hub has no integration. | An administrator of the Hub adds them.",
        "{seen}"
    );
    assert_eq!(
        first("tab_source")["text"],
        "The space has no Git source. | Set one here, or with openseat source set.",
        "{seen}"
    );

    // Someone who may only read a space is offered nothing to do in it: no
    // command and no "here", whichever part they open. (The Hub gives them the
    // facts of the space and nothing else of it, so the parts say so or show
    // its refusal.)
    for part in ["status", "versions", "deployments", "source"] {
        let text = seen[format!("viewer_text_{part}")].as_str().unwrap();
        assert!(
            !text.contains("openseat ")
                && !text.contains("here, or with")
                && !text.contains("Deploy one"),
            "{part}: {text}"
        );
        assert_eq!(seen[format!("viewer_{part}")], json!([]), "{part}: {seen}");
    }
    assert!(
        seen["viewer_text_status"]
            .as_str()
            .unwrap()
            .contains("Your role in this space does not let you see its instances."),
        "{seen}"
    );

    // The header names the state once.
    for (state, said) in [
        ("failed", ""),
        ("starting", "The first instance is starting. "),
        ("serving", ""),
    ] {
        let header = &seen[format!("header_{state}")];
        let host = header["host"].as_str().unwrap();
        assert_eq!(
            header["line"],
            format!("{state} {said}{host}"),
            "{state}: {seen}"
        );
        // The address is text, with the host; the one link to the app is the
        // button, whose address is the one the Hub gave.
        assert_eq!(header["address"], host, "{state}: {seen}");
        assert_eq!(header["open_href"], header["href"], "{state}: {seen}");
    }
    // What the browser objected to is what the script made the Hub give: the
    // 409 of a space with no source (the code the screen reads as empty), and
    // the three parts a reader of a space may not open.
    assert_eq!(
        seen["refusals"],
        json!([
            "409 /api/v1/spaces/report/source",
            "403 /api/v1/spaces/shared/versions",
            "403 /api/v1/spaces/shared/deployments",
            "403 /api/v1/spaces/shared/source"
        ]),
        "{seen}"
    );
    complaints_are(
        &seen,
        vec![
            refused("409 (Conflict)"),
            refused("403 (Forbidden)"),
            refused("403 (Forbidden)"),
            refused("403 (Forbidden)"),
        ],
    );
}

/// Starts a Hub with one space of the publisher's and drives one part of the
/// shell script against it.
fn shell(part: &str) -> serde_json::Value {
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    let seen = drive(
        "dashboard_shell.cjs",
        &json!({
            "part": part,
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": alice.cookie,
            "space": "report",
        }),
        String::new,
    );
    assert_eq!(seen["ok"], true, "{seen:#}");
    seen
}

#[test]
fn the_skip_link_keeps_the_screen_and_moves_the_keyboard_to_main() {
    if skipped() {
        return;
    }
    let seen = shell("skip");
    let list = &seen["skip_list"];
    assert_eq!(list["reached"], "skip", "{seen}");
    assert_eq!(list["hash"], "#/", "{seen}");
    assert_eq!(list["heading"], "Spaces", "{seen}");
    assert_eq!(list["active"], "main", "{seen}");
    let versions = &seen["skip_versions"];
    assert_eq!(versions["hash"], "#/spaces/report/versions", "{seen}");
    assert_eq!(versions["heading"], "report", "{seen}");
    assert_eq!(versions["active"], "main", "{seen}");
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

#[test]
fn a_problem_is_not_drawn_over_by_a_screen_that_is_still_loading() {
    if skipped() {
        return;
    }
    let seen = shell("loading");
    let after = &seen["after_problem"];
    let view = after["view"].as_str().unwrap();
    assert!(view.contains("Stopped for the test."), "{seen}");
    assert!(!view.contains("Nothing is deployed"), "{seen}");
    assert_eq!(after["title"], "OpenSeat dashboard", "{seen}");
    assert_eq!(after["alert"], "Stopped for the test.", "{seen}");
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

#[test]
fn a_review_outcome_is_said_and_one_that_comes_late_does_not_take_the_keyboard() {
    if skipped() {
        return;
    }
    let seen = shell("review");
    assert_eq!(seen["review_now"]["note"], "The change was made.", "{seen}");
    assert_eq!(seen["review_now"]["active"], "note", "{seen}");
    let late = &seen["review_late"];
    assert_eq!(late["note"], "", "{seen}");
    assert_eq!(late["heading"], "report", "{seen}");
    assert_eq!(late["active"], "H1:", "{seen}");
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

#[test]
fn every_refusal_of_a_screen_is_announced_and_two_in_one_screen_both() {
    if skipped() {
        return;
    }
    let seen = shell("alerts");
    assert_eq!(
        seen["notify_alert"], "Notify is resting. (server.unavailable)",
        "{seen}"
    );
    let both = seen["params_alert"].as_array().unwrap();
    assert_eq!(both.len(), 2, "{seen}");
    let all = both
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect::<Vec<_>>()
        .join("|");
    assert!(
        all.contains("Parameters are resting.") && all.contains("Variants are resting."),
        "{seen}"
    );
    // The Overview's two cards each say their refusal, in the card and aloud.
    let spoken = seen["overview_alert"].as_array().unwrap().len();
    assert_eq!(spoken, 2, "{seen}");
    let cards = seen["overview_cards"].as_array().unwrap();
    assert_eq!(cards.len(), 2, "{seen}");
    let said = cards
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect::<Vec<_>>()
        .join("|");
    assert!(
        said.contains("Instances are resting.") && said.contains("Lines are resting."),
        "{seen}"
    );
    // Five refusals of the Hub, 503 each.
    complaints_are(&seen, vec![refused("503 (Service Unavailable)"); 5]);
}

#[test]
fn a_long_code_wraps_at_320_pixels() {
    if skipped() {
        return;
    }
    let seen = shell("long");
    assert_eq!(seen["long_code"]["links"], 1, "{seen}");
    assert!(
        seen["long_code"]["overflow"].as_i64().unwrap() <= 0,
        "{seen}"
    );
    complaints_are(&seen, vec![refused("500 (Internal Server Error)")]);
}

/// EL5: the screen of a deployment that migrates its database: its words, its
/// cancelling, and a message that is longer than a line.
#[test]
fn a_deployment_shows_its_migration_and_is_cancelled_while_the_hub_would() {
    if skipped() {
        return;
    }
    let seen = shell("deployment");
    let at = |key: &str, field: &str| seen[key][field].as_str().unwrap_or_default().to_owned();
    let list = |key: &str, field: &str| -> Vec<String> {
        let all = seen[key][field].as_array().unwrap().iter();
        all.map(|b| b.as_str().unwrap().to_owned()).collect()
    };
    let buttons = |key: &str| list(key, "buttons");
    const OFFER: &str = "Cancel the deployment";
    const PART: &str = "A part of the changes may already be in the database, and the Hub does \
                        not undo them. The next deployment runs the migration again.";

    assert_eq!(at("queued", "state"), "queued", "{seen:#}");
    assert_eq!(buttons("queued"), [OFFER], "{seen:#}");
    // The question has the keyboard, and follows the deployment.
    let early = at("asks_early", "asks");
    assert!(early.starts_with("Cancel this deployment?"), "{early}");
    assert!(!early.contains("database"), "{early}");
    assert_eq!(at("asks_early", "active"), early);
    assert_eq!(buttons("asks_early"), [OFFER, "Let it go on"]);
    let migrating = at("asks_migrating", "asks");
    assert!(
        migrating.contains("It is migrating the database."),
        "{migrating}"
    );
    assert!(migrating.contains(PART), "{migrating}");
    assert_eq!(at("asks_migrating", "state"), "migrating the database");
    assert_eq!(
        list("asks_migrating", "phases"),
        [
            "restore: started",
            "restore: succeeded",
            "database migration: started"
        ]
    );
    // No is no.
    assert_eq!(buttons("let_go"), [OFFER]);
    assert_eq!(at("let_go", "active"), OFFER);
    assert_eq!(seen["asked_before"], 0, "{seen:#}");
    // Yes asks once, and offers nothing more.
    assert_eq!(seen["asked_times"], 1, "{seen:#}");
    assert_eq!(buttons("asked"), Vec::<String>::new());
    let end = at("cancelled", "text");
    assert!(
        end.contains("Ended: cancelled. the deployment was cancelled during its migration."),
        "{end}"
    );
    assert!(!end.contains("Cancel asked."), "{end}");

    // One that ended first shows its true end, whatever the Hub answered.
    for (key, says) in [
        ("ended_first", "Ended: succeeded."),
        (
            "refused_after_its_end",
            "Ended: failed. It had failed already.",
        ),
    ] {
        let text = at(key, "text");
        assert!(text.contains(says), "{key}: {text}");
        assert!(
            !text.contains("resting") && !text.contains("asked"),
            "{key}: {text}"
        );
        assert_eq!(buttons(key), Vec::<String>::new(), "{key}");
        assert_eq!(at(key, "active"), says, "{key}");
    }
    assert!(
        at("asks_after", "asks").ends_with(
            "The migration of this deployment succeeded, and its changes stay in the database."
        ),
        "{seen:#}"
    );
    assert_eq!(buttons("too_late"), Vec::<String>::new(), "{seen:#}");
    assert_eq!(
        at("too_late", "active"),
        "It is too late to cancel it: it is activating.",
        "{seen:#}"
    );

    // A refusal is said, and it can be asked again.
    assert!(at("refused", "text").contains("The Hub is resting. (server.unavailable)"));
    assert_eq!(buttons("refused"), [OFFER], "{seen:#}");
    // Not offered: ended, in a state of a later release, or not allowed.
    for key in ["over", "unknown", "may_not"] {
        assert_eq!(buttons(key), Vec::<String>::new(), "{key}: {seen:#}");
    }
    assert_eq!(at("over", "state"), "succeeded");
    assert_eq!(at("unknown", "state"), "rehearse");
    assert_eq!(list("unknown", "phases"), ["rehearse: started"]);

    // The message whole, as text, with its line breaks.
    let hint = seen["hint"].as_str().unwrap();
    let closed = &seen["long_closed"];
    assert_eq!(closed["open"], false, "{closed:#}");
    assert_eq!(closed["seen"], false, "{closed:#}");
    let line = closed["line"].as_str().unwrap();
    assert!(
        line.starts_with("Ended: failed. The instance was not ready"),
        "{line}"
    );
    assert!(line.ends_with('…') && line.chars().count() < 430, "{line}");
    let open = &seen["long_open"];
    assert_eq!(open["seen"], true, "{open:#}");
    assert_eq!(open["text"], hint.trim_end(), "{open:#}");
    assert_eq!(open["images"], 0, "{open:#}");
    assert_eq!(open["pwned"], json!(null), "{open:#}");
    assert!(open["overflow"].as_i64().unwrap() <= 0, "{open:#}");
    assert_eq!(seen["long_focus"], "PRE", "{seen:#}");
    // Not without a limit, and the cut is said.
    let longest = &seen["longest"];
    assert_eq!(longest["length"], 20_001, "{longest:#}");
    assert!(
        longest["note"]
            .as_str()
            .unwrap()
            .contains("only its beginning")
    );
    assert!(longest["overflow"].as_i64().unwrap() <= 0, "{longest:#}");
    // Short and of several lines: open at once.
    let short = &seen["short_lines"];
    assert_eq!(short["open"], true, "{short:#}");
    assert_eq!(short["text"], "Two lines:\n  the second⟨202e⟩", "{short:#}");

    let cell = |key: &str, row: usize, cell: usize| seen[key][row][cell].clone();
    assert_eq!(
        cell("deployments", 0, 1),
        "migrating the database",
        "{seen:#}"
    );
    assert_eq!(cell("deployments", 0, 2), "database migration", "{seen:#}");
    assert_eq!(cell("deployments", 1, 1), "rehearsing", "{seen:#}");
    assert_eq!(cell("deployments", 1, 2), "rehearse", "{seen:#}");
    for (row, says) in [
        "Elixir 1.18.4, Erlang/OTP 27.3.4",
        "Elixir 1.18.4",
        "Elixir of a version that is not known",
        "Rust 1.97.0",
        "9.9",
        "3.13.1",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(cell("versions", row, 5), says, "{seen:#}");
    }
    let provided = json!(["SECRET_KEY_BASE is provided by the Hub"]);
    for (key, rows) in [("secrets", 1), ("no_secrets", 0)] {
        let secrets = &seen[key];
        assert_eq!(secrets["provided"], provided, "{secrets:#}");
        assert_eq!(secrets["controls"], 0, "{secrets:#}");
        assert_eq!(
            secrets["rows"].as_array().unwrap().len(),
            rows,
            "{secrets:#}"
        );
    }
    assert_eq!(cell("runs", 0, 2), "database migration", "{seen:#}");
    assert_eq!(cell("runs", 0, 8), "", "{seen:#}");
    assert_eq!(cell("runs", 1, 1), "eclipsed", "{seen:#}");
    assert_eq!(seen["run"]["buttons"], json!([]), "{seen:#}");
    complaints_are(&seen, vec![refused("503 (Service Unavailable)"); 2]);
}

/// RS7: a version whose program its publisher uploaded says so, beside the ones
/// that run with an interpreter or that the Hub built.
#[test]
fn a_version_shows_an_uploaded_program() {
    if skipped() {
        return;
    }
    let seen = shell("programs");
    let sha = format!("0123456789ab{}", "c".repeat(52));
    let marked = "<b onclick=\"x\">bold</b>";
    let rows = seen["rows"].as_array().unwrap();
    for (row, short, whole) in [(0, "<b onclick=\"", marked), (1, "0123456789ab", &*sha)] {
        let row = &rows[row];
        assert_eq!(
            row["seen"],
            format!("Uploaded program {short}…"),
            "{seen:#}"
        );
        assert_eq!(
            row["read"],
            format!("Uploaded program SHA-256 {whole}"),
            "{seen:#}"
        );
        assert_eq!(
            row["titles"],
            json!([format!("SHA-256 {whole}")]),
            "{seen:#}"
        );
    }
    for (row, says) in [
        (2, "Rust 1.97.0"),
        (3, "Elixir 1.18.4, Erlang/OTP 27.3.4"),
        (4, "3.13.1"),
    ] {
        assert_eq!(rows[row]["seen"], says, "{seen:#}");
        assert_eq!(rows[row]["read"], says, "{seen:#}");
        assert_eq!(rows[row]["titles"], json!([]), "{seen:#}");
    }
    for row in rows {
        // The hash is text, and the marker offers no action.
        assert_eq!(row["bold"], 0, "{seen:#}");
        assert_eq!(row["controls"], 0, "{seen:#}");
    }

    const BUILT_ELSEWHERE: &str = "was uploaded. The Hub did not build it.";
    const UNREAD: &str = "Where the program of this version came from could not be read.";
    let text = |key: &str| seen[key]["text"].as_str().unwrap().to_owned();
    assert!(
        text("serves_uploaded").contains(&format!("The program that serves {BUILT_ELSEWHERE}")),
        "{seen:#}"
    );
    assert!(
        text("runs_uploaded").contains(&format!("The program that runs {BUILT_ELSEWHERE}")),
        "{seen:#}"
    );
    for key in ["serves_built", "serves_interpreter", "nothing", "unread"] {
        assert!(!text(key).contains("uploaded"), "{key}: {seen:#}");
        assert_eq!(
            text(key).contains(UNREAD),
            key == "unread",
            "{key}: {seen:#}"
        );
    }
    assert_eq!(seen["nothing"]["asked"], 0, "{seen:#}");
    complaints_are(&seen, vec![refused("503 (Service Unavailable)")]);
}

#[test]
fn the_overview_counts_only_the_instances_that_run() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    // Every state of the API, one this dashboard does not know, and none.
    let cases: [(&[&str], &str); 6] = [
        (
            &[
                "exited", "ready", "lost", "starting", "draining", "ready", "crashed", "stopping",
                "exited",
            ],
            "2 running, 1 starting, 1 draining, 1 stopping, 2 exited, 1 crashed, 1 lost",
        ),
        (&["ready"], "1 running"),
        (&["ready", "exited"], "1 running, 1 exited"),
        (&["exited", "exited"], "0 running, 2 exited"),
        (&["at_rest", "ready"], "1 running, 1 at rest"),
        (&[], "0 running"),
    ];
    let seen = drive(
        "dashboard_shell.cjs",
        &json!({
            "part": "instances",
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": alice.cookie,
            "space": "report",
            "states": cases.iter().map(|(states, _)| states).collect::<Vec<_>>(),
        }),
        String::new,
    );
    assert_eq!(seen["ok"], true, "{seen:#}");
    for (n, (states, says)) in cases.iter().enumerate() {
        let card = &seen["counts"][n];
        assert_eq!(card["says"], *says, "{seen:#}");
        assert_eq!(card["rows"].as_array().unwrap().len(), states.len());
        assert_eq!(card["none"], states.is_empty(), "{seen:#}");
    }
    complaints_are(&seen, Vec::new());
}

#[test]
fn a_deployments_end_is_shown_once_and_nothing_writes_over_it() {
    if skipped() {
        return;
    }
    let seen = shell("deployment ends");
    let text = |key: &str| seen[key]["text"].as_str().unwrap().to_owned();
    let offers = |key: &str| !seen[key]["buttons"].as_array().unwrap().is_empty();
    // What the Hub answers to a cancel after the end changes nothing.
    for (key, end) in [
        ("late", "Ended: succeeded."),
        ("late_failure", "Ended: cancelled. It was cancelled."),
    ] {
        assert!(text(key).contains(end), "{key}: {seen:#}");
        for later in ["Cancel asked", "Asking the Hub", "resting"] {
            assert!(!text(key).contains(later), "{key}: {seen:#}");
        }
        assert!(!offers(key), "{key}: {seen:#}");
    }
    assert!(text("both_failed").contains("The Hub is resting."));
    assert!(offers("both_failed"), "{seen:#}");

    assert_eq!(seen["same_end"], json!([true]), "{seen:#}");
    // The run's facts and its end each hold the message; the first was opened.
    assert_eq!(seen["run_open"], json!([true, false]), "{seen:#}");

    assert!(!offers("no_record"), "{seen:#}");
    assert!(offers("no_record_phase"), "{seen:#}");
    assert_eq!(seen["no_record_phase"]["state"], "migrating the database");

    const CANNOT_TELL: &str = "This dashboard does not know the state \"rehearse\", so it \
                               cannot tell whether the deployment can still be cancelled.";
    assert!(text("cannot_tell").contains(CANNOT_TELL), "{seen:#}");
    assert!(!text("cannot_tell").contains("too late"), "{seen:#}");
    assert!(!offers("cannot_tell"), "{seen:#}");
    assert!(!text("can_again").contains("cannot tell"), "{seen:#}");
    assert!(offers("can_again"), "{seen:#}");

    assert!(
        text("no_result").contains("Ended: failed. It fell over."),
        "{seen:#}"
    );
    assert_eq!(seen["no_result"]["state"], "failed", "{seen:#}");
    assert!(!offers("no_result"), "{seen:#}");
    // Nothing follows it now, so no end is promised.
    for key in ["no_end", "no_end_asked"] {
        assert!(
            text(key).contains(
                "The log has ended. This page follows the deployment no more: load it again to \
                 see how it went on."
            ),
            "{key}: {seen:#}"
        );
        assert!(!text(key).contains("then ends"), "{key}: {seen:#}");
    }
    assert!(text("no_end_asked").contains("Cancel asked."), "{seen:#}");
    // Only what is taken away above moves the page.
    let scroll = &seen["scroll"];
    let at = |key: &str| scroll[key].as_i64().unwrap();
    assert_eq!(scroll["active"], "Ended: cancelled. It was cancelled.");
    assert!(at("before") > 300, "{scroll}");
    assert!(at("before") - at("after") < 60, "{scroll}");
    assert_eq!(
        seen["run_focus"],
        json!({"held": true, "at": 40}),
        "{seen:#}"
    );
    complaints_are(&seen, vec![refused("503 (Service Unavailable)"); 5]);
}

#[test]
fn a_part_a_space_does_not_show_is_titled_as_the_part_that_is() {
    if skipped() {
        return;
    }
    let seen = shell("title");
    let runs = &seen["service_runs"];
    assert_eq!(
        runs["title"], "Status \u{b7} report \u{b7} OpenSeat dashboard",
        "{seen}"
    );
    assert_eq!(runs["tab"], "Instances", "{seen}");
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

#[test]
fn the_log_of_one_instance_says_which_instance_it_is() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    let seen = drive(
        "dashboard_logs.cjs",
        &json!({
            "part": "header",
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "owner": alice.cookie,
            "admin": hub.cookie_of("admin"),
            "space": "report",
            "hostile": TITLE,
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");

    // The seven facts of the first instance, for its owner.
    let first = &seen["owner_first"];
    assert_eq!(first["label"], "Instance 3f2a19c0", "{seen}");
    let pairs = &first["pairs"];
    assert_eq!(
        pairs["Instance"], "3f2a19c0-1111-4222-8333-444455556666",
        "{seen}"
    );
    assert_eq!(pairs["Version"], "2", "{seen}");
    assert_eq!(pairs["State"], "serving", "{seen}");
    assert_eq!(pairs["Slots in use"], "1 of 4", "{seen}");
    assert_eq!(pairs["Started"], "2026-12-22 10:00:00 UTC", "{seen}");
    assert_eq!(pairs["Settings"], "Runs the current settings", "{seen}");
    // The pod's name is foreign text, shown as text; the owner is not given
    // the node.
    let pod = pairs["Pod"].as_str().expect("a pod");
    assert!(
        pod.contains("<img src=x") && !pod.contains('\u{1b}') && pod.contains('\u{241b}'),
        "{pod:?}"
    );
    assert!(pairs["Node"].is_null(), "{seen}");
    assert_eq!(first["images"], 0, "{seen}");
    assert!(first["pwned"].is_null(), "{seen}");
    assert_eq!(first["in_live_region"], false, "{seen}");
    // The second runs older settings and has no pod.
    let second = &seen["owner_second"]["pairs"];
    assert_eq!(
        second["Settings"], "Runs older settings; it is replaced when it ends",
        "{seen}"
    );
    assert!(
        second["Pod"].is_null() && second["Node"].is_null(),
        "{seen}"
    );
    // The administrator is given the node, as text.
    let node = seen["admin_first"]["pairs"]["Node"]
        .as_str()
        .expect("a node");
    assert!(
        node.contains("<img src=x") && node.contains('\u{241b}'),
        "{node:?}"
    );
    assert!(seen["admin_first"]["pwned"].is_null(), "{seen}");
    // The note names the instance, and is the one live text of the log.
    assert_eq!(
        seen["note"],
        json!(["Following the log of instance 3f2a19c0. The newest 2000 lines are kept."]),
        "{seen}"
    );
    // All instances has no header, and its note is as it was.
    assert!(seen["owner_all"].is_null(), "{seen}");
    assert_eq!(
        seen["note_all"],
        json!(["Following. The newest 2000 lines are kept."]),
        "{seen}"
    );
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

#[test]
fn the_log_shows_the_streams_that_are_chosen() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    hub.add_space("report", "alice", Visibility::Private, None, "static", 1);
    let seen = drive(
        "dashboard_logs.cjs",
        &json!({
            "part": "streams",
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "owner": alice.cookie,
            "admin": hub.cookie_of("admin"),
            "space": "report",
            "hostile": TITLE,
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");
    let lines = |key: &str| seen[key]["lines"].clone();
    let every = json!(["stdout alpha out", "stderr beta err", "hub gamma hub"]);
    assert_eq!(lines("all"), every, "{seen}");
    assert_eq!(seen["all"]["group"], true, "{seen}");
    assert_eq!(seen["all"]["checked"], json!([true, true]), "{seen}");
    // Without standard output the other two are left, in order.
    assert_eq!(
        lines("no_stdout"),
        json!(["stderr beta err", "hub gamma hub"]),
        "{seen}"
    );
    assert_eq!(seen["no_stdout"]["checked"], json!([false, true]), "{seen}");
    // The search acts together with the boxes.
    assert_eq!(
        lines("no_stdout_beta"),
        json!(["stderr beta err"]),
        "{seen}"
    );
    // With both boxes off the Hub's own line is left.
    assert_eq!(lines("neither"), json!(["hub gamma hub"]), "{seen}");
    // A word of a line that is put away finds nothing.
    assert_eq!(lines("neither_alpha"), json!([]), "{seen}");
    assert_eq!(seen["neither_alpha"]["nothing"], true, "{seen}");
    assert_eq!(seen["neither"]["nothing"], false, "{seen}");
    // Both boxes on again: every line.
    assert_eq!(lines("both_again"), every, "{seen}");
    // The Hub was asked for the log once.
    assert_eq!(seen["log_requests_seen"], 1, "{seen}");
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

/// Foreign text that the Hub takes as the title of a galaxy: markup, a script
/// and a character that turns the text round.
const GALAXY_TITLE: &str =
    "<img src=x onerror=\"window.__pwned=1\"><script>window.__pwned=2</script> red \u{202e}gnp";

/// Drives one part of the script of galaxies. The Hub has the galaxies
/// `analytics` (gown its owner, gadm an admin, gpub a publisher, gmem and the
/// group `team` members; it owns the space `board`) and `finance` (gadm its
/// owner, with foreign text as its title), and `lone` is in none.
fn galaxies(part: &str, more: usize) -> serde_json::Value {
    require_playwright();
    let hub = PlainHub::start(&match part {
        "volumes" | "volume_forms" | "volume_forms_admin" => {
            format!("{ON}{}", galaxy_volumes::ROOM)
        }
        "real_no_quota" => format!("{ON}{}", galaxy_volumes::ROOM),
        "events" | "real_volumes" | "real_part" => format!(
            "{ON}[storage]\nmeasured_quotas = true\n{}",
            galaxy_volumes::ROOM
        ),
        _ => ON.to_owned(),
    });
    let mut cookies = serde_json::Map::new();
    let (mut gown, mut gpub) = (String::new(), String::new());
    let (mut gadm, mut lone) = (String::new(), String::new());
    for name in ["gown", "gadm", "gpub", "gmem", "lone", "newbie"] {
        let person = hub.person(name, "publisher");
        cookies.insert(name.into(), person.cookie.into());
        match name {
            "gown" => gown = person.token,
            "gpub" => gpub = person.token,
            "gadm" => gadm = person.token,
            "lone" => lone = person.token,
            _ => {}
        }
    }
    let of_admin = match part {
        "events" | "real_volumes" => hub.cookie_of("admin"),
        _ => cookie_aged(&hub, "admin", 20 * 60_000),
    };
    cookies.insert("admin".into(), of_admin.into());
    hub.group("team", &["newbie"]);
    hub.add_space("board", "gown", Visibility::Private, None, "static", 1);
    hub.add_space("mine", "gpub", Visibility::Private, None, "static", 1);
    let ask = |method: &str, path: &str, token: &str, body: serde_json::Value| {
        let answer = common::http(
            hub.port,
            method,
            &hub.host(),
            &format!("/api/v1{path}"),
            &[
                ("Authorization", &format!("Bearer {token}")),
                ("Content-Type", "application/json"),
                ("If-Match", "0"),
            ],
            Some(body.to_string().as_bytes()),
        );
        assert!(answer.status < 300, "{path}: {}", answer.text());
    };
    let admin = &hub.admin;
    ask(
        "POST",
        "/galaxies",
        admin,
        json!({"name": "analytics", "title": "Analytics", "description": "Reports of the data team.", "owner": "gown"}),
    );
    ask(
        "POST",
        "/galaxies",
        admin,
        json!({"name": "finance", "title": GALAXY_TITLE, "description": GALAXY_TITLE, "owner": "gadm"}),
    );
    for (kind, name, role) in [
        ("user", "gadm", "admin"),
        ("user", "gpub", "publisher"),
        ("user", "gmem", "member"),
        ("group", "team", "member"),
    ] {
        ask(
            "PUT",
            &format!("/galaxies/analytics/members/{kind}/{name}"),
            admin,
            json!({"role": role}),
        );
    }
    ask(
        "POST",
        "/galaxies/analytics/spaces/board/adopt",
        &gown,
        json!({}),
    );
    for i in 0..more {
        let name = format!("team-{i:03}");
        ask(
            "POST",
            "/galaxies",
            admin,
            json!({"name": name, "owner": "gadm"}),
        );
    }
    if part.starts_with("volume") {
        hub.add_space("ingest", "gown", Visibility::Private, None, "static", 1);
        ask(
            "POST",
            "/galaxies/analytics/spaces/ingest/adopt",
            &gown,
            json!({}),
        );
        galaxy_volumes::add_volumes(&hub, ["ingest", "board"]);
    }
    if part == "access" {
        for name in ["ingest", "left", "shown"] {
            ask(
                "POST",
                "/galaxies/analytics/spaces",
                &gpub,
                json!({"name": name}),
            );
        }
        let rules = json!([{"principal_kind": "user", "principal": "lone", "role": "owner"}]);
        put_access(&hub, &gown, "ingest", rules);
    }
    if part.starts_with("real_") {
        ready_for_volumes(&hub, &gown, part == "real_part");
    }
    if part == "events" {
        cause_events(&hub, &gown, &gadm, &lone);
    }
    // A role of this Hub's own, which gives nothing in the spaces.
    ask(
        "POST",
        "/roles",
        admin,
        json!({"kind": "galaxy", "name": "a-watcher", "description": "Sees the galaxy.", "permissions": ["galaxy.open"]}),
    );
    let seen = drive(
        "dashboard_galaxies.cjs",
        &json!({
            "part": part.trim_end_matches("_admin"),
            "manages": part.ends_with("_admin"),
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookies": cookies,
            "password": plain_hub::PASSWORD,
            "tokens": { "gown": gown, "admin": hub.admin },
        }),
        String::new,
    );
    assert_eq!(seen["ok"], true, "{seen:#}");
    // Every change is a review: nothing else is asked of the Hub.
    for post in seen["posts"].as_array().unwrap() {
        let post = post.as_str().unwrap();
        assert!(
            post == "POST /api/v1/reviews" || post.contains("/dashboard-token"),
            "{post}"
        );
    }
    seen
}

/// The space `ingest` of `analytics`, which can use a volume. For a review
/// that is made in part, also the volume `models`, which somebody else changes
/// each time its quota has changed.
fn ready_for_volumes(hub: &PlainHub, gown: &str, in_part: bool) {
    use openseat_store::repo::{BackendRepo, SpaceRepo};
    hub.recover();
    let make = |path: &str, body: serde_json::Value| {
        let body = body.to_string();
        let path = format!("/api/v1{path}");
        let answer = hub.api("POST", &path, Some(gown), Some(&body));
        assert_eq!(answer.status, 201, "{path}: {}", answer.text());
    };
    let ingest = json!({"name": "ingest", "type": "fastapi"});
    make("/galaxies/analytics/spaces", ingest);
    let store = &hub.app.store;
    hub.runtime.block_on(async {
        let id = store.space_by_name("ingest").await.unwrap().unwrap().id;
        store.record_space_backend(id, "testing").await.unwrap();
    });
    if in_part {
        let models = json!({"name": "models", "kind": "process", "quota": 64 << 20});
        make("/galaxies/analytics/volumes", models);
        let changed = openseat_store::testing_galaxies::change_after_each_quota(store);
        hub.runtime.block_on(changed).unwrap();
    }
}

/// With `galaxies.enabled = false` no screen offers anything of galaxies, an
/// address of one says why, and nothing of them is asked of the Hub.
#[test]
fn a_hub_without_galaxies_shows_nothing_of_them_in_the_browser() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(&format!("{ON}[galaxies]\nenabled = false\n"));
    hub.person("gown", "publisher");
    hub.add_space("board", "gown", Visibility::Private, None, "static", 1);
    let seen = drive(
        "dashboard_galaxies_off.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": hub.cookie_of("admin"),
        }),
        String::new,
    );
    assert_eq!(seen["ok"], true, "{seen:#}");
    let screens = seen["screens"].as_object().unwrap();
    assert_eq!(screens.len(), 8, "{seen:#}");
    for (at, screen) in screens {
        let links = screen["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l == "Spaces"), "{at}: {seen:#}");
        for part in ["links", "text", "names"] {
            let said = screen[part].to_string().to_lowercase();
            // The screens that say why, and what the admin role holds.
            let may = part == "text" && (at.contains("galaxies") || at.ends_with("server/admin"));
            assert!(may || !said.contains("galax"), "{at}, {part}: {said}");
        }
        if at.starts_with("#/galaxies") {
            let said = "Galaxies\n\nGalaxies are turned off on this Hub.";
            assert_eq!(screen["text"], said, "{at}");
        }
    }
    let roles = text_of(&screens["#/admin/roles"], "text");
    assert!(roles.contains("Space roles"), "{roles}");
    for path in seen["asked"].as_array().unwrap() {
        let path = path.as_str().unwrap();
        let of_them = path.contains("/galaxies") || path.contains("/offers");
        assert!(!of_them, "{path}");
    }
    complaints_are(&seen, Vec::new());
}

#[test]
fn a_volume_is_made_changed_connected_deleted_and_restored_in_the_browser() {
    if skipped() {
        return;
    }
    let seen = galaxies("real_volumes", 0);
    let says = |key: &str, words: &[&str]| {
        for word in words {
            assert!(text_of(&seen, key).contains(word), "{key}, {word}: {seen}");
        }
    };
    // What the Hub's page asked, and what the page of the galaxy shows then.
    says("make", &["gets the volume models with a quota of 64MiB"]);
    says(
        "made",
        &["models", "the limit is 64 MiB", "One space at a time"],
    );
    says("made", &["Not enforced", "No space uses it."]);
    says(
        "change",
        &["from 64MiB to 128MiB", "Several spaces may write"],
    );
    says("limit_measured", &["over its limit: no other space can"]);
    says("changed", &["128 MiB", "Several spaces at once"]);
    says("bad_folder", &["/data"]);
    assert_eq!(seen["bad_folder_kept"], "/data", "{seen}");
    says("connect", &["ingest", "/mnt/models"]);
    says("connected", &["ingest writes to it at /mnt/models"]);
    says("connected", &["first disconnect it from every space"]);
    says("disconnect", &["ingest", "/mnt/models"]);
    says("disconnected", &["No space uses it."]);
    // One that was overtaken made nothing, and the volume is still there.
    assert_eq!(seen["meanwhile"], 200, "{seen}");
    says("overtaken", &["Not made"]);
    says(
        "overtaken_note",
        &["The change was refused (review.object_changed)."],
    );
    says("overtaken_card", &["100 MiB", "No space uses it."]);
    says("delete", &["The volume models", "is deleted"]);
    says("deleted", &["can bring it back"]);
    assert_eq!(seen["deleted_controls"], json!(["Make a volume"]), "{seen}");
    says("restore", &["is restored with its files"]);
    says("restored", &["100 MiB", "No space uses it."]);
    for key in [
        "make",
        "change",
        "connect",
        "disconnect",
        "delete",
        "restore",
    ] {
        let back = &seen[format!("{key}_back")];
        assert_eq!(back, "#/galaxies/analytics/volumes", "{key}: {seen}");
    }
    let provoked = vec![refused("400 (Bad Request)"), refused("409 (Conflict)")];
    complaints_are(&seen, provoked);
}

#[test]
fn a_change_of_a_volume_made_in_part_is_not_called_refused() {
    if skipped() {
        return;
    }
    let seen = galaxies("real_part", 0);
    assert!(
        text_of(&seen, "part").contains("Made before it stopped: The quota"),
        "{seen}"
    );
    let note = text_of(&seen, "part_note");
    for words in [
        "The Hub made a part of the change and then stopped",
        "1 of 2 changes were made.",
        "Look at what is there",
    ] {
        assert!(note.contains(words), "{words}: {seen}");
    }
    assert!(!note.contains("was refused"), "{seen}");
    let volume = text_of(&seen, "volume");
    assert!(volume.contains("128 MiB"), "{seen}");
    assert!(volume.contains("One space at a time"), "{seen}");
}

#[test]
fn a_kind_without_enforced_quotas_is_refused_in_the_form() {
    if skipped() {
        return;
    }
    let seen = galaxies("real_no_quota", 0);
    assert!(text_of(&seen, "refused").contains("quota"), "{seen}");
    assert_eq!(seen["kept"], "models", "{seen}");
    assert!(
        text_of(&seen, "view").contains("The galaxy has no volumes."),
        "{seen}"
    );
}

/// Everything that is told in a sentence, by the requests that cause it. Three
/// events of a volume come from a backend that fails or from the time that
/// passes: these are stored with the details that the Hub gives them.
fn cause_events(hub: &PlainHub, gown: &str, gadm: &str, lone: &str) {
    use openseat_store::repo::{BackendRepo, EventRepo, GalaxyRepo, SpaceRepo, VolumeRepo};
    use openseat_types::event::Event;
    hub.recover();
    let admin = hub.admin.as_str();
    let ask = |method: &str, path: &str, token: &str, revision: i64, body: serde_json::Value| {
        let answer = common::http(
            hub.port,
            method,
            &hub.host(),
            &format!("/api/v1{path}"),
            &[
                ("Authorization", &format!("Bearer {token}")),
                ("Content-Type", "application/json"),
                ("If-Match", &revision.to_string()),
            ],
            (!body.is_null())
                .then(|| body.to_string())
                .as_deref()
                .map(str::as_bytes),
        );
        assert!(
            answer.status < 300,
            "{method} {path}: {} {}",
            answer.status,
            answer.text()
        );
        answer
    };
    let none = serde_json::Value::Null;
    let now = |path: &str| {
        let read = ask("GET", path, admin, 0, none.clone()).json();
        read["revision"].as_i64().unwrap()
    };
    let member = |name: &str| {
        let all = ask("GET", "/galaxies/analytics/members", admin, 0, none.clone()).json();
        let found = all.as_array().unwrap().iter().find(|m| m["name"] == name);
        found.unwrap()["revision"].as_i64().unwrap()
    };
    // A galaxy from its creation to its end.
    let spare = "/galaxies/spare";
    ask(
        "POST",
        "/galaxies",
        admin,
        0,
        json!({"name": "spare", "owner": "lone"}),
    );
    ask("PATCH", spare, admin, now(spare), json!({"title": "Spare"}));
    let bounds = "/galaxies/spare/bounds";
    ask("PUT", bounds, admin, now(spare), json!({"max_spaces": 3}));
    ask("DELETE", spare, admin, now(spare), none.clone());
    // The members, one of them a group.
    let team = "/galaxies/analytics/members/group/team";
    let role = json!({"role": "publisher"});
    ask("PUT", team, gown, member("team"), role);
    ask("DELETE", team, gown, member("team"), none.clone());
    let newbie = "/galaxies/analytics/members/user/newbie";
    ask("PUT", newbie, gadm, 0, json!({"role": "member"}));
    // A space is offered twice and goes with the second offer.
    let offer = "/galaxies/analytics/spaces/board/offer";
    ask("PUT", offer, gown, 0, json!({"to_user": "lone"}));
    ask("DELETE", offer, gown, 0, none.clone());
    ask("PUT", offer, gown, 0, json!({"to_user": "lone"}));
    ask("POST", "/spaces/board/accept", lone, 0, json!({}));
    // The volumes.
    let volumes = "/galaxies/analytics/volumes";
    let shared = "/galaxies/analytics/volumes/shared";
    let mount = "/galaxies/analytics/volumes/shared/mounts/ingest";
    let made = |name: &str, quota: u64| json!({"name": name, "kind": "process", "quota": quota});
    ask("POST", volumes, gown, 0, made("shared", 50 << 20));
    let ingest = json!({"name": "ingest", "type": "fastapi"});
    ask("POST", "/galaxies/analytics/spaces", gown, 0, ingest);
    let store = &hub.app.store;
    hub.runtime.block_on(async {
        let id = store.space_by_name("ingest").await.unwrap().unwrap().id;
        store.record_space_backend(id, "testing").await.unwrap();
    });
    let at = json!({"path": "/mnt/shared", "read_only": true});
    ask("PUT", mount, gown, 0, at);
    ask("DELETE", mount, gown, 0, none.clone());
    let more = json!({"quota": 70 << 20});
    ask("PATCH", shared, gown, now(shared), more);
    ask("DELETE", shared, gown, now(shared), none.clone());
    let restore = "/galaxies/analytics/volumes/shared/restore";
    ask("POST", restore, admin, 0, json!({}));
    ask("POST", volumes, gown, 0, made("small", 4096));
    let (galaxy, small) = hub.runtime.block_on(async {
        let galaxy = store.galaxy_by_name("analytics").await.unwrap().unwrap().id;
        let small = store.volume_by_name(galaxy, "small").await.unwrap();
        (galaxy, small.unwrap().id)
    });
    let file = hub.app.layout.process_volume(small).join("large");
    std::fs::write(file, vec![1_u8; 100_000]).unwrap();
    let measure = "/galaxies/analytics/volumes/small?measure=true";
    ask("GET", measure, gown, 0, none.clone());
    let stored = |kind: &str, more: serde_json::Value| {
        let mut detail = more;
        detail["galaxy_id"] = json!(galaxy.to_string());
        detail["volume"] = json!({"id": small.to_string(), "name": "small"});
        Event::new(kind, hub.app.now()).detail(detail)
    };
    let stored = [
        stored(
            "volume.create_failed",
            json!({"message": "The disk is full."}),
        ),
        stored("volume.removed", json!({})),
        stored(
            "volume.removal_delayed",
            json!({"since": 1, "message": "The backend does not answer."}),
        ),
    ];
    let put = store.insert_events(&stored);
    hub.runtime.block_on(put).unwrap();
    // Who added a member and is the one owner of `finance` is deleted.
    let gone = "/users/gadm";
    ask("DELETE", gone, admin, now(gone), none);
    hub.runtime.block_on(hub.app.events.flush());
}

#[test]
fn each_event_of_a_galaxy_and_its_volumes_is_told_in_a_sentence() {
    if skipped() {
        return;
    }
    let seen = galaxies("events", 0);
    let events = seen["events"].as_array().unwrap();
    for (kind, by, told) in [
        (
            "galaxy.created",
            "admin",
            "admin created the galaxy spare, with lone as its owner.",
        ),
        (
            "galaxy.updated",
            "admin",
            "admin changed the title or the description of spare.",
        ),
        (
            "galaxy.bounds_changed",
            "admin",
            "admin changed the limits of spare.",
        ),
        ("galaxy.deleted", "admin", "admin deleted the galaxy spare."),
        (
            "galaxy.ownerless",
            "admin",
            "finance has no owner now: gadm was the last one.",
        ),
        (
            "galaxy.member_changed",
            "admin",
            "admin made the group team a member of analytics, with the role member.",
        ),
        (
            "galaxy.member_changed",
            "gown",
            "gown changed the role of the group team in analytics from member to publisher.",
        ),
        (
            "galaxy.member_changed",
            "gown",
            "gown removed the group team from analytics.",
        ),
        (
            "galaxy.member_changed",
            "An account since deleted",
            "An account since deleted made newbie a member of analytics, with the role member.",
        ),
        (
            "space.owner_changed",
            "gown",
            "gown moved the space into the galaxy analytics.",
        ),
        (
            "space.offered",
            "gown",
            "gown offered the space to a person.",
        ),
        (
            "space.offer_ended",
            "gown",
            "The offer of the space ended: withdrawn.",
        ),
        (
            "space.owner_changed",
            "lone",
            "lone owns the space now. It was in the galaxy analytics.",
        ),
        ("volume.created", "gown", "gown made the volume shared."),
        (
            "volume.mounted",
            "gown",
            "gown connected the volume shared to the space ingest.",
        ),
        (
            "volume.unmounted",
            "gown",
            "gown disconnected the volume shared from the space ingest.",
        ),
        (
            "volume.resized",
            "gown",
            "gown changed the volume shared. Its storage limit is 70 MiB.",
        ),
        ("volume.deleted", "gown", "gown deleted the volume shared."),
        (
            "volume.restored",
            "admin",
            "admin brought back the volume shared.",
        ),
        (
            "volume.over_quota",
            "The Hub",
            "What the volume small holds is over its storage limit, or could not be measured.",
        ),
        (
            "volume.create_failed",
            "The Hub",
            "It was not possible to make the volume small.",
        ),
        (
            "volume.removed",
            "The Hub",
            "The files of the volume small are gone for good.",
        ),
        (
            "volume.removal_delayed",
            "The Hub",
            "The files of the volume small could not be removed yet.",
        ),
    ] {
        let found = events.iter().any(|r| {
            r[1] == kind && r[3] == by && r[5].as_str().is_some_and(|t| t.starts_with(told))
        });
        assert!(found, "{kind} by {by}: {told}\n{seen:#}");
    }
    // The words of the column are found by the search.
    let found = seen["found"].as_array().unwrap();
    assert!(!found.is_empty(), "{seen:#}");
    assert!(
        found.iter().all(|r| r[3] == "An account since deleted"),
        "{seen:#}"
    );
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

#[test]
fn a_galaxys_volumes_say_what_they_hold_and_what_is_wrong() {
    if skipped() {
        return;
    }
    let seen = galaxies("volumes", 0);
    assert_eq!(
        seen["parts"],
        json!(["Spaces", "Members", "Volumes"]),
        "{seen}"
    );
    let text = |key: &str| text_of(&seen, key);
    for words in [
        "A volume is storage that the spaces of the galaxy share.",
        "6 of at most 10 volumes",
        "70 GiB of 200 GiB",
    ] {
        assert!(text("view").contains(words), "{words}: {seen}");
    }
    for (name, words) in [
        (
            "shared",
            &[
                "ready",
                "In use\n20.5 GiB of 50 GiB, measured 2026-12-23",
                "Not enforced",
                "3 files",
                "One space at a time",
                "ingest writes to it at /mnt/shared",
                "board only reads it at /mnt/shared",
            ][..],
        ),
        (
            "fast",
            &[
                "ready",
                "Not measured yet",
                "10 GiB",
                "Enforced: a write above it fails.",
                "Several spaces at once",
                "No space uses it.",
            ],
        ),
        (
            "full",
            &[
                "over quota",
                "1.5 GiB of 1 GiB",
                "holds more than its storage limit",
            ],
        ),
        ("blind", &["over quota", "could not be measured"]),
        ("new", &["creating", "being made"]),
        ("old", &["deleting", "2100-01-01", "removed for good"]),
    ] {
        let shown = seen["volumes"][name].as_str().unwrap();
        for word in words {
            assert!(shown.contains(word), "{name}, {word}: {seen}");
        }
    }
    // Only what is wrong is a warning.
    assert_eq!(seen["warned"], json!(["blind", "full", "shared"]), "{seen}");
    // Who may not manage volumes is told of no command and sees no button.
    assert!(!text("view").contains("Quota"), "{seen}");
    assert!(!text("view").contains("openseat "), "{seen}");
    assert_eq!(seen["controls"], json!([]), "{seen}");
    assert!(
        text("manager").contains("first disconnect it from every space"),
        "{seen}"
    );
    // An empty galaxy says what a volume is and what comes next.
    assert!(
        text("none").contains("The galaxy has no volumes."),
        "{seen}"
    );
    assert!(text("none").contains("Make a volume"), "{seen}");
    assert_eq!(seen["overflow"], 0, "{seen}");
    // The space's own page names what it uses.
    assert_eq!(
        seen["mounts"], "shared: writes to it at /mnt/shared",
        "{seen}"
    );
    assert_eq!(seen["mounts_overflow"], 0, "{seen}");
    // Where the host keeps them is nobody's to read here.
    for key in ["view", "manager", "none"] {
        assert!(
            !text(key).replace("/mnt/shared", "").contains(" /"),
            "{key}: {seen}"
        );
    }
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

#[test]
fn the_forms_of_a_volume_say_what_happens_and_ask_for_it() {
    if skipped() {
        return;
    }
    const GIB: u64 = 1024 * 1024 * 1024;
    let seen = galaxies("volume_forms_admin", 0);
    // A volume that a space uses is not deleted, one that is being made takes
    // no change, and one that is deleted only comes back.
    let of = |name: &str| -> Vec<&str> {
        let controls = seen["controls"].as_array().unwrap().iter();
        let named = controls.map(|c| c.as_str().unwrap());
        named
            .filter(|c| c.split(' ').any(|word| word == name))
            .collect()
    };
    assert_eq!(
        of("shared"),
        [
            "Disconnect board from shared",
            "Disconnect ingest from shared",
            "Connect to a space: shared",
            "Change the limit of shared",
        ],
        "{seen}"
    );
    assert_eq!(
        of("fast"),
        [
            "Connect to a space: fast",
            "Change the limit of fast",
            "Delete fast"
        ],
        "{seen}"
    );
    assert_eq!(of("new"), [""; 0], "{seen}");
    assert_eq!(of("old"), ["Restore old"], "{seen}");

    // What happens is said before the review, and the keyboard is where the
    // person is.
    assert_eq!(seen["heading"], "Connect to a space: shared", "{seen}");
    assert_eq!(seen["focus"], "Connect to a space: shared", "{seen}");
    assert_eq!(seen["folder"], "/mnt/shared", "{seen}");
    for (key, words) in [
        ("connect", "replaces the running instances"),
        ("connect", "It uses the volume now."),
        ("connect", "Only one space at a time may write"),
        ("disconnect", "They stay in the volume."),
        ("disconnect", "replaces the running instances"),
        ("delete", "Its files are kept for 24 hours"),
        ("delete", "shows until when"),
        // A lower limit is taken (GX-29); what follows from it is said.
        (
            "limit_enforced",
            "The limit may be lower than what the volume holds. The volume is then over its \
             limit: every further write fails, no other space can start to write to it, and as \
             long as it is over, the limit can only be raised.",
        ),
    ] {
        assert!(
            text_of(&seen, key).contains(words),
            "{key}, {words}: {seen}"
        );
    }

    // One change for each review, in the shape the Hub reads, and the space
    // only where the change is of one.
    let mount = |mount: serde_json::Value| json!({"kind": "volume_mount", "galaxy": "analytics", "volume": "shared", "mount": mount});
    let update = |update: serde_json::Value| json!({"kind": "volume_update", "galaxy": "analytics", "volume": "fast", "update": update});
    let make = |volume: serde_json::Value| json!({"kind": "volume_create", "galaxy": "analytics", "volume": volume});
    for (key, space, change) in [
        (
            "connect",
            Some("board"),
            mount(json!({"path": "/mnt/shared", "read_only": true})),
        ),
        (
            "connect_write",
            Some("board"),
            mount(json!({"path": "/mnt/data", "read_only": false})),
        ),
        ("disconnect", Some("ingest"), mount(json!(null))),
        ("limit", None, update(json!({"quota": 25 * GIB / 2}))),
        ("writers", None, update(json!({"shared_writers": false}))),
        (
            "delete",
            None,
            json!({"kind": "volume_delete", "galaxy": "analytics", "volume": "fast"}),
        ),
        (
            "restore",
            None,
            json!({"kind": "volume_restore", "galaxy": "analytics", "volume": "old"}),
        ),
        (
            "make",
            None,
            make(
                json!({"name": "models", "kind": "systemd", "quota": 5 * GIB, "shared_writers": false}),
            ),
        ),
        (
            "make_podman",
            None,
            make(
                json!({"name": "models", "kind": "podman", "backend": "pod-main", "quota": 5 * GIB, "shared_writers": true}),
            ),
        ),
    ] {
        let asked = &seen["asked"][key];
        assert_eq!(asked["changes"], json!([change]), "{key}: {seen}");
        assert_eq!(asked.get("space").and_then(|s| s.as_str()), space, "{key}");
    }
    // What is missing is said, and nothing is asked of the Hub.
    for (key, words) in [
        ("no_space", "Choose a space."),
        ("same", "Change the limit, or who may write."),
        ("no_number", "more than 0"),
        ("nothing", "more than 0"),
        ("no_name", "Give the volume a name."),
        ("no_limit", "more than 0"),
        ("no_backend", "Give the name of the Podman backend."),
    ] {
        let said = seen["asked"][key].as_str();
        assert!(said.is_some_and(|s| s.contains(words)), "{key}: {seen}");
    }
    assert_eq!(seen["backend_hidden"], true, "{seen}");
    assert_eq!(seen["overflow"], 0, "{seen}");

    // Without room there is no form, and the page says who can make some.
    assert!(text_of(&seen, "none").contains("Make one below."), "{seen}");
    assert_eq!(seen["none_controls"], json!(["Make a volume"]), "{seen}");
    assert!(
        text_of(&seen, "full").contains("may not have another volume"),
        "{seen}"
    );
    let full = seen["full_controls"].as_array().unwrap();
    assert!(!full.contains(&json!("Make a volume")), "{seen}");

    // A warning of the Hub is a warning here, and a change that goes on can be
    // followed until it ends.
    assert!(
        text_of(&seen, "noted").contains("The change was made."),
        "{seen}"
    );
    assert!(
        text_of(&seen, "noted").contains("not in force yet."),
        "{seen}"
    );
    assert!(!text_of(&seen, "noted").contains('\u{202e}'), "{seen}");
    assert_eq!(seen["noted_warns"], 1, "{seen}");
    assert_eq!(seen["back"], "#/galaxies/analytics/volumes", "{seen}");
    assert!(
        text_of(&seen, "begun").contains("See how it stands"),
        "{seen}"
    );
    assert!(
        text_of(&seen, "starting").contains("See how it stands"),
        "{seen}"
    );
    assert!(
        text_of(&seen, "failed").contains("ingest writes to it."),
        "{seen}"
    );
    assert_eq!(seen["look_again"], false, "{seen}");
    // A review that stopped: a part that was made is not called refused, and
    // what nobody knows is not said to be nothing.
    const LOOK: &str = "Look at what is there before you prepare it again.";
    const STOPPED: &str = "The Hub or its database stopped while it made the change";
    const REFUSED: &str = "The change was refused";
    for (key, words) in [
        (
            "refused",
            format!("{REFUSED} (volume.in_use). 0 of 1 changes were made."),
        ),
        ("uncounted", format!("{REFUSED} (volume.in_use).")),
        (
            "part",
            format!(
                "The Hub made a part of the change and then stopped (conflict.revision). 1 of 2 changes were made. {LOOK}"
            ),
        ),
        (
            "unknown",
            format!("{STOPPED} (deploy.interrupted). Nobody knows whether it was made. {LOOK}"),
        ),
        (
            "unknown_bare",
            format!("{STOPPED} (deploy.interrupted). Nobody knows whether it was made. {LOOK}"),
        ),
        (
            "unknown_more",
            format!(
                "{STOPPED} (storage.database_unavailable). At least 1 of 3 changes were made. {LOOK}"
            ),
        ),
        (
            "unknown_code",
            format!("{STOPPED} (internal). Nobody knows whether it was made. {LOOK}"),
        ),
        (
            "nothing_made",
            format!("{REFUSED} (deploy.interrupted). 0 of 1 changes were made."),
        ),
        (
            "running",
            format!(
                "The Hub is making the change. If this stays, the Hub stopped before it ended. {LOOK}"
            ),
        ),
    ] {
        assert_eq!(seen["ended"][key], words, "{key}: {seen}");
    }
    assert_eq!(seen["only_restores"], json!(["Restore old"]), "{seen}");
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");

    // Only an administrator of the Hub restores one, and a space whose settings
    // the person may not change is neither connected nor disconnected.
    let seen = galaxies("volume_forms", 0);
    let controls = seen["controls"].as_array().unwrap();
    assert!(!controls.contains(&json!("Restore old")), "{seen}");
    assert_eq!(seen["spaces"], json!(["connect-space-ingest"]), "{seen}");
    let other = json!("Disconnect board from shared");
    assert!(!controls.contains(&other), "{seen}");
    assert!(controls.contains(&json!("Delete fast")), "{seen}");
}

/// The row of a table whose first cell is `name`, without its actions.
fn row_of(seen: &serde_json::Value, key: &str, name: &str) -> Option<Vec<String>> {
    let rows = seen[key].as_array().unwrap();
    let row = rows.iter().find(|r| r[0] == name)?;
    let cells = row.as_array().unwrap().iter().take(3);
    Some(cells.map(|c| c.as_str().unwrap().to_owned()).collect())
}

#[test]
fn a_galaxys_members_and_spaces_change_by_reviews() {
    if skipped() {
        return;
    }
    let seen = galaxies("changes", 0);
    let text = |key: &str| text_of(&seen, key);
    assert_eq!(
        seen["parts"],
        json!(["Spaces", "Members", "Volumes", "Events"]),
        "{seen}"
    );
    assert_eq!(
        row_of(&seen, "members", "team").unwrap(),
        ["team", "group", "member"],
        "{seen}"
    );
    // The owner's row has no button for an admin, who holds less, and the role
    // `owner` cannot be given, with the reason said.
    let controls = seen["controls"].as_array().unwrap();
    assert!(!controls.contains(&json!("Remove gown")), "{seen}");
    assert!(controls.contains(&json!("Remove gmem")), "{seen}");
    assert_eq!(
        seen["owner_choice"],
        json!([true, "This role can do more than you can: galaxy.delete."]),
        "{seen}"
    );
    // The page says what a role gives and whom it reaches.
    for words in [
        "counts in every space of the galaxy",
        "everyone in the group",
    ] {
        assert!(text("view").contains(words), "{words}: {seen}");
    }
    // The form says what each role gives; the page does not say it twice.
    assert!(!text("view").contains("What each role gives"), "{seen}");
    let choices = json!(["owner", "admin", "publisher", "member", "a-watcher"]);
    assert_eq!(seen["choices"], choices, "{seen}");
    assert_eq!(seen["asked_without_a_role"], json!([]), "{seen}");
    for (key, words, back) in [
        ("add_review", "newbie", "#/galaxies/analytics/members"),
        ("role_review", "publisher", "#/galaxies/analytics/members"),
        ("remove_review", "newbie", "#/galaxies/analytics/members"),
        ("offer_review", "lone", "#/galaxies/analytics"),
        ("accept_review", "board", "#/galaxies"),
        ("move_review", "analytics", "#/galaxies/analytics"),
    ] {
        assert!(text(key).contains(words), "{key}: {seen}");
        assert_eq!(seen[format!("{key}_back")], back, "{key}: {seen}");
    }
    assert_eq!(
        row_of(&seen, "members_added", "newbie").unwrap(),
        ["newbie", "user", "member"],
        "{seen}"
    );
    assert_eq!(
        row_of(&seen, "members_changed", "newbie").unwrap()[2],
        "publisher",
        "{seen}"
    );
    assert_eq!(row_of(&seen, "members_removed", "newbie"), None, "{seen}");
    // The offer: the panel takes the keyboard, and the page says how an offer
    // is withdrawn, which has no review.
    assert_eq!(seen["offer_focus"], "Offer board to a person", "{seen}");
    assert!(
        text("offer_view").contains("openseat spaces withdraw"),
        "{seen}"
    );
    // The galaxy's side sees which offers stand, to whom and by whom.
    let made = seen["offers_made"].as_array().unwrap();
    assert_eq!(made.len(), 1, "{seen}");
    let made = made[0].as_str().unwrap();
    assert!(
        made.starts_with("board\nOffered to lone by gadm until "),
        "{seen}"
    );
    // The events say in words what the raw details say, which stay at hand.
    let told: Vec<&str> = seen["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r[5].as_str().unwrap())
        .collect();
    for words in [
        "admin created the galaxy analytics, with gown as its owner.",
        "gadm made newbie a member of analytics, with the role member.",
        "gadm changed the role of newbie in analytics from member to publisher.",
        "gadm removed newbie from analytics.",
    ] {
        assert!(told.iter().any(|t| t.starts_with(words)), "{words}: {seen}");
    }
    let kinds: Vec<&str> = seen["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r[1].as_str().unwrap())
        .collect();
    for kind in ["galaxy.created", "galaxy.member_changed", "space.offered"] {
        assert!(kinds.contains(&kind), "{kind}: {seen}");
    }
    // Whom it is offered to sees it, who offers, what comes along, and how to
    // decline.
    for words in [
        "Spaces offered to you",
        "board",
        "gadm",
        "openseat spaces decline",
        "You are in no galaxy.",
    ] {
        assert!(text("lone_list").contains(words), "{words}: {seen}");
    }
    assert!(!text("lone_after").contains("board"), "{seen}");
    // A publisher moves a space in and offers none.
    assert_eq!(
        seen["gpub_controls"],
        json!(["Move a space of yours into this galaxy"]),
        "{seen}"
    );
    assert!(text("move_view").contains("mine"), "{seen}");
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

#[test]
fn a_plain_member_of_a_galaxy_sees_no_button_and_a_stranger_no_galaxy() {
    if skipped() {
        return;
    }
    let seen = galaxies("readers", 0);
    let text = |key: &str| text_of(&seen, key);
    let what = "A galaxy is a group of spaces that belongs to a team instead of one person.";
    assert!(text("list").contains(what), "{seen}");
    assert!(!text("spaces").contains(what), "{seen}");
    assert_eq!(
        seen["list_title"], "Galaxies \u{b7} OpenSeat dashboard",
        "{seen}"
    );
    assert_eq!(seen["current"], "Galaxies", "{seen}");
    assert_eq!(
        seen["title"], "Spaces \u{b7} analytics \u{b7} OpenSeat dashboard",
        "{seen}"
    );
    assert_eq!(seen["focus"], "H1", "{seen}");
    assert!(text("spaces").contains("1 of at most 100 spaces"), "{seen}");
    assert!(text("spaces").contains("board"), "{seen}");
    assert_eq!(
        seen["parts"],
        json!(["Spaces", "Members", "Volumes"]),
        "{seen}"
    );
    assert_eq!(seen["controls"], json!([]), "{seen}");
    assert!(text("members").contains("gown"), "{seen}");
    assert_eq!(seen["members_controls"], json!([]), "{seen}");
    // Who has no form reads what each role gives, from most to least.
    let roles = json!(["owner", "admin", "publisher", "member", "a-watcher"]);
    assert_eq!(seen["roles"], roles, "{seen}");
    let gives = "Everything in the galaxy but its deletion.";
    assert!(text("members").contains(gives), "{seen}");
    // Who may not do a thing is not told how.
    for key in ["spaces", "members", "lone"] {
        assert!(!text(key).contains("openseat "), "{key}: {seen}");
    }
    assert_eq!(seen["events_heading"], "Spaces", "{seen}");
    assert!(
        text("lone").contains("You are in no galaxy.")
            && text("lone").contains("Ask an owner of a galaxy"),
        "{seen}"
    );
    // A galaxy one may not open reads as one that is not there.
    assert!(text("closed").contains("galaxy.not_found"), "{seen}");
    assert_eq!(
        text("closed").replace("analytics", "?"),
        text("absent").replace("not-there", "?"),
        "{seen}"
    );
    complaints_are(&seen, vec![refused("404 (Not Found)"); 2]);
}

#[test]
fn an_administrator_signs_in_again_to_open_a_galaxy_and_change_its_limits() {
    if skipped() {
        return;
    }
    let seen = galaxies("fresh", 0);
    let text = |key: &str| text_of(&seen, key);
    assert!(
        text("stale_list").contains("Sign in again") && !text("stale_list").contains("Analytics"),
        "{seen}"
    );
    assert!(
        text("stale").contains("auth.fresh_signin_required"),
        "{seen}"
    );
    assert_eq!(seen["back"], "#/galaxies/analytics", "{seen}");
    assert_eq!(seen["limits"], json!(["100", "10", "0"]), "{seen}");
    assert!(
        text("limits_review").contains("100") && text("limits_review").contains('7'),
        "{seen}"
    );
    assert!(
        text("limits_view").contains("1 of at most 7 spaces"),
        "{seen}"
    );
    assert!(
        text("fresh_list").contains("Analytics") && !text("fresh_list").contains("Sign in again"),
        "{seen}"
    );
    complaints_are(&seen, vec![refused("403 (Forbidden)")]);
}

#[test]
fn a_member_of_a_galaxy_is_added_with_the_keyboard_alone() {
    if skipped() {
        return;
    }
    let seen = galaxies("keyboard", 0);
    assert_eq!(seen["chosen"], true, "{seen}");
    assert!(text_of(&seen, "review").contains("newbie"), "{seen}");
    assert_eq!(seen["unseen"], json!(null), "{seen}");
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

#[test]
fn a_galaxys_foreign_text_is_text_and_a_long_list_and_a_narrow_screen_work() {
    if skipped() {
        return;
    }
    let seen = galaxies("texts", 60);
    assert_eq!(seen["first"], 50, "{seen}");
    assert_eq!(seen["all"], 62, "{seen}");
    assert_eq!(seen["more_hidden"], 0, "{seen}");
    for key in ["list", "heading", "view"] {
        let shown = text_of(&seen, key);
        assert!(shown.contains("<img src=x onerror="), "{key}: {seen}");
        assert!(
            shown.contains("\u{27e8}202e\u{27e9}gnp") && !shown.contains('\u{202e}'),
            "{key}: {seen}"
        );
    }
    assert_eq!(seen["pwned"], "undefined", "{seen}");
    assert_eq!(seen["elements"], 0, "{seen}");
    for (hash, over) in seen["overflow"].as_object().unwrap() {
        assert!(over.as_i64().unwrap() <= 0, "{hash}: {seen}");
    }
    for (width, bar) in seen["bar"].as_object().unwrap() {
        assert!(bar["links"].as_i64().unwrap() > 12, "{width}: {bar}");
        assert_eq!(bar["cut"], json!([]), "{width}: {bar}");
        assert!(bar["high"].as_f64().unwrap() < 150.0, "{width}: {bar}");
    }
    for (hash, beside) in seen["beside"].as_object().unwrap() {
        assert_eq!(*beside, json!([]), "{hash}");
    }
    assert_eq!(complaints(&seen), Vec::<String>::new(), "{seen}");
}

/// Replaces the rules of the space.
fn put_access(hub: &PlainHub, token: &str, space: &str, rules: serde_json::Value) {
    let path = format!("/api/v1/spaces/{space}/access");
    let ask = |method: &str, revision: &str, body: Option<serde_json::Value>| {
        let body = body.map(|body| body.to_string());
        let answer = common::http(
            hub.port,
            method,
            &hub.host(),
            &path,
            &[
                ("Authorization", &format!("Bearer {token}")),
                ("Content-Type", "application/json"),
                ("If-Match", revision),
            ],
            body.as_deref().map(str::as_bytes),
        );
        assert_eq!(answer.status, 200, "{}", answer.text());
        answer.json()
    };
    let now = ask("GET", "0", None)["revision"].to_string();
    ask(
        "PUT",
        &now,
        Some(json!({"visibility": "private", "rules": rules})),
    );
}

#[test]
fn a_galaxys_space_says_who_may_use_it_and_why() {
    if skipped() {
        return;
    }
    let seen = galaxies("access", 0);
    let text = |key: &str| text_of(&seen, key);
    let row = |key: &str, name: &str| {
        row_of(&seen, key, name).unwrap_or_else(|| panic!("{name}: {seen}"))
    };
    let bound = "A rule for this user, which counts only while they are a member of the galaxy";
    // The access changed after the page was drawn: nothing is prepared, the
    // page says so and shows what there is now.
    let conflict = &seen["conflict"];
    assert_eq!(conflict["at"], true, "{seen}");
    let focus = conflict["focus"].as_str().unwrap();
    assert!(focus.contains("no review was prepared"), "{seen}");
    let shown = conflict["rows"].as_array().unwrap();
    for name in ["newbie", "lone"] {
        assert!(shown.iter().any(|r| r[0] == name), "{name}: {seen}");
    }
    assert_eq!(
        conflict["after"]["rules"].as_array().unwrap().len(),
        2,
        "{seen}"
    );
    let limited = "What a user may do is also limited by their server role.";
    assert!(text("sources_view").contains(limited), "{seen}");
    assert!(text("sources_view").contains("Its members have what their role in the galaxy gives"));
    // A disabled account, and who opens a public space without an account.
    let off = "The account is disabled, so it gives nothing.";
    let anyone = "Anyone, without signing in";
    let public = "The space is public. Everyone with an account has the role viewer";
    for key in ["public", "older"] {
        assert_eq!(row(key, anyone), [anyone, public, "can only open it"]);
    }
    assert_eq!(
        row("public", "lone")[1],
        format!("A rule for this user. {off}")
    );
    // An older node says neither who is disabled nor what the galaxy gives.
    assert_eq!(row("older", "lone")[1], "A rule for this user");
    assert_eq!(seen["older"].as_array().unwrap().len(), 3, "{seen}");
    assert!(seen["older_had"].as_i64().unwrap() > 3, "{seen}");
    assert_eq!(
        row("sources", "lone"),
        ["lone", "A rule for this user", "owner"]
    );
    assert_eq!(row("sources", "gpub"), ["gpub", bound, "collaborator"]);
    let team = "This group has the role member in the galaxy";
    assert_eq!(row("sources", "team"), ["team", team, "viewer"]);
    let held = "Their role in the galaxy is owner";
    let all = seen["sources"].as_array().unwrap();
    assert!(
        all.iter()
            .any(|r| r[0] == "1 user" && r[1] == held && r[2] == "owner"),
        "{seen}"
    );
    // Only a rule can be changed here; one by the galaxy only taken away.
    for r in all {
        let (name, action) = (r[0].as_str().unwrap(), r[3].as_str().unwrap());
        assert_eq!(
            action.contains("Take away"),
            ["lone", "gpub"].contains(&name),
            "{r}"
        );
        assert_eq!(action.contains("Change the role"), name == "lone", "{r}");
    }
    assert!(text("sources_view").contains("Who can use this space, and why"));
    // Who is no member learns the rules, and that there is more.
    let names: Vec<&str> = seen["outside"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r[0].as_str().unwrap())
        .collect();
    assert_eq!(names, ["lone", "gpub"], "{seen}");
    assert!(
        text("outside_view").contains("Members of the galaxy can use it too."),
        "{seen}"
    );
    assert!(
        text("outside_page").contains("The galaxy analytics"),
        "{seen}"
    );
    assert_eq!(seen["outside_links"], 0, "{seen}");
    assert_eq!(seen["link"], json!([["analytics", "#/galaxies/analytics"]]));
    // One rule goes: the one by the galaxy stays, and so does the one that
    // was given after the page was drawn.
    let review = text("away_review");
    assert!(
        review.contains("lone") && !review.contains("gpub"),
        "{review}"
    );
    assert!(!review.contains("newbie"), "{review}");
    let left = |key: &str, list: &str| {
        let rules = seen[key][list].as_array().cloned().unwrap_or_default();
        let names = rules.iter().map(|r| r["principal"].as_str().unwrap());
        names.map(str::to_owned).collect::<Vec<_>>()
    };
    assert_eq!(left("after", "rules"), ["newbie"], "{seen}");
    assert_eq!(left("after", "galaxy_bound"), ["gpub"], "{seen}");
    // A role for its holder is refused here before anything is asked.
    assert_eq!(seen["asked"], json!([]), "{seen}");
    assert!(text("bound_review").contains("gpub"), "{seen}");
    assert_eq!(left("end", "rules"), ["newbie"], "{seen}");
    assert_eq!(left("end", "galaxy_bound"), [""; 0], "{seen}");
    assert_eq!(seen["moon"], true, "{seen}");
    assert_eq!(seen["newer"], seen["asleep"], "{seen}");
    let asleep = format!("{bound}. They are not a member now, so it gives nothing.");
    assert_eq!(row("asleep", "gpub")[1], asleep, "{seen}");
    complaints_are(&seen, vec![refused("409 (Conflict)")]);
}

#[test]
fn a_review_of_a_galaxy_that_is_refused_or_lost_says_so_and_can_be_asked_again() {
    if skipped() {
        return;
    }
    let seen = galaxies("trouble", 0);
    assert!(
        text_of(&seen, "refused").contains("galaxy.last_owner"),
        "{seen}"
    );
    assert!(
        text_of(&seen, "unknown").contains("request.not_found"),
        "{seen}"
    );
    assert_eq!(
        seen["lost"], "The Hub did not answer. Check your connection and try again.",
        "{seen}"
    );
    assert_eq!(seen["kept"], "newbie", "{seen}");
    complaints_are(
        &seen,
        vec![
            refused("409 (Conflict)"),
            refused("404 (Not Found)"),
            "Failed to load resource: net::ERR_FAILED".to_owned(),
        ],
    );
}
