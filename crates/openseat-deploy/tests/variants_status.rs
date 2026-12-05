//! Variants as the rest of the Hub sees them (stage 3d, piece 3d.2-C):
//! the status of a document describes its default rendering only, and a
//! document published from Connect keeps its variants across a
//! republish (C20).

mod common;

use common::*;
use openseat_deploy::RunRequest;
use openseat_deploy::deployment::DeployFrom;
use openseat_exec::fake::RunBehaviour;
use openseat_store::model::{DeploymentState, Run, Space};
use openseat_store::repo::RunRepo;
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::foreign::{Conversion, ForeignConverter, Lock, ReadFile, Refusal};
use openseat_types::id::{RunId, SpaceId};
use openseat_types::ports::{FileEntry, OutputLocator, StaticContent};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const PROJECT: &str = r#"schema_version = 1

[space]
name = "report"
type = "quarto"

[params.region]
type = "string"
default = "EMEA"
choices = ["EMEA", "APAC", "AMER"]

[variants.apac]
params = { region = "APAC" }
"#;

async fn report(hub: &Hub) -> Space {
    hub.deployer.start_runner();
    hub.deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0
}

async fn ended(hub: &Hub, id: RunId) -> Run {
    for _ in 0..4000 {
        let run = hub.deployer.run(id).await.unwrap();
        if run.state.is_terminal() {
            return run;
        }
        hub.clock.advance(Duration::from_millis(500));
        hub.breathe().await;
    }
    panic!("run {id} did not end");
}

/// Waits until the runs an activation queued, the variants' refreshes
/// among them, have ended (piece 3d.2-A2).
async fn settle(hub: &Hub, space: SpaceId) {
    for _ in 0..4000 {
        let going = hub.store.list_unfinished_runs().await.unwrap();
        if !going.iter().any(|run| run.space_id == space) {
            return;
        }
        hub.clock.advance(Duration::from_millis(500));
        hub.breathe().await;
    }
    panic!("the runs of the activation did not end");
}

async fn run_apac(hub: &Hub, space: SpaceId, behaviour: RunBehaviour) -> Run {
    hub.fake.push_run_behaviour(behaviour);
    let run = hub
        .deployer
        .request_run_with(
            space,
            Some(hub.user),
            &RunRequest {
                variant: Some("apac".to_owned()),
                ..RunRequest::default()
            },
            RunTrigger::Api,
        )
        .await
        .unwrap();
    ended(hub, run.id).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_documents_status_is_that_of_its_default_rendering() {
    let hub = Hub::new().await;
    let space = report(&hub).await;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "default")]));
    hub.deploy(
        space.id,
        &[("openseat.toml", PROJECT), ("report.qmd", "# Report\n")],
    )
    .await;
    settle(&hub, space.id).await;
    let space = hub.reload(space.id).await;
    let before = hub.deployer.job_status(&space).await.unwrap().unwrap();
    let deployed = before.last_run.clone().unwrap();
    assert_eq!(deployed.trigger, RunTrigger::Deploy);

    // A failed run of the variant is not the report's last run, and the
    // report still shows its default.
    let failed = run_apac(&hub, space.id, RunBehaviour::fails(1)).await;
    assert_eq!(failed.state, RunState::Failed);
    let after = hub.deployer.job_status(&space).await.unwrap().unwrap();
    assert_eq!(after.last_run.unwrap().id, deployed.id);
    assert_eq!(after.state, before.state);
    assert_eq!(
        after.current_output.map(|o| o.id),
        before.current_output.map(|o| o.id)
    );

    // A variant's published output is not the default's either.
    let published = run_apac(
        &hub,
        space.id,
        RunBehaviour::succeeds(&[("index.html", "apac")]),
    )
    .await;
    assert_eq!(published.state, RunState::Succeeded);
    let after = hub.deployer.job_status(&space).await.unwrap().unwrap();
    assert_eq!(after.last_run.unwrap().id, deployed.id);
    assert_eq!(after.current_output.unwrap().variant, "");
}

const FORMAT: &str = "test";

/// Converts an archive with `manifest.json` to a `quarto` bundle of its
/// other files, as the Connect extension's converter would: without
/// `[params]` or `[variants]`.
struct ToQuarto;

impl ForeignConverter for ToQuarto {
    fn format(&self) -> &str {
        FORMAT
    }

    fn describe(&self, files: &[FileEntry], _read: ReadFile<'_>) -> Result<Conversion, Refusal> {
        Ok(Conversion {
            content_type: "quarto".into(),
            type_settings: BTreeMap::new(),
            interpreter: None,
            add_files: Vec::new(),
            keep_files: files
                .iter()
                .map(|f| f.path.clone())
                .filter(|p| p != "manifest.json")
                .collect(),
            lock: Lock::None,
            notes: Vec::new(),
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_document_published_from_connect_keeps_its_variant_across_a_republish() {
    let hub = Hub::new().await;
    hub.deployer.add_converter(Arc::new(ToQuarto));
    let space = report(&hub).await;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "default")]));
    hub.deploy(
        space.id,
        &[("openseat.toml", PROJECT), ("report.qmd", "# Report\n")],
    )
    .await;
    settle(&hub, space.id).await;
    let rendered = run_apac(
        &hub,
        space.id,
        RunBehaviour::succeeds(&[("index.html", "apac")]),
    )
    .await;
    assert_eq!(rendered.state, RunState::Succeeded);
    let before = hub.reload(space.id).await.settings.variants;

    // The republish: the converted project has neither `[params]` nor
    // `[variants]`.
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "default 2")]));
    let files = [
        ("manifest.json", "{\"version\": 1}"),
        ("report.qmd", "# Report, again\n"),
    ];
    let held = hub
        .deployer
        .hold_archive(space.id, FORMAT, &archive(&files), hub.user)
        .await
        .unwrap();
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            DeployFrom::Foreign(held.id),
            hub.user,
            false,
            // As the Connect extension deploys: with the kept settings.
            true,
        )
        .await
        .unwrap();
    let ended_deployment = hub.finish(begun.id).await;
    assert_eq!(
        ended_deployment.state,
        DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&ended_deployment)
    );
    settle(&hub, space.id).await;
    let after = hub.reload(space.id).await;
    assert_eq!(after.settings.variants, before);
    assert_eq!(hub.active_version(space.id).await.params.len(), 1);
    // The variant is still a variant of the space, and runs with its
    // values under the new version.
    assert_ne!(
        hub.deployer.outputs().current(space.id, "apac"),
        StaticContent::NoSuchVariant
    );
    let again = run_apac(
        &hub,
        space.id,
        RunBehaviour::succeeds(&[("index.html", "apac 2")]),
    )
    .await;
    assert_eq!(again.state, RunState::Succeeded);
    assert_eq!(
        serde_json::Value::Object(again.params.unwrap()),
        serde_json::json!({ "region": "APAC" })
    );
    match hub.deployer.outputs().current(space.id, "apac") {
        StaticContent::Output(dir) => assert_eq!(
            std::fs::read_to_string(dir.path.join("index.html")).unwrap(),
            "apac 2"
        ),
        other => panic!("{other:?}"),
    }
}
