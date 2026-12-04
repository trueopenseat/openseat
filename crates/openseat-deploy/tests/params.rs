//! Parameters of a job (stage 3d): the declarations a version stores, the
//! defaults each run gets as the plan states, and the declarations a
//! foreign bundle carries over from the active version.

mod common;

use common::*;
use openseat_deploy::deployment::DeployFrom;
use openseat_exec::fake::RunBehaviour;
use openseat_store::model::{DeploymentState, Space, Version};
use openseat_store::repo::{DeploymentRepo, SpaceRepo};
use openseat_types::api::Phase;
use openseat_types::api::runs::RunState;
use openseat_types::error::ErrorCode;
use openseat_types::foreign::{Conversion, ForeignConverter, Lock, ReadFile, Refusal};
use openseat_types::id::VersionId;
use openseat_types::params::ParamDecls;
use openseat_types::ports::FileEntry;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// One parameter of each type.
const PARAMS: &str = r#"[params.region]
type = "string"
default = "north"
choices = ["north", "south"]

[params.year]
type = "integer"
default = 2026

[params.rate]
type = "number"
default = 2.0

[params.draft]
type = "boolean"
default = false

[params.day]
type = "date"
default = 2026-11-28
"#;

fn job_project(name: &str, content_type: &str, more: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"{content_type}\"\n\n{more}")
}

async fn job_space(hub: &Hub, name: &str, content_type: &str) -> Space {
    hub.deployer.start_runner();
    hub.deployer
        .ensure_space(&name.parse().unwrap(), content_type, None, None, hub.user)
        .await
        .unwrap()
        .0
}

async fn ended_run(hub: &Hub, id: openseat_types::id::RunId) -> RunState {
    for _ in 0..4000 {
        let run = hub.deployer.run(id).await.unwrap();
        if run.state.is_terminal() {
            return run.state;
        }
        hub.clock.advance(Duration::from_millis(500));
        hub.breathe().await;
    }
    panic!("run {id} did not end");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_run_gets_one_variable_per_parameter_with_its_default() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "nightly", "script-bash").await;
    let project = job_project("nightly", "script-bash", PARAMS);
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    let version = hub.active_version(space.id).await;
    assert_eq!(version.params.len(), 5);
    assert_eq!(
        version.plan.job().unwrap().params,
        Some(openseat_types::plan::ParamDelivery::Env)
    );

    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(ended_run(&hub, run.id).await, RunState::Succeeded);
    let spec = hub.fake.run_specs().pop().unwrap();
    assert_eq!(spec.env["OPENSEAT_PARAM_region"], "north");
    assert_eq!(spec.env["OPENSEAT_PARAM_year"], "2026");
    assert_eq!(spec.env["OPENSEAT_PARAM_rate"], "2");
    assert_eq!(spec.env["OPENSEAT_PARAM_draft"], "false");
    assert_eq!(spec.env["OPENSEAT_PARAM_day"], "2026-11-28");
    assert_eq!(spec.params_file, None);
    // No value is in the command line.
    assert_eq!(spec.command, ["/bin/bash", "./main.sh"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_without_parameters_gets_no_variable_of_them() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "nightly", "script-bash").await;
    let project = job_project("nightly", "script-bash", "");
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    let version = hub.active_version(space.id).await;
    assert!(version.params.is_empty());
    assert_eq!(version.plan.job().unwrap().params, None);
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(ended_run(&hub, run.id).await, RunState::Succeeded);
    let spec = hub.fake.run_specs().pop().unwrap();
    assert!(!spec.env.keys().any(|k| k.starts_with("OPENSEAT_PARAM_")));
    assert_eq!(spec.params_file, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_document_render_reads_the_defaults_from_its_file() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", PARAMS);
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("report.html", "<p>one</p>")]));
    let deployment = hub
        .deploy(
            space.id,
            &[("openseat.toml", &project), ("report.qmd", "# One\n")],
        )
        .await;
    let run = deployment.run_id.unwrap();
    let spec = hub.fake.run_specs().pop().unwrap();
    let work = hub.layout.run_work(run);
    let file = work.join(".openseat-params.json");
    assert_eq!(
        spec.command,
        [
            "/opt/quarto/bin/quarto",
            "render",
            "./report.qmd",
            "--execute-params",
            file.to_str().unwrap(),
            "--output-dir",
            hub.layout.run_output(run).to_str().unwrap()
        ]
    );
    let json: serde_json::Value =
        serde_json::from_str(spec.params_file.as_deref().unwrap()).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "region": "north",
            "year": 2026,
            "rate": 2.0,
            "draft": false,
            "day": "2026-11-28",
        })
    );
    // No variable carries a value: the file does.
    assert!(!spec.env.keys().any(|k| k.starts_with("OPENSEAT_PARAM_")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parameters_of_a_service_or_breaking_a_rule_fail_the_plan() {
    let hub = Hub::new().await;
    let sales = hub.space("sales").await;
    let text = project("sales", PARAMS);
    let begun = hub.begin(sales.id, &fastapi_files(&text, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    hub.assert_failed(&ended, ErrorCode::ParamsInvalid, Phase::Plan)
        .await;

    let space = job_space(&hub, "nightly", "script-bash").await;
    let wrong = job_project(
        "nightly",
        "script-bash",
        "[params.year]\ntype = \"integer\"\ndefault = \"soon\"\n",
    );
    let begun = hub
        .begin(
            space.id,
            &[("openseat.toml", &wrong), ("main.sh", "echo hello\n")],
        )
        .await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::ParamsInvalid, Phase::Plan)
        .await;
    // A refusal never repeats the value.
    assert!(!error.message.contains("soon"), "{}", error.message);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_without_params_clears_the_declarations() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "nightly", "script-bash").await;
    let with = job_project("nightly", "script-bash", PARAMS);
    hub.deploy(
        space.id,
        &[("openseat.toml", &with), ("main.sh", "echo hello\n")],
    )
    .await;
    assert_eq!(hub.active_version(space.id).await.params.len(), 5);
    let without = job_project("nightly", "script-bash", "");
    hub.deploy(
        space.id,
        &[("openseat.toml", &without), ("main.sh", "echo hello\n")],
    )
    .await;
    let version = hub.active_version(space.id).await;
    assert_eq!(version.number, 2);
    assert!(version.params.is_empty());
}

const FORMAT: &str = "test";

/// Converts an archive with `manifest.json` to a `fastapi` bundle of its
/// other files, as a converter of the Connect extension would.
struct ToFastapi;

impl ForeignConverter for ToFastapi {
    fn format(&self) -> &str {
        FORMAT
    }

    fn describe(&self, files: &[FileEntry], _read: ReadFile<'_>) -> Result<Conversion, Refusal> {
        Ok(Conversion {
            content_type: "fastapi".into(),
            type_settings: BTreeMap::new(),
            interpreter: None,
            add_files: Vec::new(),
            keep_files: files
                .iter()
                .map(|f| f.path.clone())
                .filter(|p| p != "manifest.json")
                .collect(),
            lock: Lock::InBundle("uv.lock".into()),
            notes: Vec::new(),
        })
    }
}

async fn publish(hub: &Hub, space: &Space) -> openseat_store::model::Deployment {
    let files = [
        ("manifest.json", "{\"version\": 1}"),
        ("main.py", MAIN_PY),
        ("uv.lock", UV_LOCK),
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
            false,
        )
        .await
        .unwrap();
    hub.finish(begun.id).await
}

/// Gives the space an active version like its current one that declares
/// parameters. No built-in service type can store them; a type whose
/// definition changed, or an operator's type, can.
async fn declare_on_active(hub: &Hub, space: &Space) {
    let active = hub.active_version(space.id).await;
    let declared: ParamDecls = serde_json::from_value(serde_json::json!({
        "region": {"type": "string", "default": "north"},
    }))
    .unwrap();
    let stored = hub
        .store
        .insert_version(&Version {
            id: VersionId::new(),
            params: declared,
            ..active
        })
        .await
        .unwrap();
    let mut row = hub.reload(space.id).await;
    row.active_version_id = Some(stored.id);
    row.updated_at = hub.now();
    hub.store.update_space(&row).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_bundle_of_a_type_without_parameters_fails_until_the_cli_clears_them() {
    let hub = Hub::new().await;
    hub.deployer.add_converter(Arc::new(ToFastapi));
    let space = hub.space("sales").await;
    let text = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&text, MAIN_PY)).await;
    declare_on_active(&hub, &space).await;

    // The foreign bundle carries the active version's declarations, which
    // its type cannot take: every publish fails, and says how to cure it.
    for _ in 0..2 {
        let ended = publish(&hub, &space).await;
        let error = hub
            .assert_failed(&ended, ErrorCode::ParamsInvalid, Phase::Plan)
            .await;
        assert!(
            error.message.contains("without `[params]`"),
            "{}",
            error.message
        );
    }

    // A deployment with the CLI whose project file has no `[params]`
    // clears them, and the same publish then succeeds.
    hub.deploy(space.id, &fastapi_files(&text, MAIN_PY)).await;
    assert!(hub.active_version(space.id).await.params.is_empty());
    let ended = publish(&hub, &space).await;
    assert_eq!(
        ended.state,
        DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&ended)
    );
    assert!(hub.active_version(space.id).await.params.is_empty());
}
