//! A version whose plan is of an environment kind this release does not
//! know is listed, never run and reported once (C13, RS-36). The kind
//! `rust_cargo` is known since the Rust build exists; `prebuilt_binary` and
//! a kind that nothing has named yet are not.

mod common;

use common::*;
use openseat_dispatch::InstanceState;
use openseat_store::testing_postgres::StoreAt;

const RUST_ENVIRONMENT: &str =
    r#"{"kind":"rust_cargo","lockfile":"Cargo.lock","bin":"hello","profile":"release"}"#;
const FUTURE_ENVIRONMENT: &str = r#"{"kind":"container_image","image":"example"}"#;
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
    // `rust_cargo` is understood.
    write_environment(&hub, &version, RUST_ENVIRONMENT).await;
    let all = hub.store.list_versions(space.id).await.unwrap();
    let listed = all.iter().find(|v| v.id == version.id).unwrap();
    assert_eq!(listed.not_understood, None);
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
async fn a_job_with_a_binary_plan_is_not_run() {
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
    write_environment(&hub, &version, BINARY_ENVIRONMENT).await;
    let refused = hub.deployer.request_run(space.id, Some(hub.user)).await;
    assert!(refused.is_err(), "{refused:?}");
    hub.deployer.converge(space.id).await;
    assert!(hub.deployer.wanted_spec(space.id).await.unwrap().is_none());
}
