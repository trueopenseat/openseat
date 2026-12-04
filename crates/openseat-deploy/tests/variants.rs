//! Variants of a document (stage 3d, piece 3d.2-A1): checked in the plan
//! phase and at a rollback, run by name, published each to itself only
//! with its present values, and limited by `concurrency` one by one.

mod common;

use common::*;
use openseat_deploy::{DeployConfig, RunLimits, RunRequest};
use openseat_exec::fake::RunBehaviour;
use openseat_store::model::{ChangeState, Run, Space};
use openseat_store::repo::{RunRepo, SpaceRepo};
use openseat_types::api::Phase;
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{RunId, SpaceId};
use openseat_types::ports::{OutputLocator, StaticContent};
use openseat_types::spec::RunEnd;
use std::time::Duration;

const PARAMS: &str = r#"[params.region]
type = "string"
default = "EMEA"
choices = ["EMEA", "APAC", "AMER"]

[params.year]
type = "integer"
default = 2026
"#;

fn with_runs(runs: RunLimits) -> DeployConfig {
    DeployConfig { runs, ..config() }
}

fn report_project(more: &str) -> String {
    format!(
        "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n\n{PARAMS}\n{more}"
    )
}

/// `[variants.<name>]` with a region, for each name.
fn variants(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| format!("[variants.{name}]\nparams = {{ region = \"APAC\" }}\n"))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn report(hub: &Hub) -> Space {
    hub.deployer.start_runner();
    hub.deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0
}

/// Deploys the project; the render of the default writes `page`.
async fn deploy(hub: &Hub, space: SpaceId, project: &str, page: &str) {
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", page)]));
    hub.deploy(
        space,
        &[("openseat.toml", project), ("report.qmd", "# Report\n")],
    )
    .await;
}

/// Deploys the project and expects the plan phase to refuse it.
async fn refused_deploy(hub: &Hub, space: SpaceId, project: &str, code: ErrorCode) -> String {
    let begun = hub
        .begin(
            space,
            &[("openseat.toml", project), ("report.qmd", "# Report\n")],
        )
        .await;
    let ended = hub.finish(begun.id).await;
    hub.assert_failed(&ended, code, Phase::Plan).await.message
}

async fn tick(hub: &Hub) {
    hub.clock.advance(Duration::from_millis(500));
    hub.breathe().await;
}

async fn ended(hub: &Hub, id: RunId) -> Run {
    for _ in 0..4000 {
        let run = hub.deployer.run(id).await.unwrap();
        if run.state.is_terminal() {
            return run;
        }
        tick(hub).await;
    }
    panic!("run {id} did not end");
}

async fn until_running(hub: &Hub, id: RunId) {
    for _ in 0..4000 {
        let run = hub.deployer.run(id).await.unwrap();
        if run.state == RunState::Running && hub.fake.running_runs().contains(&id) {
            return;
        }
        assert!(!run.state.is_terminal(), "{run:?}");
        hub.breathe().await;
    }
    panic!("run {id} did not start");
}

async fn run_variant(hub: &Hub, space: SpaceId, name: &str) -> Result<Run, Error> {
    hub.deployer
        .request_run_with(
            space,
            Some(hub.user),
            &RunRequest {
                variant: Some(name.to_owned()),
                ..RunRequest::default()
            },
            RunTrigger::Api,
        )
        .await
}

/// Renders `apac`, which writes `text`; the run must publish.
async fn publish(hub: &Hub, space: SpaceId, text: &str) -> Run {
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", text)]));
    let run = run_variant(hub, space, "apac").await.unwrap();
    assert_eq!(ended(hub, run.id).await.state, RunState::Succeeded);
    run
}

fn served(hub: &Hub, space: SpaceId, variant: &str) -> StaticContent {
    hub.deployer.outputs().current(space, variant)
}

fn page(hub: &Hub, space: SpaceId, variant: &str) -> String {
    match served(hub, space, variant) {
        StaticContent::Output(dir) => std::fs::read_to_string(dir.path.join("index.html")).unwrap(),
        other => panic!("`{variant}` serves no output: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_variant_is_rendered_with_its_values_and_published_to_itself() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    deploy(
        &hub,
        space.id,
        &report_project(&variants(&["apac"])),
        "default",
    )
    .await;
    assert_eq!(page(&hub, space.id, ""), "default");
    // In the settings, no output yet; not a variant: nothing.
    assert_eq!(served(&hub, space.id, "apac"), StaticContent::NoOutput);
    assert_eq!(served(&hub, space.id, "emea"), StaticContent::NoSuchVariant);

    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "apac")]));
    let run = run_variant(&hub, space.id, "apac").await.unwrap();
    assert_eq!(run.variant, "apac");
    assert!(!run.params_given, "a variant's values are in the settings");
    assert_eq!(
        serde_json::Value::Object(run.params.clone().unwrap()),
        serde_json::json!({ "region": "APAC", "year": 2026 })
    );
    let queued = hub.events.last("run.queued").unwrap();
    assert_eq!(queued.detail["variant"], "apac");
    assert_eq!(ended(&hub, run.id).await.state, RunState::Succeeded);
    let spec = hub.fake.run_specs().pop().unwrap();
    assert_eq!(spec.env["OPENSEAT_VARIANT"], "apac");
    let file: serde_json::Value =
        serde_json::from_str(spec.params_file.as_deref().unwrap()).unwrap();
    assert_eq!(file, serde_json::json!({ "region": "APAC", "year": 2026 }));

    assert_eq!(page(&hub, space.id, "apac"), "apac");
    assert_eq!(page(&hub, space.id, ""), "default");
    let current = hub.store.current_output(space.id, "apac").await.unwrap();
    assert_eq!(current.unwrap().run_id, run.id);
    let published = hub.events.last("output.published").unwrap();
    assert_eq!(published.detail["variant"], "apac");
    // A default run is still the default's, with an empty variant.
    let spec = hub.fake.run_specs().remove(0);
    assert_eq!(spec.env["OPENSEAT_VARIANT"], "");
    // A load from the database finds the same.
    hub.deployer.load_outputs().await.unwrap();
    assert_eq!(page(&hub, space.id, "apac"), "apac");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_names_a_variant_of_the_settings_and_gives_no_values_with_it() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    deploy(
        &hub,
        space.id,
        &report_project(&variants(&["apac"])),
        "default",
    )
    .await;
    let error = hub
        .deployer
        .request_run_with(
            space.id,
            Some(hub.user),
            &RunRequest {
                variant: Some("apac".to_owned()),
                params: serde_json::json!({ "year": 2020 })
                    .as_object()
                    .cloned()
                    .unwrap(),
            },
            RunTrigger::Api,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ParamsInvalid);
    assert!(!error.message.contains("2020"), "{error}");
    let error = run_variant(&hub, space.id, "emea").await.unwrap_err();
    assert_eq!(error.code, ErrorCode::VariantsUnknown);
    assert_eq!(error.code.http_status(), Some(404));
    assert!(hub.store.list_runs(space.id, None, 10).await.unwrap().len() == 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_with_variants_that_break_a_rule_is_refused() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    deploy(&hub, space.id, &report_project(""), "default").await;
    for bad in [
        "[variants.apac]\nparams = { region = \"MARS\" }\n",
        "[variants.apac]\nparams = { year = \"soon\" }\n",
        "[variants.Apac]\nparams = { region = \"APAC\" }\n",
        "[variants.a--b]\nparams = { region = \"APAC\" }\n",
    ] {
        let message = refused_deploy(
            &hub,
            space.id,
            &report_project(bad),
            ErrorCode::VariantsInvalid,
        )
        .await;
        assert!(message.contains("[variants."), "{message}");
        assert!(
            !message.contains("MARS") && !message.contains("soon"),
            "{message}"
        );
    }
    // A variant naming a parameter the same deployment removed.
    let renamed = "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n\n\
                   [params.area]\ntype = \"string\"\ndefault = \"EMEA\"\n\n\
                   [variants.apac]\nparams = { region = \"APAC\" }\n";
    let message = refused_deploy(&hub, space.id, renamed, ErrorCode::VariantsInvalid).await;
    assert!(
        message.contains("apac") && message.contains("region"),
        "{message}"
    );
    // A variant of a script.
    let script = hub
        .deployer
        .ensure_space(
            &"nightly".parse().unwrap(),
            "script-bash",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    let project = format!(
        "schema_version = 1\n\n[space]\nname = \"nightly\"\ntype = \"script-bash\"\n\n{PARAMS}\n{}",
        variants(&["apac"])
    );
    let begun = hub
        .begin(
            script.id,
            &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
        )
        .await;
    let ended = hub.finish(begun.id).await;
    hub.assert_failed(&ended, ErrorCode::VariantsInvalid, Phase::Plan)
        .await;
    // Nothing of them was stored.
    assert!(hub.reload(space.id).await.settings.variants.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_number_of_variants_follows_the_run_queue() {
    for (queue, allowed) in [(0, 0), (3, 2), (40, 32)] {
        let hub = Hub::with(with_runs(RunLimits {
            queue,
            ..RunLimits::default()
        }))
        .await;
        let space = report(&hub).await;
        let names: Vec<String> = (0..=allowed).map(|n| format!("v{n}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let message = refused_deploy(
            &hub,
            space.id,
            &report_project(&variants(&names)),
            ErrorCode::VariantsInvalid,
        )
        .await;
        assert!(message.contains("at most"), "{queue}: {message}");
        if allowed > 0 {
            deploy(
                &hub,
                space.id,
                &report_project(&variants(&names[..names.len() - 1])),
                "default",
            )
            .await;
            assert_eq!(
                hub.reload(space.id).await.settings.variants.len(),
                usize::try_from(allowed).unwrap()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_over_a_lowered_limit_keeps_its_variants_and_adds_none() {
    // The operator lowered `limits.run_queue` to 3, which allows two.
    let hub = Hub::with(with_runs(RunLimits {
        queue: 3,
        ..RunLimits::default()
    }))
    .await;
    let space = report(&hub).await;
    deploy(&hub, space.id, &report_project(""), "default").await;
    // The space has three from before the limit was lowered.
    let three = report_project(&variants(&["a", "b", "c"]));
    let mut before = hub.reload(space.id).await;
    before.settings.variants = openseat_types::project::ProjectFile::parse(&three)
        .unwrap()
        .settings()
        .variants;
    before.updated_at = hub.now();
    hub.store.update_space(&before).await.unwrap();
    // It deploys again with the same three.
    deploy(&hub, space.id, &three, "again").await;
    assert_eq!(hub.reload(space.id).await.settings.variants.len(), 3);
    // A fourth is refused.
    let four = report_project(&variants(&["a", "b", "c", "d"]));
    refused_deploy(&hub, space.id, &four, ErrorCode::VariantsInvalid).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrency_applies_to_each_variant_and_the_limits_to_the_space() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    let project = report_project(&format!(
        "[job]\nconcurrency = \"skip\"\n\n{}",
        variants(&["a", "b", "c"])
    ));
    deploy(&hub, space.id, &project, "default").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    // The default and three variants, in the same minute: none refused.
    let mut runs = vec![
        hub.deployer
            .request_run(space.id, Some(hub.user))
            .await
            .unwrap(),
    ];
    for name in ["a", "b", "c"] {
        runs.push(run_variant(&hub, space.id, name).await.unwrap());
    }
    // A second of one variant while its run waits or goes: refused.
    let again = run_variant(&hub, space.id, "b").await.unwrap_err();
    assert_eq!(again.code, ErrorCode::RunAlreadyActive);
    until_running(&hub, runs[0].id).await;
    until_running(&hub, runs[1].id).await;
    for _ in 0..10 {
        tick(&hub).await;
        // `limits.runs_per_space` is 2.
        assert!(hub.fake.running_runs().len() <= 2);
    }
    assert_eq!(hub.fake.running_runs().len(), 2);
    // As runs end, the waiting ones start, never more than two.
    for (at, run) in runs.iter().enumerate() {
        let id = run.id;
        if at >= 2 {
            until_running(&hub, id).await;
        }
        assert!(hub.fake.running_runs().len() <= 2);
        hub.fake.end_run(id, RunEnd::Success, Some(0));
        ended(&hub, id).await;
    }
    for run in &runs {
        let run = hub.deployer.run(run.id).await.unwrap();
        assert_eq!(run.state, RunState::Succeeded, "{run:?}");
    }
    // Each variant published to itself.
    for name in ["a", "b", "c"] {
        assert!(matches!(
            served(&hub, space.id, name),
            StaticContent::Output(_)
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_ends_after_its_variant_changed_does_not_publish() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    let apac = variants(&["apac"]);
    deploy(&hub, space.id, &report_project(&apac), "one").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "apac one")]));
    let first = run_variant(&hub, space.id, "apac").await.unwrap();
    ended(&hub, first.id).await;
    assert_eq!(page(&hub, space.id, "apac"), "apac one");

    // A run that goes while a newer version with the same values becomes
    // active: it does not publish, and the variant keeps its output.
    hub.fake.push_run_behaviour(RunBehaviour::Hangs);
    let late = run_variant(&hub, space.id, "apac").await.unwrap();
    until_running(&hub, late.id).await;
    deploy(&hub, space.id, &report_project(&apac), "two").await;
    hub.fake.end_run(late.id, RunEnd::Success, Some(0));
    let late = ended(&hub, late.id).await;
    assert_eq!(late.state, RunState::Succeeded);
    assert!(late.message.unwrap().contains("not published"));
    assert_eq!(page(&hub, space.id, "apac"), "apac one");

    // A run that goes while a deployment changes the variant's values: it
    // does not publish, and the variant shows that it has no output yet.
    hub.fake.push_run_behaviour(RunBehaviour::Hangs);
    let stale = run_variant(&hub, space.id, "apac").await.unwrap();
    until_running(&hub, stale.id).await;
    let amer = "[variants.apac]\nparams = { region = \"AMER\" }\n";
    deploy(&hub, space.id, &report_project(amer), "three").await;
    let changed = hub.events.last("variants.changed").unwrap();
    assert_eq!(changed.detail["changed"], serde_json::json!(["apac"]));
    assert!(!changed.detail.to_string().contains("AMER"));
    hub.fake.end_run(stale.id, RunEnd::Success, Some(0));
    ended(&hub, stale.id).await;
    assert_eq!(served(&hub, space.id, "apac"), StaticContent::NoOutput);
    assert_eq!(
        hub.store.current_output(space.id, "apac").await.unwrap(),
        None
    );
    assert_eq!(page(&hub, space.id, ""), "three");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_of_values_shows_no_output_until_a_run_with_the_new_values_publishes() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    let apac = variants(&["apac"]);
    deploy(&hub, space.id, &report_project(&apac), "one").await;
    publish(&hub, space.id, "apac 2026").await;
    assert_eq!(page(&hub, space.id, "apac"), "apac 2026");

    // The default of a parameter the variant does not set changes.
    let later = report_project(&apac).replace("default = 2026", "default = 2027");
    deploy(&hub, space.id, &later, "two").await;
    assert_eq!(served(&hub, space.id, "apac"), StaticContent::NoOutput);
    let changed = hub.events.last("variants.changed").unwrap();
    assert_eq!(changed.detail["changed"], serde_json::json!(["apac"]));
    let run = publish(&hub, space.id, "apac 2027").await;
    assert_eq!(
        serde_json::Value::Object(run.params.unwrap()),
        serde_json::json!({ "region": "APAC", "year": 2027 })
    );
    assert_eq!(page(&hub, space.id, "apac"), "apac 2027");

    // A deployment that leaves the values as they are keeps the output.
    deploy(&hub, space.id, &later, "three").await;
    assert_eq!(page(&hub, space.id, "apac"), "apac 2027");

    // The variant's own values change.
    let amer = "[variants.apac]\nparams = { region = \"AMER\" }\n";
    deploy(
        &hub,
        space.id,
        &report_project(amer).replace("default = 2026", "default = 2027"),
        "four",
    )
    .await;
    assert_eq!(served(&hub, space.id, "apac"), StaticContent::NoOutput);
    publish(&hub, space.id, "amer").await;
    assert_eq!(page(&hub, space.id, "apac"), "amer");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_that_keeps_variants_the_version_cannot_take_is_refused() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    // Version 1 declares only `year`.
    let first = "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n\n\
                 [params.year]\ntype = \"integer\"\ndefault = 2026\n";
    deploy(&hub, space.id, first, "one").await;
    deploy(&hub, space.id, &report_project(&variants(&["apac"])), "two").await;
    let change = hub
        .deployer
        .activate_version(space.id, hub.user, 1, true)
        .await
        .unwrap();
    let ended = hub.finish_change(&change).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::VariantsInvalid));
    assert_eq!(hub.active_version(space.id).await.number, 2);
    // Without keeping the settings, version 1 comes back with its own,
    // which have no variants, and the removal is recorded.
    let change = hub
        .deployer
        .activate_version(space.id, hub.user, 1, false)
        .await
        .unwrap();
    hub.succeeded(&change).await;
    assert!(hub.reload(space.id).await.settings.variants.is_empty());
    let changed = hub.events.last("variants.changed").unwrap();
    assert_eq!(changed.detail["removed"], serde_json::json!(["apac"]));
    assert_eq!(served(&hub, space.id, "apac"), StaticContent::NoSuchVariant);
}
