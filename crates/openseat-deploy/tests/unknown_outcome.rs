//! The callers of C41 (stage 5, piece 5.1-C2): a write that commits and
//! whose answer is lost (`Unavailable`) is found again by reading, and
//! treated as this process's own. The test store commits each armed write
//! and then answers `Unavailable`, as a database does whose answer to
//! `COMMIT` is lost.

mod common;

use common::*;
use openseat_exec::fake::RunBehaviour;
use openseat_store::model::{DeploymentState, Space};
use openseat_store::repo::{RunRepo, SpaceRepo};
use openseat_types::api::runs::RunState;
use std::time::Duration;

/// Longer than two waits of five seconds before a read again.
const WITHIN: Duration = Duration::from_secs(60);

async fn document(hub: &Hub, name: &str) -> Space {
    hub.deployer.start_runner();
    hub.deployer
        .ensure_space(&name.parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0
}

fn document_files(name: &str, text: &'static str) -> Vec<(&'static str, String)> {
    vec![
        (
            "openseat.toml",
            format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"quarto\"\n"),
        ),
        ("report.qmd", text.to_owned()),
    ]
}

async fn deploy_document(hub: &Hub, space: &Space, text: &'static str) {
    let files = document_files(space.name.as_str(), text);
    let files: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
    hub.deploy(space.id, &files).await;
}

/// A run's end and its output's publication, each committed with its
/// answer lost: the run is marked done and its waiter wakes, and its
/// output is what the space serves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_end_and_publication_answer_unavailable_is_done_and_published() {
    let hub = Hub::new().await;
    let space = document(&hub, "report").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    deploy_document(&hub, &space, "# One\n").await;

    hub.store.arm("publish_output", 1);
    hub.store.arm("end_run", 1);
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    let ended = tokio::time::timeout(WITHIN, hub.deployer.wait_run(run.id))
        .await
        .expect("the run's waiter wakes")
        .unwrap();
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(hub.store.fired("publish_output"), 1);
    assert_eq!(hub.store.fired("end_run"), 1);
    let current = hub
        .store
        .current_output(space.id, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.run_id, run.id);
    // Stored once, ended once: no second run, no retry.
    let runs = hub.store.list_runs(space.id, None, 10).await.unwrap();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(hub.events.kinds("run.succeeded").len(), 2);
}

/// A deployment whose lock and whose activation each committed with the
/// answer lost: it succeeds with its version active, and the space takes
/// the next deployment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_whose_lock_and_activation_answer_unavailable_succeeds() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");

    hub.store.arm("lock_space", 1);
    hub.store.arm("update_space", 1);
    let first = tokio::time::timeout(
        WITHIN,
        hub.deploy(space.id, &fastapi_files(&project, MAIN_PY)),
    )
    .await
    .expect("the deployment ends");
    assert_eq!(first.state, DeploymentState::Succeeded);
    assert_eq!(hub.store.fired("lock_space"), 1);
    assert_eq!(hub.store.fired("update_space"), 1);
    let version = hub.active_version(space.id).await;
    assert_eq!(Some(version.id), first.version_id);
    hub.assert_serving(space.id, &version).await;

    // The space is not left locked.
    let next = hub
        .deploy(space.id, &fastapi_files(&project, "# second version\n"))
        .await;
    assert_eq!(next.state, DeploymentState::Succeeded);
    let stored = hub.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(stored.active_version_id, next.version_id);
}

/// A document's deployment, whose version is made active with its output
/// current in one write: that write committed with its answer lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_document_whose_activation_answers_unavailable_succeeds_with_its_output() {
    let hub = Hub::new().await;
    let space = document(&hub, "report").await;
    hub.store.arm("activate_job_version_with", 1);
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    tokio::time::timeout(WITHIN, deploy_document(&hub, &space, "# One\n"))
        .await
        .expect("the deployment ends");
    assert_eq!(hub.store.fired("activate_job_version_with"), 1);
    let current = hub.store.current_output(space.id, "").await.unwrap();
    assert!(current.is_some());

    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    deploy_document(&hub, &space, "# Two\n").await;
}

/// [M-4] A document's second deployment, whose activation committed with
/// its answer lost: it is recognised by the space's active version
/// alone, and succeeds with the new output current; the space's backend
/// is set once the activation is known.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_document_deployment_whose_activation_answers_unavailable_succeeds() {
    let hub = Hub::new().await;
    let space = document(&hub, "report").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    deploy_document(&hub, &space, "# One\n").await;
    let first = hub
        .store
        .current_output(space.id, "")
        .await
        .unwrap()
        .unwrap();

    hub.store.arm("activate_job_version_with", 1);
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    let files = document_files(space.name.as_str(), "# Two\n");
    let files: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
    let second = tokio::time::timeout(WITHIN, hub.deploy(space.id, &files))
        .await
        .expect("the deployment ends");
    assert_eq!(hub.store.fired("activate_job_version_with"), 1);
    assert_eq!(second.state, DeploymentState::Succeeded, "{second:?}");
    let stored = hub.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(stored.active_version_id, second.version_id);
    let current = hub
        .store
        .current_output(space.id, "")
        .await
        .unwrap()
        .unwrap();
    assert_ne!(current.id, first.id, "the new output is current");
}
