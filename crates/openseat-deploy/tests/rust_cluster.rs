//! A Rust deployment waits until every member of the cluster knows the
//! kind (RS-36): while a member of an earlier release is live, the plan of
//! a `rust_cargo` environment is refused with `plan.cluster_mixed`. An
//! uploaded program waits for a later release than a build does (D1), and so
//! does an Elixir project (EL-20).

mod common;

use common::*;
use openseat_store::repo::{DeploymentRepo, MemberRepo};
use openseat_types::api::Phase;
use openseat_types::api::deployments::DeploymentLogEvent;
use openseat_types::error::ErrorCode;
use openseat_types::id::SpaceId;
use openseat_types::release::{
    ELIXIR_KINDS_SERIAL, PREBUILT_KINDS_SERIAL, RUST_KINDS_SERIAL, SERIAL,
};

const CARGO_TOML: &str = include_str!("../../../tests/fixtures/rust-std/Cargo.toml");
const CARGO_LOCK: &str = include_str!("../../../tests/fixtures/rust-std/Cargo.lock");
const MAIN_RS: &str = include_str!("../../../tests/fixtures/rust-std/src/main.rs");
const PROJECT: &str = "schema_version = 1\n\n[space]\nname = \"native\"\ntype = \"rust\"\n";
const SCRIPT_PROJECT: &str =
    "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"script-rust\"\n";
const SCRIPT_MAIN: &str = include_str!("../../../tests/fixtures/script-rust/src/main.rs");
const SCRIPT_TOML: &str = include_str!("../../../tests/fixtures/script-rust/Cargo.toml");
const SCRIPT_LOCK: &str = include_str!("../../../tests/fixtures/script-rust/Cargo.lock");

fn rust_files() -> Vec<(&'static str, &'static str)> {
    vec![
        ("openseat.toml", PROJECT),
        ("Cargo.toml", CARGO_TOML),
        ("Cargo.lock", CARGO_LOCK),
        ("src/main.rs", MAIN_RS),
    ]
}

/// The error code a deployment of `files` ended with, and its message.
async fn refusal(hub: &Hub, space: SpaceId) -> Option<(ErrorCode, String)> {
    refusal_of(hub, space, &rust_files()).await
}

async fn refusal_of(
    hub: &Hub,
    space: SpaceId,
    files: &[(&str, &str)],
) -> Option<(ErrorCode, String)> {
    let begun = hub.begin(space, files).await;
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

/// The serial of the release before the one that knows Rust.
fn older_serial() -> u32 {
    RUST_KINDS_SERIAL
        .checked_sub(1)
        .expect("a release before the one that knows Rust has a serial")
}

/// Joins members, by id and name, and then gives them the serial of
/// [`older_serial`]: a database of this release may refuse the join of one so
/// far behind, and what is tested is the plan beside one that is there.
async fn join_older(hub: &Hub, members: &[(&str, &str)]) {
    for (id, name) in members {
        join_member_as(&hub.store.inner, id, name, false).await;
    }
    let serial = older_serial();
    for (id, _) in members {
        hub.on_the_database(&format!(
            "UPDATE nodes SET release_serial = {serial} WHERE id = '{id}'"
        ))
        .await;
    }
}

/// Puts the members in a state, whatever a join made of them.
async fn set_state(hub: &Hub, ids: &[&str], state: &str) {
    for id in ids {
        hub.on_the_database(&format!(
            "UPDATE nodes SET state = '{state}' WHERE id = '{id}'"
        ))
        .await;
    }
}

async fn rust_space(hub: &Hub, name: &str, content_type: &str) -> SpaceId {
    hub.deployer
        .ensure_space(&name.parse().unwrap(), content_type, None, None, hub.user)
        .await
        .unwrap()
        .0
        .id
}

#[test]
fn the_serial_that_knows_rust_is_never_after_this_release() {
    // `RUST_KINDS_SERIAL` is frozen as a number, which `openseat-types`
    // tests; this only says it never passes `SERIAL`.
    #[allow(clippy::assertions_on_constants)]
    {
        assert!(RUST_KINDS_SERIAL <= SERIAL);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rust_deployment_is_refused_while_an_older_member_is_live() {
    let hub = Hub::new().await;
    let space = rust_space(&hub, "native", "rust").await;
    // A member of the release before the one that knows the kind.
    join_older(&hub, &[("old-1", "old")]).await;

    let starts = hub.starts();
    let (code, message) = refusal(&hub, space).await.expect("refused");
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
    assert!(hub.store.list_versions(space).await.unwrap().is_empty());

    // Another kind deploys as before.
    let python = hub.space("sales").await;
    let project = project("sales", "");
    hub.deploy(python.id, &fastapi_files(&project, MAIN_PY))
        .await;

    // The member has left: the deployment goes on past the plan, to its
    // environment and its start.
    hub.store
        .leave_member(&openseat_store::model::NodeId("old-1".to_owned()), false)
        .await
        .unwrap();
    let begun = hub.begin(space, &rust_files()).await;
    let ended = hub.finish(begun.id).await;
    assert_ne!(ended.error_code, Some(ErrorCode::PlanClusterMixed));
    let log = hub.deployer.logs().read(begun.id, 0);
    assert!(
        log.iter().any(|record| matches!(
            &record.event,
            DeploymentLogEvent::Phase(phase)
                if phase.name == Phase::Restore
        )),
        "the deployment did not reach its restore phase: {log:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn several_older_members_are_named_and_a_job_is_refused_too() {
    let hub = Hub::new().await;
    let job = rust_space(&hub, "report", "script-rust").await;
    join_older(&hub, &[("old-a", "alpha"), ("old-b", "beta")]).await;
    // A member that does not beat is declared gone by the next join; the
    // test needs both to be live.
    set_state(&hub, &["old-a", "old-b"], "active").await;
    let files = [
        ("openseat.toml", SCRIPT_PROJECT),
        ("Cargo.toml", SCRIPT_TOML),
        ("Cargo.lock", SCRIPT_LOCK),
        ("src/main.rs", SCRIPT_MAIN),
    ];
    let (code, message) = refusal_of(&hub, job, &files).await.expect("refused");
    assert_eq!(code, ErrorCode::PlanClusterMixed, "{message}");
    assert!(
        message.contains("nodes `alpha`, `beta` run a release that cannot build"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_member_that_is_not_ended_counts() {
    let hub = Hub::new().await;
    let space = rust_space(&hub, "native", "rust").await;
    join_older(&hub, &[("old-d", "drained"), ("old-g", "gone")]).await;
    set_state(&hub, &["old-d", "old-g"], "active").await;
    // Draining is not ended: the node still runs what it has.
    set_state(&hub, &["old-d"], "draining").await;
    let (code, message) = refusal(&hub, space).await.expect("refused");
    assert_eq!(code, ErrorCode::PlanClusterMixed, "{message}");
    assert!(message.contains("`drained`"), "{message}");
    // A member that is gone is ended, and is not named.
    set_state(&hub, &["old-g"], "gone").await;
    let (code, message) = refusal(&hub, space).await.expect("refused");
    assert_eq!(code, ErrorCode::PlanClusterMixed, "{message}");
    assert!(
        message.contains("`drained`") && !message.contains("`gone`"),
        "{message}"
    );
    // Both ended: the plan is accepted.
    set_state(&hub, &["old-d"], "gone").await;
    let after = refusal(&hub, space).await;
    assert!(
        after
            .as_ref()
            .is_none_or(|(code, _)| *code != ErrorCode::PlanClusterMixed),
        "{after:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_to_a_rust_version_is_refused_while_an_older_member_is_live() {
    let hub = Hub::new().await;
    let space = rust_space(&hub, "native", "rust").await;
    // Two versions, made while every member knew the kind.
    for tail in ["", "\n// second version\n"] {
        let changed = format!("{MAIN_RS}{tail}");
        let files = [
            ("openseat.toml", PROJECT),
            ("Cargo.toml", CARGO_TOML),
            ("Cargo.lock", CARGO_LOCK),
            ("src/main.rs", changed.as_str()),
        ];
        let begun = hub.begin(space, &files).await;
        let ended = hub.finish(begun.id).await;
        assert_eq!(ended.error_code, None, "{ended:?}");
    }
    join_older(&hub, &[("old-1", "old")]).await;
    let error = hub
        .deployer
        .activate_version(
            space,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .expect_err("refused");
    assert_eq!(error.code, ErrorCode::PlanClusterMixed, "{}", error.message);
    assert!(error.message.contains("`old`"), "{}", error.message);
    // The member leaves: the rollback goes ahead.
    hub.store
        .leave_member(&openseat_store::model::NodeId("old-1".to_owned()), false)
        .await
        .unwrap();
    let change = hub
        .deployer
        .activate_version(
            space,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.finish_change(&change).await;
}

/// A member that builds Rust, and is of the release before uploaded
/// programs, keeps an uploaded program out and nothing else: the kinds have
/// a serial each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_that_builds_rust_and_knows_no_uploaded_program_stops_only_those() {
    let mut config = config();
    config.rust.allow_binary = true;
    let hub = Hub::with(config).await;
    hub.deployer
        .set_may_deploy_binary(openseat_deploy::allow_binaries());
    let older = PREBUILT_KINDS_SERIAL - 1;
    assert!(older >= RUST_KINDS_SERIAL, "the older member builds Rust");
    join_member_of_serial(&hub.store.inner, "old-1", "old", false, older).await;

    let built = rust_space(&hub, "native", "rust").await;
    assert_eq!(refusal(&hub, built).await, None);

    let uploaded = rust_space(&hub, "finished", "rust").await;
    let project = PROJECT.replace("native", "finished") + "\n[runtime]\nbinary = \"dist/hello\"\n";
    let files = [("openseat.toml", project.as_str()), ("dist/hello", "text")];
    let (code, message) = refusal_of(&hub, uploaded, &files).await.expect("refused");
    assert_eq!(code, ErrorCode::PlanClusterMixed, "{message}");
    assert!(
        message.contains("node `old` runs a release that does not know uploaded programs"),
        "{message}"
    );
}

/// An operator's type over the kind `elixir_mix`.
const ELIXIR_TYPE: &str = r#"
content_type(
    name = "mix-app", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "session", settings = {},
)

def detect(bundle):
    return None

def plan(ctx):
    return service_plan(
        environment = elixir_mix(),
        launch = launch(command = ["{env}/bin/openseat-release", "start"], listen = unix_socket()),
        readiness = http_get(path = "/", expect_status = [200], interval = "500ms"),
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 5),
    )
"#;

/// A member of the release before `elixir_mix` keeps an Elixir project out,
/// and a Rust one not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_member_refuses_an_elixir_deployment() {
    use openseat_content::{DefinitionSource, Limits, Registry};
    let rust = include_str!("../../openseat-content/builtin/rust.star");
    let types = Registry::load(
        &[
            DefinitionSource::new("mix-app.star", ELIXIR_TYPE),
            DefinitionSource::new("rust.star", rust),
        ],
        Limits::default(),
    )
    .unwrap();
    let hub = Hub::with_types(config(), types).await;
    let older = ELIXIR_KINDS_SERIAL - 1;
    assert!(older >= RUST_KINDS_SERIAL, "the older member builds Rust");
    join_member_of_serial(&hub.store.inner, "old-1", "old", false, older).await;

    let space = rust_space(&hub, "hello", "mix-app").await;
    let project = "schema_version = 1\n\n[space]\nname = \"hello\"\ntype = \"mix-app\"\n";
    let files = [
        ("openseat.toml", project),
        ("mix.exs", "defmodule Hello.MixProject do\nend\n"),
        ("mix.lock", "%{\n}\n"),
    ];
    let starts = hub.starts();
    let (code, message) = refusal_of(&hub, space, &files).await.expect("refused");
    assert_eq!(code, ErrorCode::PlanClusterMixed, "{message}");
    assert!(
        message.contains("node `old` runs a release that cannot build or start Elixir content"),
        "{message}"
    );
    assert_eq!(hub.starts(), starts);
    assert!(hub.store.list_versions(space).await.unwrap().is_empty());

    let built = rust_space(&hub, "native", "rust").await;
    assert_eq!(refusal(&hub, built).await, None);

    // The member has left: the environment is planned, and this Hub lists no
    // Elixir.
    hub.store
        .leave_member(&openseat_store::model::NodeId("old-1".to_owned()), false)
        .await
        .unwrap();
    let (code, message) = refusal_of(&hub, space, &files).await.expect("refused");
    assert_eq!(code, ErrorCode::RestoreInterpreterUnavailable, "{message}");
}
