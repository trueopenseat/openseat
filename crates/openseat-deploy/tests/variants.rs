//! Variants of a document (stage 3d, piece 3d.2-A1): checked in the plan
//! phase and at a rollback, run by name, published each to itself only
//! with its present values, and limited by `concurrency` one by one.
//! Piece 3d.2-A2: the refresh at each activation, the outputs kept, and a
//! removed variant's seven days.

mod common;

use common::*;
use openseat_deploy::{DeployConfig, MailParts, RunLimits, RunRequest};
use openseat_exec::fake::RunBehaviour;
use openseat_store::model::{ChangeState, Run, Space};
use openseat_store::repo::{MailRepo, RunRepo, SpaceRepo, VariantRepo};
use openseat_types::api::Phase;
use openseat_types::api::mail::SetMailSettings;
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{RunId, SpaceId};
use openseat_types::mail::{
    Address, FollowMailFacts, MailFacts, MailMessage, MailRole, Recipient, SendError,
};
use openseat_types::ports::{MailSender, PortFuture, Recipients};
use openseat_types::ports::{OutputLocator, StaticContent};
use openseat_types::spec::RunEnd;
use std::sync::Arc;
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

/// Deploys the project; the render of the default writes `page`. Then
/// waits for the refresh of the variants, which renders the fake's page
/// unless a test pushed another.
async fn deploy(hub: &Hub, space: SpaceId, project: &str, page: &str) {
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", page)]));
    hub.deploy(
        space,
        &[("openseat.toml", project), ("report.qmd", "# Report\n")],
    )
    .await;
    settle(hub, space).await;
}

/// Deploys the project as [`deploy`] does, and the refresh of each of
/// `variants` variants fails, which leaves each the output it has.
async fn deploy_refresh_fails(
    hub: &Hub,
    space: SpaceId,
    project: &str,
    page: &str,
    variants: usize,
) {
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", page)]));
    for _ in 0..variants {
        hub.fake.push_run_behaviour(RunBehaviour::fails(3));
    }
    hub.deploy(
        space,
        &[("openseat.toml", project), ("report.qmd", "# Report\n")],
    )
    .await;
    settle(hub, space).await;
}

/// The page the fake's runs write when a test pushed none.
const FAKE: &str = "<p>fake</p>";

/// The space's refresh runs that are queued or running.
async fn refreshing(hub: &Hub, space: SpaceId) -> Vec<Run> {
    hub.store
        .list_unfinished_runs()
        .await
        .unwrap()
        .into_iter()
        .filter(|run| run.space_id == space && run.trigger == RunTrigger::Refresh)
        .collect()
}

/// Waits until no refresh run of the space is queued or running.
async fn settle(hub: &Hub, space: SpaceId) {
    for _ in 0..4000 {
        if refreshing(hub, space).await.is_empty() {
            return;
        }
        tick(hub).await;
    }
    panic!("the refresh runs did not end");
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
    hub.run_ended(id).await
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
    // The deployment's refresh rendered it; not a variant: nothing.
    assert_eq!(page(&hub, space.id, "apac"), FAKE);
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
    // The deployment's render and the refresh of `apac`, nothing more.
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        2
    );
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

/// Lets two minutes pass, a look of the runner at a time.
async fn a_while(hub: &Hub) {
    hub.clock.advance(Duration::from_secs(120));
    for _ in 0..20 {
        tick(hub).await;
    }
}

/// C151(7), C152(6): the test start of a standing refusal goes to each
/// waiting variant of one space in turn, not to two of them. With a run
/// of each of three variants held and every test start unseen, three
/// tries start each run once, and six start each twice; every run keeps
/// its attempt. The runs are of one space, so the turn of the spaces
/// does not order them. Mutation caught: the pass over the variant that
/// was the test last only (two variants then take the tests by turns,
/// and the third is never tried).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_test_start_goes_to_each_of_three_variants_of_a_space_in_turn() {
    let hub = Hub::with(with_runs(RunLimits {
        per_space: 4,
        ..config().runs
    }))
    .await;
    let space = report(&hub).await;
    let project = report_project(&variants(&["a", "b", "c"]));
    deploy(&hub, space.id, &project, "default").await;
    settle(&hub, space.id).await;
    hub.fake
        .set_run_behaviour(RunBehaviour::succeeds(&[("index.html", FAKE)]));
    hub.fake
        .set_runtime_refusal(Some("no source of liveness sees the containers"));
    let mut runs = Vec::new();
    for name in ["a", "b", "c"] {
        runs.push(run_variant(&hub, space.id, name).await.unwrap().id);
    }
    let starts = |hub: &Hub| {
        runs.iter()
            .map(|id| {
                hub.fake
                    .calls()
                    .iter()
                    .filter(|call| matches!(call, openseat_exec::fake::Call::StartRun { run } if run == id))
                    .count()
            })
            .collect::<Vec<_>>()
    };
    a_while(&hub).await;
    assert_eq!(starts(&hub), [0, 0, 0]);
    for tries in 1..=6 {
        openseat_exec::Backend::retry_runtime(&hub.fake)
            .await
            .unwrap();
        hub.until(
            "the test start to be asked and its run to wait again",
            || async {
                tick(&hub).await;
                let mut waiting = 0;
                for id in &runs {
                    if hub.deployer.run(*id).await.unwrap().state == RunState::Queued {
                        waiting += 1;
                    }
                }
                starts(&hub).iter().sum::<usize>() == tries && waiting == 3
            },
        )
        .await;
        a_while(&hub).await;
        assert_eq!(starts(&hub).iter().sum::<usize>(), tries, "one start a try");
        if tries % 3 == 0 {
            assert_eq!(starts(&hub), [tries / 3; 3], "each variant had its turn");
        }
    }
    for id in &runs {
        let run = hub.deployer.run(*id).await.unwrap();
        assert_eq!(run.attempt, 1, "{run:?}");
    }
    hub.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    for id in &runs {
        let ran = ended(&hub, *id).await;
        assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
        assert_eq!(ran.attempt, 1, "{ran:?}");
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
    deploy_refresh_fails(&hub, space.id, &report_project(&apac), "two", 1).await;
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
    deploy_refresh_fails(&hub, space.id, &report_project(amer), "three", 1).await;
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
    deploy_refresh_fails(&hub, space.id, &later, "two", 1).await;
    assert_eq!(served(&hub, space.id, "apac"), StaticContent::NoOutput);
    let changed = hub.events.last("variants.changed").unwrap();
    assert_eq!(changed.detail["changed"], serde_json::json!(["apac"]));
    let run = publish(&hub, space.id, "apac 2027").await;
    assert_eq!(
        serde_json::Value::Object(run.params.unwrap()),
        serde_json::json!({ "region": "APAC", "year": 2027 })
    );
    assert_eq!(page(&hub, space.id, "apac"), "apac 2027");

    // A deployment that leaves the values as they are keeps the output,
    // also when its refresh fails.
    deploy_refresh_fails(&hub, space.id, &later, "three", 1).await;
    assert_eq!(page(&hub, space.id, "apac"), "apac 2027");

    // The variant's own values change.
    let amer = "[variants.apac]\nparams = { region = \"AMER\" }\n";
    deploy_refresh_fails(
        &hub,
        space.id,
        &report_project(amer).replace("default = 2026", "default = 2027"),
        "four",
        1,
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
        .activate_version(
            space.id,
            hub.user,
            1,
            true,
            openseat_deploy::Asked::by_the_hub(),
        )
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
        .activate_version(
            space.id,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.succeeded(&change).await;
    assert!(hub.reload(space.id).await.settings.variants.is_empty());
    let changed = hub.events.last("variants.changed").unwrap();
    assert_eq!(changed.detail["removed"], serde_json::json!(["apac"]));
    assert_eq!(served(&hub, space.id, "apac"), StaticContent::NoSuchVariant);
}

// Piece 3d.2-A2: the refresh at activation, retention, the seven days.

struct AcceptAll;

impl MailSender for AcceptAll {
    fn send<'a>(&'a self, _: &'a MailMessage) -> PortFuture<'a, Result<String, SendError>> {
        Box::pin(async { Ok("250 ok".to_owned()) })
    }
}

struct NoOne;

impl Recipients for NoOne {
    fn resolve<'a>(
        &'a self,
        _: SpaceId,
        _: MailRole,
    ) -> PortFuture<'a, openseat_types::Result<Vec<Recipient>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn wants_mail<'a>(&'a self, _: &'a Address) -> PortFuture<'a, openseat_types::Result<bool>> {
        Box::pin(async { Ok(true) })
    }
}

/// Mail on, with lists for the default rendering of `space`.
async fn mail_on(hub: &Hub, space: SpaceId) {
    hub.deployer.set_mail(MailParts {
        sender: Arc::new(AcceptAll),
        recipients: Arc::new(NoOne),
        compose: Arc::new(|f: &MailFacts| MailMessage {
            to: f.to.clone(),
            subject: String::new(),
            body: String::new(),
        }),
        compose_follow: Arc::new(|f: &FollowMailFacts| MailMessage {
            to: f.to.clone(),
            subject: String::new(),
            body: String::new(),
        }),
        hub_host: "hub.example.com".into(),
        allowed_domains: vec!["example.com".into()],
        per_space_per_hour: 200,
        per_hour: 2000,
    });
    let revision = hub.deployer.mail_settings(space).await.unwrap().revision;
    hub.deployer
        .set_mail_settings(
            space,
            hub.user,
            revision,
            &SetMailSettings {
                on_success: vec!["readers@example.com".into()],
                on_failure: vec!["owner@example.com".into()],
            },
        )
        .await
        .unwrap();
}

async fn refresh_runs(hub: &Hub, space: SpaceId) -> Vec<Run> {
    hub.store
        .list_runs(space, None, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|run| run.trigger == RunTrigger::Refresh)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_queues_a_refresh_of_each_variant_that_sends_no_mail_and_is_not_retried() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    deploy(&hub, space.id, &report_project(""), "default").await;
    mail_on(&hub, space.id).await;
    // `retries` would try other runs again; a refresh never.
    let project = report_project(&format!("[job]\nretries = 2\n\n{}", variants(&["a", "b"])));
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "rendered")]));
    hub.fake.push_run_behaviour(RunBehaviour::fails(3));
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("report.qmd", "# Report\n")],
    )
    .await;
    settle(&hub, space.id).await;
    let refresh = refresh_runs(&hub, space.id).await;
    assert_eq!(refresh.len(), 2, "{refresh:?}");
    let version = hub.active_version(space.id).await;
    let mut names: Vec<&str> = refresh.iter().map(|r| r.variant.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["a", "b"]);
    let mut states = Vec::new();
    for run in &refresh {
        assert_eq!(run.version_id, version.id);
        assert_eq!(run.requested_by, None);
        assert!(!run.params_given);
        assert_eq!(
            serde_json::Value::Object(run.params.clone().unwrap()),
            serde_json::json!({ "region": "APAC", "year": 2026 })
        );
        // No mail, whether it succeeded or failed.
        assert!(hub.store.mail_of_run(run.id).await.unwrap().is_empty());
        states.push(run.state);
    }
    states.sort_by_key(|s| s.as_str());
    assert_eq!(states, [RunState::Failed, RunState::Succeeded]);
    // The failed one was not tried again: no retry exists, and nothing waits.
    hub.clock.advance(Duration::from_secs(3600));
    hub.breathe().await;
    let runs = hub.store.list_runs(space.id, None, 100).await.unwrap();
    assert!(
        runs.iter().all(|r| r.trigger != RunTrigger::Retry),
        "{runs:?}"
    );
    assert!(refreshing(&hub, space.id).await.is_empty());
    // The queued events name the variant and the trigger, never a value.
    let queued: Vec<_> = hub
        .events
        .all()
        .into_iter()
        .filter(|e| e.kind == "run.queued" && e.detail["trigger"] == "refresh")
        .collect();
    assert_eq!(queued.len(), 2);
    assert!(
        queued
            .iter()
            .all(|e| !e.detail.to_string().contains("APAC"))
    );
    // A failing run of a variant that a person asked for is tried again.
    hub.fake.push_run_behaviour(RunBehaviour::fails(3));
    let asked = run_variant(&hub, space.id, "a").await.unwrap();
    assert_eq!(ended(&hub, asked.id).await.state, RunState::Failed);
    let runs = hub.store.list_runs(space.id, None, 100).await.unwrap();
    assert!(runs.iter().any(|r| r.retry_of == Some(asked.id)));
    // Mail is on: a run of the default that a person asked for writes a
    // row to its list.
    hub.fake
        .set_run_behaviour(RunBehaviour::succeeds(&[("index.html", "x")]));
    let plain = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(ended(&hub, plain.id).await.state, RunState::Succeeded);
    assert_eq!(hub.store.mail_of_run(plain.id).await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_queues_the_refresh_too() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    deploy(&hub, space.id, &report_project(&variants(&["apac"])), "one").await;
    deploy(&hub, space.id, &report_project(&variants(&["apac"])), "two").await;
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.succeeded(&change).await;
    settle(&hub, space.id).await;
    let refresh = refresh_runs(&hub, space.id).await;
    assert_eq!(refresh.len(), 3);
    // The newest is of version 1, and published.
    assert_eq!(refresh[0].version_number, 1);
    assert_eq!(refresh[0].state, RunState::Succeeded);
    let current = hub.store.current_output(space.id, "apac").await.unwrap();
    assert_eq!(current.unwrap().run_id, refresh[0].id);
}

/// C31, and L6 of the review of 3d.2-A1: the refresh is stored though the
/// queue is full, and a refresh of an earlier version that has not
/// started is cancelled by the next activation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_queue_takes_the_refresh_and_an_earlier_versions_refresh_is_cancelled() {
    // A queue of 3 allows two variants.
    let hub = Hub::with(with_runs(RunLimits {
        queue: 3,
        per_space: 1,
        ..RunLimits::default()
    }))
    .await;
    let space = report(&hub).await;
    let project = report_project(&format!(
        "[job]\nconcurrency = \"queue\"\n\n{}",
        variants(&["apac", "b"])
    ));
    deploy(&hub, space.id, &project, "one").await;
    // One run goes and three of `b` wait: the queue is full.
    hub.fake.push_run_behaviour(RunBehaviour::Hangs);
    let going = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    until_running(&hub, going.id).await;
    for _ in 0..3 {
        run_variant(&hub, space.id, "b").await.unwrap();
    }
    let full = run_variant(&hub, space.id, "apac").await.unwrap_err();
    assert_eq!(full.code, ErrorCode::RunQueueFull);

    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("report.qmd", "# Report\n")],
    )
    .await;
    let first = refreshing(&hub, space.id).await;
    assert_eq!(first.len(), 2, "stored though the queue was full");
    assert!(first.iter().all(|r| r.state == RunState::Queued));
    assert!(first.iter().all(|r| r.version_number == 2));

    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "three")]));
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("report.qmd", "# Report\n")],
    )
    .await;
    for run in &first {
        let cancelled = hub.deployer.run(run.id).await.unwrap();
        assert_eq!(cancelled.state, RunState::Cancelled);
        assert_eq!(cancelled.reason, Some(ErrorCode::RunCancelled));
    }
    let event = hub.events.last("run.cancelled").unwrap();
    assert_eq!(event.detail["trigger"], "refresh");
    let second = refreshing(&hub, space.id).await;
    assert_eq!(second.len(), 2);
    assert!(second.iter().all(|r| r.version_number == 3));

    // Once the runs ahead of them end, the refresh runs of version 3
    // publish.
    hub.fake.end_run(going.id, RunEnd::Success, Some(0));
    for run in &second {
        assert_eq!(ended(&hub, run.id).await.state, RunState::Succeeded);
    }
    let current = hub.store.current_output(space.id, "apac").await.unwrap();
    assert_eq!(current.unwrap().version_number, 3);
}

/// C30 and C9: a removed variant is not served; its output comes back
/// within seven days only with the same complete values, and is deleted
/// otherwise and after seven days.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_variant_is_kept_seven_days_and_returns_only_with_its_values() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    let apac = report_project(&variants(&["apac"]));
    deploy(&hub, space.id, &apac, "one").await;
    let kept = publish(&hub, space.id, "apac").await;
    assert_eq!(page(&hub, space.id, "apac"), "apac");

    // Version 2 lacks it: printed, recorded, not served, but kept.
    let begun = hub
        .begin(
            space.id,
            &[
                ("openseat.toml", &report_project("")),
                ("report.qmd", "# R\n"),
            ],
        )
        .await;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    let done = hub.finish(begun.id).await;
    assert!(
        hub.log_lines(done.id)
            .iter()
            .any(|l| l.contains("variants removed: apac")),
        "{:?}",
        hub.log_lines(done.id)
    );
    let changed = hub.events.last("variants.changed").unwrap();
    assert_eq!(changed.detail["removed"], serde_json::json!(["apac"]));
    // L2 of the review of 3d.2-A1: the locator does not answer for it.
    assert_eq!(served(&hub, space.id, "apac"), StaticContent::NoSuchVariant);
    let output = hub.store.current_output(space.id, "apac").await.unwrap();
    assert_eq!(output.as_ref().map(|o| o.run_id), Some(kept.id));
    let gone = hub.store.gone_variants(space.id).await.unwrap();
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0].variant, "apac");
    assert_eq!(
        gone[0].params,
        serde_json::json!({ "region": "APAC", "year": 2026 })
    );

    // A rollback within the seven days brings it back with the same
    // values: its kept output is served again, even while its refresh
    // fails.
    hub.clock.advance(Duration::from_secs(3 * 24 * 3600));
    hub.fake.push_run_behaviour(RunBehaviour::fails(3));
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.succeeded(&change).await;
    settle(&hub, space.id).await;
    assert_eq!(page(&hub, space.id, "apac"), "apac");
    assert!(hub.store.gone_variants(space.id).await.unwrap().is_empty());
    assert!(hub.events.last("variants.purged").is_none());

    // Removed again, then back with other values: what was kept goes.
    deploy(&hub, space.id, &report_project(""), "three").await;
    let dir = hub.layout.output(space.id, output.unwrap().id);
    assert!(dir.is_dir());
    let amer = report_project("[variants.apac]\nparams = { region = \"AMER\" }\n");
    deploy_refresh_fails(&hub, space.id, &amer, "four", 1).await;
    assert_eq!(served(&hub, space.id, "apac"), StaticContent::NoOutput);
    assert_eq!(
        hub.store.current_output(space.id, "apac").await.unwrap(),
        None
    );
    assert!(!dir.exists());
    let of_apac = |outputs: Vec<openseat_store::model::Output>| {
        outputs.into_iter().filter(|o| o.variant == "apac").count()
    };
    assert_eq!(of_apac(hub.store.list_outputs(space.id).await.unwrap()), 0);
    let purged = hub.events.last("variants.purged").unwrap();
    assert_eq!(purged.detail["variant"], "apac");
    assert_eq!(purged.detail["cause"], "other_values");
    assert!(!purged.detail.to_string().contains("AMER"));

    // Its new output, then removed for good: after seven days of the
    // clock the hourly clean-up deletes it.
    publish(&hub, space.id, "amer").await;
    deploy(&hub, space.id, &report_project(""), "five").await;
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.variants, 0, "{report:?}");
    assert_eq!(of_apac(hub.store.list_outputs(space.id).await.unwrap()), 1);
    hub.clock.advance(Duration::from_secs(7 * 24 * 3600 + 1));
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.variants, 1, "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(of_apac(hub.store.list_outputs(space.id).await.unwrap()), 0);
    assert!(hub.store.gone_variants(space.id).await.unwrap().is_empty());
    let purged = hub.events.last("variants.purged").unwrap();
    assert_eq!(purged.detail["cause"], "seven_days");
    assert!(
        std::fs::read_dir(hub.layout.outputs(space.id))
            .unwrap()
            .count()
            <= 6,
        "only the default's outputs are left"
    );
}

/// C19: a variant keeps its output and the one before; the default keeps
/// `outputs_kept`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_variant_keeps_two_outputs_and_the_default_keeps_outputs_kept() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    let project = report_project(&format!(
        "[retention]\noutputs_kept = 3\n\n{}",
        variants(&["apac"])
    ));
    deploy(&hub, space.id, &project, "default").await;
    for n in 0..4 {
        publish(&hub, space.id, &format!("apac {n}")).await;
        hub.fake
            .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "default")]));
        let run = hub
            .deployer
            .request_run(space.id, Some(hub.user))
            .await
            .unwrap();
        assert_eq!(ended(&hub, run.id).await.state, RunState::Succeeded);
    }
    let count = |outputs: &[openseat_store::model::Output], variant: &str| {
        outputs.iter().filter(|o| o.variant == variant).count()
    };
    let outputs = hub.store.list_outputs(space.id).await.unwrap();
    // The refresh's and four more; the deployment's and four more.
    assert_eq!(count(&outputs, "apac"), 5);
    assert_eq!(count(&outputs, ""), 5);
    hub.clock.advance(Duration::from_secs(3600));
    let report = hub.deployer.run_once(hub.now()).await;
    assert!(report.errors.is_empty(), "{report:?}");
    let outputs = hub.store.list_outputs(space.id).await.unwrap();
    assert_eq!(count(&outputs, "apac"), 2);
    assert_eq!(count(&outputs, ""), 3);
    assert_eq!(page(&hub, space.id, "apac"), "apac 3");
    let deleted: Vec<_> = hub
        .events
        .all()
        .into_iter()
        .filter(|e| e.kind == "output.deleted" && e.detail["variant"] == "apac")
        .collect();
    assert_eq!(deleted.len(), 3);
}

/// M1 of the review of 3d.2-A1: a run of a variant whose stored values are
/// no longer the variant's in the present settings gets no state, so no
/// owner's token, though its version and the settings are those approved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_variant_run_with_values_the_settings_no_longer_have_gets_no_state() {
    let hub = Hub::with(with_runs(RunLimits {
        per_space: 1,
        ..RunLimits::default()
    }))
    .await;
    let space = report(&hub).await;
    let queue = "[job]\nconcurrency = \"queue\"\n\n";
    // X: `v` renders APAC.
    let x = report_project(&format!(
        "{queue}[variants.v]\nparams = {{ region = \"APAC\" }}\n"
    ));
    deploy(&hub, space.id, &x, "x").await;
    // A run of `v` waits behind a run that goes.
    hub.fake.push_run_behaviour(RunBehaviour::Hangs);
    let going = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    until_running(&hub, going.id).await;
    let waiting = run_variant(&hub, space.id, "v").await.unwrap();
    // Y: `v` renders AMER. Then back to X, keeping Y's settings.
    let y = report_project(&format!(
        "{queue}[variants.v]\nparams = {{ region = \"AMER\" }}\n"
    ));
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "y")]));
    hub.deploy(
        space.id,
        &[("openseat.toml", &y), ("report.qmd", "# Report\n")],
    )
    .await;
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            1,
            true,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.succeeded(&change).await;
    assert_eq!(hub.active_version(space.id).await.number, 1);
    let refresh = refreshing(&hub, space.id).await;
    assert_eq!(refresh.len(), 1, "Y's refresh was cancelled: {refresh:?}");

    hub.fake.end_run(going.id, RunEnd::Success, Some(0));
    ended(&hub, waiting.id).await;
    ended(&hub, refresh[0].id).await;
    let spec_of = |run: RunId| {
        hub.fake
            .run_specs()
            .into_iter()
            .find(|s| s.run_id == run)
            .unwrap()
    };
    // The run with X's values: no state. The refresh with the present
    // values: the state of the space.
    assert_eq!(spec_of(waiting.id).state, None);
    assert!(spec_of(refresh[0].id).state.is_some());
}

/// H1 of the review of 3d.2-A2: a project file may give a typed
/// parameter's value as text, as `openseat run --param` may. The settings
/// hold it as its type, so the variant is refreshed, publishes, keeps its
/// output at the next write of the settings, and its run gets the state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn values_given_as_text_are_stored_as_their_types() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    let project = report_project(
        "[params.closed]\ntype = \"boolean\"\ndefault = false\n\n\
         [params.share]\ntype = \"number\"\ndefault = 0.5\n\n\
         [variants.next]\nparams = { year = \"2027\", closed = \"true\", share = \"1.5\" }\n",
    );
    deploy(&hub, space.id, &project, "default").await;
    let stored = hub.store.space(space.id).await.unwrap().unwrap();
    let next = stored.settings.variants.values().next().unwrap();
    assert_eq!(
        serde_json::to_value(&next.params).unwrap(),
        serde_json::json!({ "year": 2027, "closed": true, "share": 1.5 })
    );
    let refresh = refresh_runs(&hub, space.id).await;
    assert_eq!(refresh.len(), 1, "{refresh:?}");
    assert_eq!(refresh[0].state, RunState::Succeeded);
    assert_eq!(
        serde_json::Value::Object(refresh[0].params.clone().unwrap()),
        serde_json::json!({ "region": "EMEA", "year": 2027, "closed": true, "share": 1.5 })
    );
    let current = hub.store.current_output(space.id, "next").await.unwrap();
    assert_eq!(current.map(|o| o.run_id), Some(refresh[0].id));
    assert_eq!(page(&hub, space.id, "next"), FAKE);
    let spec = hub
        .fake
        .run_specs()
        .into_iter()
        .find(|s| s.run_id == refresh[0].id)
        .unwrap();
    assert!(spec.state.is_some(), "the values hold");
    // A write of the settings keeps the output.
    let mut write = stored.clone();
    write.updated_at = hub.now();
    hub.store.update_space(&write).await.unwrap();
    let current = hub.store.current_output(space.id, "next").await.unwrap();
    assert_eq!(current.map(|o| o.run_id), Some(refresh[0].id));
    // A run asked for by name publishes too.
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "asked")]));
    let asked = run_variant(&hub, space.id, "next").await.unwrap();
    assert_eq!(ended(&hub, asked.id).await.state, RunState::Succeeded);
    assert_eq!(page(&hub, space.id, "next"), "asked");
}

/// L7 of the review of 3d.2-A2: a refresh does not start while a
/// deployment of its space is under way, when the owner's token is
/// withheld; it starts once the deployment is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_waits_while_a_deployment_is_under_way() {
    use openseat_store::model::{Deployment, DeploymentState};
    use openseat_store::repo::DeploymentRepo;
    let hub = Hub::new().await;
    let space = report(&hub).await;
    deploy(&hub, space.id, &report_project(&variants(&["apac"])), "one").await;
    let version = hub.active_version(space.id).await;
    let now = hub.now();
    let going = Deployment {
        id: openseat_types::id::DeploymentId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        space_id: space.id,
        bundle_id: Some(version.bundle_id),
        foreign_bundle_id: None,
        keep_settings: false,
        user_id: hub.user,
        state: DeploymentState::Starting,
        error_code: None,
        fault: None,
        version_id: None,
        finished_at: None,
        node_id: hub.deployer.config().node_id.clone(),
        run_id: None,
        source: None,
        trigger: Default::default(),
    };
    hub.store.lock_space(&going).await.unwrap();
    let done = refresh_runs(&hub, space.id).await.remove(0);
    let waiting = Run {
        id: RunId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        state: RunState::Queued,
        exit_code: None,
        reason: None,
        message: None,
        started_at: None,
        finished_at: None,
        instance_id: None,
        time_limit: None,
        ..done
    };
    hub.store.insert_run(&waiting).await.unwrap();
    for _ in 0..20 {
        tick(&hub).await;
    }
    let run = hub.deployer.run(waiting.id).await.unwrap();
    assert_eq!(run.state, RunState::Queued);
    let over = Deployment {
        state: DeploymentState::Failed,
        finished_at: Some(hub.now()),
        updated_at: hub.now(),
        ..going
    };
    hub.store
        .update_deployment(&over, DeploymentState::Starting)
        .await
        .unwrap();
    assert_eq!(ended(&hub, waiting.id).await.state, RunState::Succeeded);
}

/// A space keeps what was kept of at most 32 removed variants: an
/// activation that removes more deletes, with their files, those that
/// left longest ago, and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_keeps_at_most_32_removed_variants() {
    let hub = Hub::with(with_runs(RunLimits {
        queue: 40,
        ..RunLimits::default()
    }))
    .await;
    let space = report(&hub).await;
    let many: Vec<String> = (0..32).map(|n| format!("v{n:02}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    deploy(&hub, space.id, &report_project(&variants(&many)), "one").await;
    let kept = hub.store.current_output(space.id, "v00").await.unwrap();
    let dir = hub.layout.output(space.id, kept.unwrap().id);
    assert!(dir.is_dir());
    deploy(&hub, space.id, &report_project(&variants(&["w"])), "two").await;
    assert_eq!(hub.store.gone_variants(space.id).await.unwrap().len(), 32);
    assert!(hub.events.last("variants.purged").is_none());
    deploy(&hub, space.id, &report_project(""), "three").await;
    assert_eq!(hub.store.gone_variants(space.id).await.unwrap().len(), 32);
    let purged = hub.events.last("variants.purged").unwrap();
    assert_eq!(purged.detail["variant"], "v00");
    assert_eq!(purged.detail["cause"], "too_many");
    assert!(purged.detail["deployment"].is_string());
    assert!(!dir.exists());
    assert_eq!(
        hub.store.current_output(space.id, "v00").await.unwrap(),
        None
    );
}
