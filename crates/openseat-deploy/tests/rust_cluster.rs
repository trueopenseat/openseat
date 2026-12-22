//! A Rust deployment waits until every member of the cluster knows the
//! kind (RS-36): while a member of an earlier release is live, the plan of
//! a `rust_cargo` environment is refused with `plan.cluster_mixed`.

mod common;

use common::*;
use openseat_store::repo::{DeploymentRepo, MemberRepo};
use openseat_types::api::deployments::DeploymentLogEvent;
use openseat_types::error::ErrorCode;
use openseat_types::release::RUST_KINDS_SERIAL;

const CARGO_TOML: &str = include_str!("../../../tests/fixtures/rust-std/Cargo.toml");
const CARGO_LOCK: &str = include_str!("../../../tests/fixtures/rust-std/Cargo.lock");
const MAIN_RS: &str = include_str!("../../../tests/fixtures/rust-std/src/main.rs");
const PROJECT: &str = "schema_version = 1\n\n[space]\nname = \"native\"\ntype = \"rust\"\n";

fn rust_files() -> Vec<(&'static str, &'static str)> {
    vec![
        ("openseat.toml", PROJECT),
        ("Cargo.toml", CARGO_TOML),
        ("Cargo.lock", CARGO_LOCK),
        ("src/main.rs", MAIN_RS),
    ]
}

/// The error code a deployment of `files` ended with, and its message.
async fn refusal(hub: &Hub, space: openseat_types::id::SpaceId) -> Option<(ErrorCode, String)> {
    let begun = hub.begin(space, &rust_files()).await;
    let ended = hub.finish(begun.id).await;
    let code = ended.error_code?;
    let log = hub.deployer.logs().read(begun.id, 0);
    let message = match log.last().map(|record| &record.event) {
        Some(DeploymentLogEvent::Result(result)) => result
            .error
            .as_ref()
            .map(|e| e.message.clone())
            .unwrap_or_default(),
        _ => String::new(),
    };
    Some((code, message))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rust_deployment_is_refused_while_an_older_member_is_live() {
    let hub = Hub::new().await;
    let space = hub
        .deployer
        .ensure_space(&"native".parse().unwrap(), "rust", None, None, hub.user)
        .await
        .unwrap()
        .0;
    // A member of the release before the one that knows the kind.
    join_member_of_serial(
        &hub.store.inner,
        "old-1",
        "old",
        false,
        RUST_KINDS_SERIAL - 1,
    )
    .await;

    let starts = hub.starts();
    let (code, message) = refusal(&hub, space.id).await.expect("refused");
    assert_eq!(code, ErrorCode::PlanClusterMixed, "{message}");
    assert_eq!(code.http_status(), Some(409));
    assert!(
        message.contains("node `old` runs a release that cannot build or start Rust content"),
        "{message}"
    );
    assert!(
        message.contains("finish the upgrade of every node, then deploy again"),
        "{message}"
    );
    // Nothing was built or started.
    assert_eq!(hub.starts(), starts);
    assert!(hub.store.list_versions(space.id).await.unwrap().is_empty());

    // Another kind deploys as before.
    let python = hub.space("sales").await;
    let project = project("sales", "");
    hub.deploy(python.id, &fastapi_files(&project, MAIN_PY))
        .await;

    // The member has left: the Rust deployment goes on past the plan.
    hub.store
        .leave_member(&openseat_store::model::NodeId("old-1".to_owned()), false)
        .await
        .unwrap();
    let after = refusal(&hub, space.id).await;
    assert!(
        after
            .as_ref()
            .is_none_or(|(code, _)| *code != ErrorCode::PlanClusterMixed),
        "{after:?}"
    );
}
