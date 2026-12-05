//! Parameters of a job (stage 3d): the declarations a version stores, the
//! defaults each run gets as the plan states, the declarations a foreign
//! bundle carries over from the active version, and the values given for
//! one run, with the owner's token they withhold (C27).

mod common;

use common::*;
use openseat_deploy::RunRequest;
use openseat_deploy::deployment::DeployFrom;
use openseat_exec::fake::RunBehaviour;
use openseat_store::model::{
    Attachment, DeploymentState, Integration, ServerRole, Space, User, Version,
};
use openseat_store::repo::{DeploymentRepo, IntegrationRepo, RunRepo, SpaceRepo, UserRepo};
use openseat_types::api::Phase;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::integrations::{IntegrationKind, Template};
use openseat_types::api::runs::RunState;
use openseat_types::api::runs::RunTrigger;
use openseat_types::error::ErrorCode;
use openseat_types::foreign::{Conversion, ForeignConverter, Lock, ReadFile, Refusal};
use openseat_types::id::{IntegrationId, RunId, UserId, VersionId};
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

// ------------------------------------------------- values for one run

/// [`PARAMS`] and a string without choices.
fn with_note() -> String {
    format!("{PARAMS}\n[params.note]\ntype = \"string\"\ndefault = \"none\"\n")
}

async fn named_user(hub: &Hub, name: &str) -> UserId {
    let now = hub.now();
    let user = User {
        id: UserId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: name.into(),
        email: None,
        role: ServerRole::Publisher,
        password_hash: Some("x".into()),
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
        mail_off: false,
        email_verified: true,
    };
    hub.store.insert_user(&user).await.unwrap();
    user.id
}

fn values(json: serde_json::Value) -> RunRequest {
    RunRequest {
        params: json.as_object().unwrap().clone(),
        variant: None,
    }
}

async fn script_with_params(hub: &Hub, more: &str) -> Space {
    let space = job_space(hub, "nightly", "script-bash").await;
    let project = job_project(
        "nightly",
        "script-bash",
        &format!("{}\n{more}", with_note()),
    );
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    space
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_gets_the_values_given_and_the_defaults_of_the_rest() {
    let hub = Hub::new().await;
    let space = script_with_params(&hub, "").await;
    let given = values(serde_json::json!({
        "day": "2026-12-24",
        "year": "2030",
        "draft": true,
        "note": "$(touch x)",
    }));
    let run = hub
        .deployer
        .request_run_with(space.id, Some(hub.user), &given, RunTrigger::Api)
        .await
        .unwrap();
    assert!(run.params_given);
    assert_eq!(
        serde_json::Value::Object(run.params.clone().unwrap()),
        serde_json::json!({
            "region": "north", "year": 2030, "rate": 2.0, "draft": true,
            "day": "2026-12-24", "note": "$(touch x)",
        })
    );
    // The run may have started already: what was stored of the request
    // is compared, not its state.
    let stored = hub.store.run(run.id).await.unwrap().unwrap();
    assert_eq!(
        (stored.params, stored.params_given, stored.trigger),
        (run.params.clone(), run.params_given, run.trigger)
    );
    assert_eq!(ended_run(&hub, run.id).await, RunState::Succeeded);
    let spec = hub.fake.run_specs().pop().unwrap();
    assert_eq!(spec.env["OPENSEAT_PARAM_day"], "2026-12-24");
    assert_eq!(spec.env["OPENSEAT_PARAM_year"], "2030");
    assert_eq!(spec.env["OPENSEAT_PARAM_draft"], "true");
    assert_eq!(spec.env["OPENSEAT_PARAM_note"], "$(touch x)");
    assert_eq!(spec.env["OPENSEAT_PARAM_region"], "north");
    assert_eq!(spec.env["OPENSEAT_PARAM_rate"], "2");
    assert_eq!(spec.env["OPENSEAT_VARIANT"], "");
    assert_eq!(spec.command, ["/bin/bash", "./main.sh"]);
    // The owner's own values: the run keeps its state.
    assert!(spec.state.is_some());

    // The event names what was given, never a value.
    let queued = hub.events.last("run.queued").unwrap();
    let mut names: Vec<_> = queued.detail["params"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap().to_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["day", "draft", "note", "year"]);
    let events = serde_json::to_string(&hub.events.all()).unwrap();
    for value in ["2026-12-24", "2030", "touch"] {
        assert!(!events.contains(value), "{value} in {events}");
    }

    // A run without values records the defaults and is not marked.
    let plain = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    assert!(!plain.params_given);
    assert_eq!(plain.params.as_ref().unwrap()["year"], 2026);
    assert!(
        hub.events
            .last("run.queued")
            .unwrap()
            .detail
            .get("params")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn values_that_do_not_fit_are_refused_and_never_repeated() {
    let hub = Hub::new().await;
    let space = script_with_params(&hub, "").await;
    let long = "v".repeat(1025);
    let cases = [
        serde_json::json!({ "hidden_name": "x" }),
        serde_json::json!({ "year": "abc-hidden" }),
        serde_json::json!({ "region": "west-hidden" }),
        serde_json::json!({ "note": long }),
        serde_json::json!({ "note": "line\nhidden" }),
        serde_json::json!({ "day": "2026-02-30" }),
        serde_json::json!({ "year": 3000000000_i64 }),
        serde_json::json!({ "rate": "NaN" }),
    ];
    for case in cases {
        let error = hub
            .deployer
            .request_run_with(
                space.id,
                Some(hub.user),
                &values(case.clone()),
                RunTrigger::Api,
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ParamsInvalid, "{case}");
        for (_, value) in case.as_object().unwrap() {
            let text = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            if text != "x" {
                assert!(!error.message.contains(&text), "{}", error.message);
            }
        }
        assert!(!error.message.contains("hidden-") && !error.message.contains("hidden\n"));
    }
    assert!(
        hub.store
            .list_runs(space.id, None, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // A space that declares no parameters.
    let plain = job_space(&hub, "plain", "script-bash").await;
    let project = job_project("plain", "script-bash", "");
    hub.deploy(
        plain.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    let error = hub
        .deployer
        .request_run_with(
            plain.id,
            Some(hub.user),
            &values(serde_json::json!({ "day": "2026-11-28" })),
            RunTrigger::Api,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ParamsInvalid);
    // Empty values are no values.
    let run = hub
        .deployer
        .request_run_with(
            plain.id,
            Some(hub.user),
            &values(serde_json::json!({})),
            RunTrigger::Api,
        )
        .await
        .unwrap();
    assert!(!run.params_given);
    assert_eq!(run.params, None);

    // A document takes other values through a variant.
    let report = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", PARAMS);
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("report.html", "<p>one</p>")]));
    hub.deploy(
        report.id,
        &[("openseat.toml", &project), ("report.qmd", "# One\n")],
    )
    .await;
    let error = hub
        .deployer
        .request_run_with(
            report.id,
            Some(hub.user),
            &values(serde_json::json!({ "region": "south" })),
            RunTrigger::Api,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ParamsUseVariant);
    assert_eq!(error.code.http_status(), Some(409));
}

async fn attach_as_owner(hub: &Hub, space: &Space) {
    let now = hub.now();
    let integration = Integration {
        id: IntegrationId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: format!("gh-{}", space.name),
        display_name: "GitHub".into(),
        template: Template::Github,
        kind: IntegrationKind::User,
        base_url: None,
        endpoints: None,
        client_id: "client".into(),
        client_secret_key_id: "1".into(),
        client_secret_ciphertext: vec![1, 2, 3],
        scopes: vec!["repo".into()],
    };
    hub.store.insert_integration(&integration).await.unwrap();
    hub.store
        .put_attachment(&Attachment {
            space_id: space.id,
            integration_id: integration.id,
            attached_as: AttachedAs::Owner,
            attached_by: space.owner_id,
            attached_at: now,
        })
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_an_owners_integration_only_the_owner_gives_values() {
    let hub = Hub::new().await;
    let space = script_with_params(&hub, "").await;
    attach_as_owner(&hub, &space).await;
    let bob = named_user(&hub, "bob").await;
    let given = values(serde_json::json!({ "year": 2031 }));
    let error = hub
        .deployer
        .request_run_with(space.id, Some(bob), &given, RunTrigger::Api)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ParamsOwnerOnly);
    assert_eq!(error.code.http_status(), Some(403));
    assert!(!error.message.contains("2031"));
    // The owner's rule is checked first (L3 of the review of 3d.1-B): an
    // unknown name tells the collaborator nothing of the declarations.
    let unknown = values(serde_json::json!({ "nothere": 1 }));
    let error = hub
        .deployer
        .request_run_with(space.id, Some(bob), &unknown, RunTrigger::Api)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ParamsOwnerOnly);
    assert!(!error.message.contains("nothere"), "{error}");
    // Without values the collaborator may still start a run.
    let plain = hub.deployer.request_run(space.id, Some(bob)).await.unwrap();
    assert_eq!(ended_run(&hub, plain.id).await, RunState::Succeeded);
    let owners = hub
        .deployer
        .request_run_with(space.id, Some(hub.user), &given, RunTrigger::Api)
        .await
        .unwrap();
    assert!(owners.params_given);
    assert_eq!(ended_run(&hub, owners.id).await, RunState::Succeeded);
    assert!(hub.fake.run_specs().pop().unwrap().state.is_some());
}

/// L3 of the review of 3d.1-B: on a document, and on a script without
/// parameters, a collaborator's values are refused by the owner's rule
/// before anything else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_rule_is_checked_before_the_kind_of_space() {
    let hub = Hub::new().await;
    let bob = named_user(&hub, "bob").await;
    let report = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", PARAMS);
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("report.html", "<p>one</p>")]));
    hub.deploy(
        report.id,
        &[("openseat.toml", &project), ("report.qmd", "# One\n")],
    )
    .await;
    let plain = job_space(&hub, "plain", "script-bash").await;
    hub.deploy(
        plain.id,
        &[
            ("openseat.toml", &job_project("plain", "script-bash", "")),
            ("main.sh", "echo hello\n"),
        ],
    )
    .await;
    let given = values(serde_json::json!({ "region": "south" }));
    for space in [&report, &plain] {
        let space = hub.reload(space.id).await;
        attach_as_owner(&hub, &space).await;
        let error = hub
            .deployer
            .request_run_with(space.id, Some(bob), &given, RunTrigger::Api)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ParamsOwnerOnly, "{}", space.name);
    }
    // The owner learns what is wrong.
    let error = hub
        .deployer
        .request_run_with(report.id, Some(hub.user), &given, RunTrigger::Api)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ParamsUseVariant);
}

/// L4 of the review of 3d.2-A1: a request that names a variant and gives
/// values too is refused by the owner's rule first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_rule_comes_before_a_variant_with_values() {
    let hub = Hub::new().await;
    let bob = named_user(&hub, "bob").await;
    let report = job_space(&hub, "report", "quarto").await;
    let project = job_project(
        "report",
        "quarto",
        &format!("{PARAMS}\n[variants.south]\nparams = {{ region = \"south\" }}\n"),
    );
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("report.html", "<p>one</p>")]));
    hub.deploy(
        report.id,
        &[("openseat.toml", &project), ("report.qmd", "# One\n")],
    )
    .await;
    let report = hub.reload(report.id).await;
    attach_as_owner(&hub, &report).await;
    let mut request = values(serde_json::json!({ "year": 2031 }));
    request.variant = Some("south".to_owned());
    let error = hub
        .deployer
        .request_run_with(report.id, Some(bob), &request, RunTrigger::Api)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ParamsOwnerOnly);
    // The owner learns that the two do not go together.
    let error = hub
        .deployer
        .request_run_with(report.id, Some(hub.user), &request, RunTrigger::Api)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ParamsInvalid);
}

/// The spec the fake backend was asked to start for `run`.
fn spec_of(hub: &Hub, run: RunId) -> openseat_types::spec::RunSpec {
    hub.fake
        .run_specs()
        .into_iter()
        .find(|s| s.env.get("OPENSEAT_RUN").map(String::as_str) == Some(&run.to_string()))
        .unwrap_or_else(|| panic!("run {run} was not started"))
}

/// C27: values given by a collaborator, queued before any integration was
/// attached, withhold the owner's token from the run and from its retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collaborators_values_withhold_the_owners_token_and_so_do_their_retries() {
    let hub = Hub::new().await;
    let space = script_with_params(&hub, "[job]\nretries = 1\n").await;
    let bob = named_user(&hub, "bob").await;
    let given = values(serde_json::json!({ "note": "target-of-bob" }));
    hub.fake.set_run_behaviour(RunBehaviour::fails(3));
    let first = hub
        .deployer
        .request_run_with(space.id, Some(bob), &given, RunTrigger::Api)
        .await
        .unwrap();
    assert!(first.params_given);
    // The owner attaches an integration meanwhile: the request was not
    // refused, the start withholds.
    attach_as_owner(&hub, &space).await;
    assert_eq!(ended_run(&hub, first.id).await, RunState::Failed);
    let spec = spec_of(&hub, first.id);
    assert_eq!(spec.state, None);
    assert_eq!(spec.env["OPENSEAT_PARAM_note"], "target-of-bob");

    // The retry is a copy: values, version, requester and the mark.
    let runs = hub.store.list_runs(space.id, None, 10).await.unwrap();
    let retry = runs
        .iter()
        .find(|r| r.retry_of == Some(first.id))
        .expect("a retry")
        .clone();
    assert_eq!(retry.trigger, RunTrigger::Retry);
    assert_eq!(retry.params, first.params);
    assert_eq!(retry.version_id, first.version_id);
    assert_eq!(retry.requested_by, Some(bob));
    assert!(retry.params_given);
    hub.clock.advance(Duration::from_secs(31));
    assert_eq!(ended_run(&hub, retry.id).await, RunState::Failed);
    let spec = spec_of(&hub, retry.id);
    assert_eq!(spec.state, None);
    assert_eq!(spec.env["OPENSEAT_PARAM_note"], "target-of-bob");

    // A collaborator's run without values, and the owner's with values,
    // keep their state.
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    let plain = hub.deployer.request_run(space.id, Some(bob)).await.unwrap();
    assert_eq!(ended_run(&hub, plain.id).await, RunState::Succeeded);
    assert!(spec_of(&hub, plain.id).state.is_some());
    let owners = hub
        .deployer
        .request_run_with(space.id, Some(hub.user), &given, RunTrigger::Api)
        .await
        .unwrap();
    assert_eq!(ended_run(&hub, owners.id).await, RunState::Succeeded);
    assert!(spec_of(&hub, owners.id).state.is_some());
}

/// Converts an archive to a `quarto` bundle of its other files.
struct ToQuarto;

impl ForeignConverter for ToQuarto {
    fn format(&self) -> &str {
        "quarto-test"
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

/// A foreign bundle of a type that takes parameters keeps every refusal of
/// its own: only the refusal that a type takes none gets the cure of a
/// deployment without `[params]`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_bundles_other_refusals_of_parameters_pass_unchanged() {
    let hub = Hub::new().await;
    hub.deployer.add_converter(Arc::new(ToQuarto));
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", PARAMS);
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("report.html", "<p>one</p>")]));
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("report.qmd", "# One\n")],
    )
    .await;
    assert_eq!(hub.active_version(space.id).await.params.len(), 5);
    let files = [
        ("manifest.json", "{\"version\": 1}"),
        ("report.qmd", "# Two\n"),
        ("_freeze/report/execute-results/html.json", "{}"),
    ];
    let held = hub
        .deployer
        .hold_archive(space.id, "quarto-test", &archive(&files), hub.user)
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
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::ParamsInvalid, Phase::Plan)
        .await;
    assert!(error.message.contains("_freeze"), "{}", error.message);
    assert!(
        !error.message.contains("without `[params]`"),
        "{}",
        error.message
    );
}

/// A directory named as the file of values, even an empty one, is refused
/// at planning: the type sees files only, and the file could not be
/// written into the run's copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_directory_named_as_the_file_of_values_is_refused_at_planning() {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", PARAMS);
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, text) in [
        ("openseat.toml", project.as_str()),
        ("report.qmd", "# One\n"),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, text.as_bytes())
            .unwrap();
    }
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o755);
    header.set_cksum();
    builder
        .append_data(&mut header, ".openseat-params.json/", std::io::empty())
        .unwrap();
    let bytes = builder.into_inner().unwrap().finish().unwrap();
    let bundle = hub
        .deployer
        .bundles()
        .store_archive(space.id, &bytes, hub.now())
        .await
        .unwrap()
        .bundle
        .id;
    let begun = hub
        .deployer
        .create_deployment(space.id, bundle, hub.user, false)
        .await
        .unwrap();
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::ParamsInvalid, Phase::Plan)
        .await;
    assert!(
        error.message.contains(".openseat-params.json"),
        "{}",
        error.message
    );
}
