//! A version whose plan is of an environment kind this release does not
//! know is listed, never run and reported once (C13, RS-36). The kinds
//! `rust_cargo`, `prebuilt_binary` and `elixir_mix` are known; a version whose
//! uploaded program no Hub checked is refused at every start.

mod common;

use common::*;
use openseat_dispatch::InstanceState;
use openseat_exec::fake::Call;
use openseat_store::model::{ChangeState, Version};
use openseat_store::repo::RunRepo;
use openseat_store::testing_postgres::StoreAt;
use openseat_types::api::runs::RunState;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::SpaceId;

const RUST_ENVIRONMENT: &str =
    r#"{"kind":"rust_cargo","lockfile":"Cargo.lock","bin":"hello","profile":"release"}"#;
const FUTURE_ENVIRONMENT: &str = r#"{"kind":"container_image","image":"example"}"#;
const WASM_ENVIRONMENT: &str = r#"{"kind":"wasm_module","path":"dist/worker"}"#;
const ELIXIR_ENVIRONMENT: &str = r#"{"kind":"elixir_mix","lockfile":"mix.lock"}"#;
const BINARY_ENVIRONMENT: &str = r#"{"kind":"prebuilt_binary","path":"dist/worker"}"#;

/// Writes `environment` into the stored plan of the version, as the next
/// release would have written it.
async fn write_environment(hub: &Hub, version: &Version, kind: &str) {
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
    // `rust_cargo`, `prebuilt_binary` and `elixir_mix` are understood.
    for known in [RUST_ENVIRONMENT, BINARY_ENVIRONMENT, ELIXIR_ENVIRONMENT] {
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
    let space = script(&hub, "").await;
    let version = hub.active_version(space).await;
    write_environment(&hub, &version, WASM_ENVIRONMENT).await;
    let refused = hub.deployer.request_run(space, Some(hub.user)).await;
    assert!(refused.is_err(), "{refused:?}");
    hub.deployer.converge(space).await;
    assert!(hub.deployer.wanted_spec(space).await.unwrap().is_none());
}

/// A deployed space `nightly` with a script and this `[job]` table.
async fn script(hub: &Hub, job: &str) -> SpaceId {
    let name = "nightly".parse().unwrap();
    let space = hub
        .deployer
        .ensure_space(&name, "script-bash", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = format!(
        "schema_version = 1\n\n[space]\nname = \"nightly\"\ntype = \"script-bash\"\n\n[job]\n{job}"
    );
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    space.id
}

/// Where a stored version says that its program was uploaded.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Says {
    Plan,
    Row,
}

/// Leaves `version` as one with an uploaded program, as a newer node, a
/// restore or a write to the database would: in its plan alone, or in the
/// `ready` row of its environment alone. Either is enough to refuse it.
async fn make_uploaded(hub: &Hub, version: &Version, says: Says) {
    match says {
        Says::Plan => write_environment(hub, version, BINARY_ENVIRONMENT).await,
        Says::Row => openseat_store::testing_roles::write_environment_kind(
            &hub.store.inner,
            version.environment_id.unwrap(),
            "prebuilt_binary",
        )
        .await
        .unwrap(),
    }
}

fn assert_uploaded_refused(e: &Error) {
    assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
    assert!(
        e.message
            .contains("this release does not run an uploaded program here"),
        "{e}"
    );
}

/// A service whose active version has an uploaded program: the node reports
/// the version, keeps what runs and starts nothing, whatever asks for the
/// spec: the poll, a restart of the Hub or a change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_with_an_uploaded_program_is_reported_and_keeps_what_runs() {
    for says in [Says::Plan, Says::Row] {
        let hub = Hub::new().await;
        let space = hub.space("sales").await.id;
        let project = project("sales", "");
        hub.deploy(space, &fastapi_files(&project, MAIN_PY)).await;
        let version = hub.active_version(space).await;
        let ready = hub.instances(space, InstanceState::Ready);
        assert_eq!(ready.len(), 1, "{ready:?}");
        let starts = hub.starts();
        make_uploaded(&hub, &version, says).await;
        hub.deployer.converge(space).await;
        hub.deployer.converge(space).await;
        let events = hub.events.kinds("node.version_unavailable");
        assert_eq!(events.len(), 1, "once for the version ({says:?})");
        let event = hub.events.last("node.version_unavailable").unwrap();
        assert_eq!(event.detail["version_id"], version.id.to_string());
        assert_eq!(event.detail["lacks"], "environment_kind");
        assert_eq!(hub.deployer.unavailable_versions(), vec![version.id]);
        // An error, and not "nothing is wanted", which removes the space.
        assert_uploaded_refused(&hub.deployer.wanted_spec(space).await.unwrap_err());
        // A Hub that starts now is given no spec for the space.
        let specs = hub.deployer.wanted_specs().await.unwrap();
        assert!(specs.wanted.is_empty(), "{says:?}");
        assert_eq!(specs.failed.len(), 1);
        assert_uploaded_refused(&specs.failed[0].1);
        hub.deployer.respec(space).await;
        hub.breathe().await;
        assert_eq!(hub.instances(space, InstanceState::Ready), ready);
        assert_eq!(hub.starts(), starts, "nothing was started ({says:?})");
        assert!(hub.stops().is_empty(), "nothing was stopped ({says:?})");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_of_a_version_with_an_uploaded_program_starts_nothing() {
    for says in [Says::Plan, Says::Row] {
        let hub = Hub::new().await;
        let space = hub.space("sales").await.id;
        let project = project("sales", "");
        hub.deploy(space, &fastapi_files(&project, MAIN_PY)).await;
        let ready = hub.instances(space, InstanceState::Ready);
        let starts = hub.starts();
        make_uploaded(&hub, &hub.active_version(space).await, says).await;
        let change = hub.deployer.restart(space, hub.user).await.unwrap();
        let ended = hub.finish_change(&change).await;
        assert_eq!(ended.state, ChangeState::Failed, "{says:?}");
        let error = hub.deployer.change_error(&ended).unwrap();
        assert_uploaded_refused(&Error::new(error.code, error.message));
        assert_eq!(hub.starts(), starts, "nothing was started ({says:?})");
        assert_eq!(hub.instances(space, InstanceState::Ready), ready);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_to_a_version_with_an_uploaded_program_is_refused() {
    for says in [Says::Plan, Says::Row] {
        let hub = Hub::new().await;
        let space = hub.space("sales").await.id;
        let project = project("sales", "");
        hub.deploy(space, &fastapi_files(&project, MAIN_PY)).await;
        let first = hub.active_version(space).await;
        hub.deploy(space, &fastapi_files(&project, "# two\n")).await;
        let second = hub.active_version(space).await;
        let starts = hub.starts();
        make_uploaded(&hub, &first, says).await;
        let refused = hub
            .deployer
            .activate_version(
                space,
                hub.user,
                1,
                false,
                openseat_deploy::Asked::by_the_hub(),
            )
            .await
            .unwrap_err();
        assert_uploaded_refused(&refused);
        assert_eq!(hub.starts(), starts, "nothing was started ({says:?})");
        assert_eq!(hub.active_version(space).await.id, second.id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_with_a_binary_plan_is_not_run() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    let space = script(&hub, "").await;
    let version = hub.active_version(space).await;
    // It has no environment: the plan alone says it.
    assert_eq!(version.environment_id, None);
    make_uploaded(&hub, &version, Says::Plan).await;
    let refused = hub.deployer.request_run(space, Some(hub.user)).await;
    assert_uploaded_refused(&refused.unwrap_err());
    assert!(
        hub.store
            .list_runs(space, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    hub.deployer.converge(space).await;
    assert!(hub.deployer.wanted_spec(space).await.unwrap().is_none());
    assert_eq!(run_starts(&hub), 0);
}

/// A run that was stored before its version was one with an uploaded
/// program, or by another node, ends without a start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_run_of_a_version_with_an_uploaded_program_is_not_started() {
    let hub = Hub::new().await;
    let space = script(&hub, "").await;
    let run = hub
        .deployer
        .request_run(space, Some(hub.user))
        .await
        .unwrap();
    make_uploaded(&hub, &hub.active_version(space).await, Says::Plan).await;
    hub.deployer.start_runner();
    let ended = hub.run_ended(run.id).await;
    assert_eq!(ended.state, RunState::Failed);
    assert_eq!(ended.reason, Some(ErrorCode::PlanToolUnavailable));
    assert_eq!(run_starts(&hub), 0, "nothing was started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_run_of_a_version_with_an_uploaded_program_is_refused_once() {
    use openseat_types::api::schedules::ScheduleState;
    let ms = |text: &str| {
        text.parse::<openseat_types::api::Timestamp>()
            .unwrap()
            .as_millis()
    };
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    hub.clock.move_wall(ms("2026-12-01T05:59:00Z") - hub.now());
    let space = script(&hub, "schedule = \"0 6 * * *\"\n").await;
    let state = |hub: &Hub| {
        let deployer = hub.deployer.clone();
        async move { deployer.schedule_of(space).await.unwrap().state }
    };
    assert_eq!(state(&hub).await, ScheduleState::Active);
    make_uploaded(&hub, &hub.active_version(space).await, Says::Plan).await;
    assert_eq!(state(&hub).await, ScheduleState::Waiting);
    hub.clock.advance(std::time::Duration::from_secs(61));
    let report = hub.deployer.tick_schedules().await.unwrap();
    assert!(report.started.is_empty(), "{report:?}");
    assert_eq!(report.refused, 1);
    let event = hub.events.last("schedule.firing_refused").unwrap();
    assert_eq!(event.reason, Some(ErrorCode::PlanToolUnavailable));
    // The firing is dealt with: the next look does not try it again.
    let report = hub.deployer.tick_schedules().await.unwrap();
    assert_eq!(report.refused, 0);
    assert!(
        hub.store
            .list_runs(space, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(run_starts(&hub), 0, "nothing was started");
}

/// How many runs the backend was asked to start.
fn run_starts(hub: &Hub) -> usize {
    hub.fake
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::StartRun { .. }))
        .count()
}

/// The planner a deployment uses refuses an uploaded program in each of the
/// ways a plan is asked for, with or without build steps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uploaded_program_is_refused_until_a_backend_runs_it() {
    use openseat_exec::backend::Environments;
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

/// The operator allows no uploaded program unless the configuration says so:
/// a deployment that names one is refused at the request, and nothing is
/// stored, built or started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_names_a_finished_program_is_refused() {
    use openseat_store::repo::DeploymentRepo;
    let hub = Hub::new().await;
    for content_type in ["rust", "script-rust"] {
        let space = hub
            .deployer
            .ensure_space(
                &format!("with-{content_type}").parse().unwrap(),
                content_type,
                None,
                None,
                hub.user,
            )
            .await
            .unwrap()
            .0
            .id;
        let project = format!(
            "schema_version = 1\n\n[space]\nname = \"with-{content_type}\"\n\
             type = \"{content_type}\"\n\n[runtime]\nbinary = \"dist/hello\"\n"
        );
        let files = [
            ("openseat.toml", project.as_str()),
            ("dist/hello", "a program"),
        ];
        let bundle = hub.upload(space, &files).await;
        let refused = hub
            .deployer
            .create_deployment(space, bundle, hub.user, false)
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::BinaryNotAllowed, "{refused}");
        let begun = hub.store.list_deployments(space, None, 10).await.unwrap();
        assert!(begun.is_empty(), "{begun:?}");
        assert!(hub.store.list_versions(space).await.unwrap().is_empty());
    }
    assert_eq!(hub.starts(), 0, "nothing was started");
}
