//! What a node does when the space's number moved (stage 5, piece
//! 5.2c2): it builds the specification again, or keeps what it runs when
//! it lacks what the space's active version needs.

mod common;

use common::*;
use openseat_dispatch::InstanceState;
use openseat_store::model::Version;
use openseat_store::repo::EnvironmentRepo;

/// The directory of the tree the version's environment serves, named by its
/// claim (C97). The fake backend of these tests builds none: a test makes
/// it, as a real build leaves one behind.
async fn environment_dir(hub: &Hub, version: &Version) -> std::path::PathBuf {
    let id = version
        .environment_id
        .expect("the version has an environment");
    let environment = hub
        .store
        .environment(id)
        .await
        .unwrap()
        .expect("the environment's row");
    hub.layout.environment(&hub.tree(&environment).await)
}

fn unavailable_events(hub: &Hub) -> usize {
    hub.events.kinds("node.version_unavailable").len()
}

/// [5.2c2] A node that lacks what the space's active version needs keeps
/// the instances it runs, records `node.version_unavailable` once for the
/// version, and publishes the version among those it cannot start. It
/// builds the specification again when it finds that it can.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_lacks_what_the_version_needs_keeps_its_instances() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let version = hub.active_version(space.id).await;
    let ready = hub.instances(space.id, InstanceState::Ready);
    assert_eq!(ready.len(), 1, "{ready:?}");
    let dir = environment_dir(&hub, &version).await;
    // Without the directory the node cannot start the version.
    hub.deployer.converge(space.id).await;
    hub.deployer.converge(space.id).await;
    assert_eq!(unavailable_events(&hub), 1, "once for the version");
    let event = hub.events.last("node.version_unavailable").unwrap();
    assert_eq!(event.detail["version_id"], version.id.to_string());
    assert_eq!(event.detail["lacks"], "environment");
    assert_eq!(hub.deployer.unavailable_versions(), vec![version.id]);
    assert_eq!(
        hub.instances(space.id, InstanceState::Ready),
        ready,
        "the instance is kept"
    );
    assert!(hub.stops().is_empty(), "nothing was stopped");
    // With it the node can: the version leaves the list, and the
    // specification is built again. It is of the same hash, so nothing
    // restarts.
    std::fs::create_dir_all(&dir).unwrap();
    hub.deployer.converge(space.id).await;
    assert!(hub.deployer.unavailable_versions().is_empty());
    assert_eq!(unavailable_events(&hub), 1);
    assert_eq!(hub.instances(space.id, InstanceState::Ready), ready);
}

/// [C144 L3] A version a node cannot start is forgotten when its space is
/// deleted: the list a node publishes does not grow without end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_space_leaves_no_version_the_node_cannot_start() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let version = hub.active_version(space.id).await;
    let dir = environment_dir(&hub, &version).await;
    std::fs::remove_dir_all(&dir).ok();
    hub.deployer.converge(space.id).await;
    assert_eq!(hub.deployer.unavailable_versions(), vec![version.id]);
    hub.deployer.delete_space(space.id, None).await.unwrap();
    hub.deployer.converge(space.id).await;
    assert!(
        hub.deployer.unavailable_versions().is_empty(),
        "the version of a deleted space is still listed"
    );
}

/// [5.2e2, C13, §7] A version the next release wrote, whose plan, settings
/// or parameters this release cannot read, is listed, is not run and not
/// made active, and the node says `node.version_unavailable` for it once;
/// the instances it runs are kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_of_the_next_release_is_listed_and_not_run() {
    use openseat_store::repo::DeploymentRepo;
    for (column, unreadable) in [
        ("plan", r#"{"kind":"from_the_next_release"}"#),
        ("settings", r#"{"from_the_next_release":{"x":1}}"#),
        ("params", r#"{"p":7}"#),
    ] {
        let hub = Hub::new().await;
        let space = hub.space("sales").await;
        let project = project("sales", "");
        hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
            .await;
        let version = hub.active_version(space.id).await;
        assert_eq!(version.not_understood, None);
        let ready = hub.instances(space.id, InstanceState::Ready);
        assert_eq!(ready.len(), 1, "{ready:?}");
        hub.on_the_database(&format!(
            "UPDATE versions SET {column} = '{unreadable}' WHERE id = '{}'",
            version.id
        ))
        .await;
        // It lists, with the column that is not understood.
        let all = hub.store.list_versions(space.id).await.unwrap();
        let listed = all.iter().find(|v| v.id == version.id).expect(column);
        assert_eq!(listed.not_understood, Some(column), "{column}");
        // The node reports it once, keeps its instance, and builds no spec.
        hub.deployer.converge(space.id).await;
        hub.deployer.converge(space.id).await;
        assert_eq!(unavailable_events(&hub), 1, "{column}");
        let event = hub.events.last("node.version_unavailable").unwrap();
        assert_eq!(event.detail["version_id"], version.id.to_string());
        assert_eq!(event.detail["not_understood"], column);
        assert_eq!(hub.deployer.unavailable_versions(), vec![version.id]);
        assert!(hub.deployer.wanted_spec(space.id).await.unwrap().is_none());
        assert_eq!(hub.instances(space.id, InstanceState::Ready), ready);
        assert!(hub.stops().is_empty(), "{column}: nothing was stopped");
    }
}
