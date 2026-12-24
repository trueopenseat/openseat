//! A version whose plan is of an environment kind this release does not
//! know is listed, never run and reported once (C13, RS-36). The kinds
//! `rust_cargo` and `prebuilt_binary` are known; an uploaded program is
//! still refused, because no backend runs one yet.

mod common;

use common::*;
use openseat_dispatch::InstanceState;
use openseat_store::testing_postgres::StoreAt;

const RUST_ENVIRONMENT: &str =
    r#"{"kind":"rust_cargo","lockfile":"Cargo.lock","bin":"hello","profile":"release"}"#;
const FUTURE_ENVIRONMENT: &str = r#"{"kind":"container_image","image":"example"}"#;
const WASM_ENVIRONMENT: &str = r#"{"kind":"wasm_module","path":"dist/worker"}"#;
const BINARY_ENVIRONMENT: &str = r#"{"kind":"prebuilt_binary","path":"dist/worker"}"#;

/// Writes `environment` into the stored plan of the version, as the next
/// release would have written it.
async fn write_environment(hub: &Hub, version: &openseat_store::model::Version, kind: &str) {
    let statement = match &*hub.host.at {
        StoreAt::Sqlite(_) => format!(
            "UPDATE versions SET plan = json_set(plan, '$.environment', json('{kind}')) \
             WHERE id = '{}'",
            version.id
        ),
        StoreAt::Postgres(_) => format!(
            "UPDATE versions SET plan = jsonb_set(plan::jsonb, '{{environment}}', \
             '{kind}'::jsonb)::text WHERE id = '{}'",
            version.id
        ),
    };
    hub.on_the_database(&statement).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_with_a_plan_of_an_unknown_kind_is_listed_never_run_and_reported_once() {
    use openseat_store::repo::DeploymentRepo;
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let version = hub.active_version(space.id).await;
    let ready = hub.instances(space.id, InstanceState::Ready);
    assert_eq!(ready.len(), 1, "{ready:?}");
    // `rust_cargo` and `prebuilt_binary` are understood.
    for known in [RUST_ENVIRONMENT, BINARY_ENVIRONMENT] {
        write_environment(&hub, &version, known).await;
        let all = hub.store.list_versions(space.id).await.unwrap();
        let listed = all.iter().find(|v| v.id == version.id).unwrap();
        assert_eq!(listed.not_understood, None, "{known}");
    }
    write_environment(&hub, &version, FUTURE_ENVIRONMENT).await;
    let all = hub.store.list_versions(space.id).await.unwrap();
    let listed = all.iter().find(|v| v.id == version.id).unwrap();
    assert_eq!(listed.not_understood, Some("plan"));
    hub.deployer.converge(space.id).await;
    hub.deployer.converge(space.id).await;
    let events = hub.events.kinds("node.version_unavailable");
    assert_eq!(events.len(), 1, "once for the version");
    let event = hub.events.last("node.version_unavailable").unwrap();
    assert_eq!(event.detail["version_id"], version.id.to_string());
    assert_eq!(event.detail["not_understood"], "plan");
    assert_eq!(hub.deployer.unavailable_versions(), vec![version.id]);
    assert!(hub.deployer.wanted_spec(space.id).await.unwrap().is_none());
    assert_eq!(hub.instances(space.id, InstanceState::Ready), ready);
    assert!(hub.stops().is_empty(), "nothing was stopped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_with_a_plan_of_an_unknown_kind_is_not_run() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    let space = hub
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
    let project = "schema_version = 1\n\n[space]\nname = \"nightly\"\ntype = \"script-bash\"\n";
    hub.deploy(
        space.id,
        &[("openseat.toml", project), ("main.sh", "echo hello\n")],
    )
    .await;
    let version = hub.active_version(space.id).await;
    write_environment(&hub, &version, WASM_ENVIRONMENT).await;
    let refused = hub.deployer.request_run(space.id, Some(hub.user)).await;
    assert!(refused.is_err(), "{refused:?}");
    hub.deployer.converge(space.id).await;
    assert!(hub.deployer.wanted_spec(space.id).await.unwrap().is_none());
}

/// The planner a deployment uses refuses an uploaded program in each of the
/// ways a plan is asked for, with or without build steps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uploaded_program_is_refused_until_a_backend_runs_it() {
    use openseat_exec::backend::Environments;
    use openseat_types::error::ErrorCode;
    use openseat_types::plan::{EnvironmentPlan, PlanStep};
    let hub = Hub::new().await;
    let space = hub.space("sales").await.id;
    let bundle = tempfile::tempdir().unwrap();
    std::fs::create_dir(bundle.path().join("dist")).unwrap();
    std::fs::write(bundle.path().join("dist/worker"), "\x7fELF").unwrap();
    let plan: EnvironmentPlan = serde_json::from_str(BINARY_ENVIRONMENT).unwrap();
    let refused = |e: openseat_types::error::Error| {
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
        assert!(
            e.message
                .contains("this release does not run an uploaded program here"),
            "{e}"
        );
    };
    refused(Environments::plan(&*hub.envs, &plan, bundle.path(), space).unwrap_err());
    refused(
        hub.envs
            .plan_with_steps(&plan, bundle.path(), space, &[], "b")
            .unwrap_err(),
    );
    refused(openseat_exec::podman::kind::build::plan_refused(&plan, &[]).unwrap_err());
    // Build steps are refused with it, as with `rust_cargo`.
    let step = PlanStep {
        command: vec!["make".into()],
        env: Default::default(),
    };
    let e = hub
        .envs
        .plan_with_steps(&plan, bundle.path(), space, &[step], "b")
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError, "{e}");
    assert!(e.message.contains("prebuilt_binary()"), "{e}");
    assert_eq!(hub.starts(), 0, "nothing was started");
}
