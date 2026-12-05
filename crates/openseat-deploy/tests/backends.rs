//! The deployer on the set of backends (stage 4): what a deployment
//! prepares is on the backend recorded for the space before it is
//! prepared (C54), and what is recorded on a backend that is not
//! configured is refused, never served by another (C53).

mod common;

use common::*;
use openseat_dispatch::InstanceState;
use openseat_exec::fake::{Behaviour, Call};
use openseat_store::model::EnvironmentState;
use openseat_store::repo::{BackendRepo, DeploymentRepo, EnvironmentRepo, SpaceRepo};
use openseat_types::api::Phase;
use openseat_types::error::ErrorCode;

/// [4.1-B] A first deployment that fails after its data directory was
/// prepared leaves `spaces.backend` set to the backend that prepared it;
/// deleting the space removes the directory there (C54).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_first_deployment_leaves_the_space_on_the_backend_that_prepared_it() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    assert_eq!(hub.store.space_backend(space.id).await.unwrap(), None);
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    hub.assert_failed(&ended, ErrorCode::InstanceExitedAtStart, Phase::Start)
        .await;
    assert!(
        hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::PrepareSpace { space: s } if *s == space.id))
    );
    // The space is on the backend that prepared its directory, and so is
    // the environment built for it.
    assert_eq!(
        hub.store.space_backend(space.id).await.unwrap().as_deref(),
        Some(DEFAULT)
    );
    let environments = hub
        .store
        .list_environments_in_state(EnvironmentState::Ready)
        .await
        .unwrap();
    assert_eq!(environments.len(), 1);
    assert_eq!(environments[0].backend.as_deref(), Some(DEFAULT));
    assert_eq!(
        hub.store
            .environment_backend(&environments[0].key)
            .await
            .unwrap()
            .as_deref(),
        Some(DEFAULT)
    );

    // Deleting the space removes its directory on that backend.
    hub.fake.clear_calls();
    hub.deployer.delete_space(space.id, None).await.unwrap();
    assert!(
        hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::RemoveSpace { space: s } if *s == space.id)),
        "{:?}",
        hub.fake.calls()
    );
}

/// A deployment records the backend on the version it stores, and the
/// version's instances start there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_is_recorded_on_the_backend_of_its_space() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let version = hub.active_version(space.id).await;
    assert_eq!(version.backend.as_deref(), Some(DEFAULT));
    assert_eq!(
        hub.store
            .version_backend(version.id)
            .await
            .unwrap()
            .as_deref(),
        Some(DEFAULT)
    );
    let wanted = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
    assert_eq!(wanted.backend, DEFAULT);
    assert_eq!(hub.instances(space.id, InstanceState::Ready).len(), 1);
}

/// A space recorded on a backend that is not configured is not deployed
/// on the default instead: the deployment fails with `backend.missing`
/// before anything is built, and its deletion refuses before anything is
/// deleted (C53).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_on_a_backend_that_is_not_configured_is_refused_and_nothing_falls_to_another() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    assert_eq!(
        hub.store
            .record_space_backend(space.id, "gone")
            .await
            .unwrap(),
        "gone"
    );
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::BackendMissing, Phase::Restore)
        .await;
    assert!(error.message.contains("`gone`"), "{}", error.message);
    assert_eq!(hub.backend.prepares_begun(), 0);
    assert_eq!(hub.starts(), 0);
    assert!(
        !hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::PrepareSpace { .. })),
        "{:?}",
        hub.fake.calls()
    );

    let refused = hub.deployer.delete_space(space.id, None).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::BackendMissing);
    assert!(hub.store.space(space.id).await.unwrap().is_some());
    assert!(
        !hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::RemoveSpace { .. }))
    );
}

/// Sets every backend recorded for spaces, versions and environments back
/// to none, as migration 0017 leaves the rows of an installation of stage
/// 3d until they are assigned (C60).
async fn as_before_backends_were_recorded(hub: &Hub) {
    for table in ["spaces", "versions", "environments"] {
        hub.on_the_database(&format!("UPDATE {table} SET backend = NULL"))
            .await;
    }
}

/// [4.1-B] F3: retention keeps the row of an environment recorded on no
/// backend, whose directory it could not remove; the deletion of a space
/// deployed before backends were recorded is refused, and nothing is
/// deleted. Once the rows are assigned, both go as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_recorded_on_no_backend_is_kept_until_it_is_assigned() {
    const DAY: i64 = 86_400_000;
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "[retention]\nversions_kept = 1\n");
    let mut versions = Vec::new();
    for n in 1..=2 {
        let lock = format!("{UV_LOCK}\n# lockfile {n}\n");
        let main = format!("# version {n}\n");
        hub.deploy(
            space.id,
            &[
                ("openseat.toml", &project),
                ("main.py", &main),
                ("uv.lock", &lock),
            ],
        )
        .await;
        versions.push(hub.active_version(space.id).await);
    }
    let old = hub
        .store
        .environment(versions[0].environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let old_dir = hub.layout.environment(&old.key);
    std::fs::create_dir_all(&old_dir).unwrap();
    as_before_backends_were_recorded(&hub).await;

    let report = hub.deployer.run_once(hub.now() + 40 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.environments, 0);
    assert!(hub.store.environment(old.id).await.unwrap().is_some());
    assert!(old_dir.is_dir());

    hub.fake.clear_calls();
    let refused = hub.deployer.delete_space(space.id, None).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::InstanceLost, "{refused:?}");
    assert!(refused.message.contains("sales"), "{}", refused.message);
    assert!(hub.store.space(space.id).await.unwrap().is_some());
    assert!(!hub.store.list_versions(space.id).await.unwrap().is_empty());
    assert!(
        !hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::RemoveSpace { .. }))
    );

    // The assignment of piece 4.1-C records the backend; then both go.
    hub.store
        .assign_unassigned(DEFAULT, hub.now())
        .await
        .unwrap();
    let report = hub.deployer.run_once(hub.now() + 40 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.environments, 1);
    assert!(hub.store.environment(old.id).await.unwrap().is_none());
    hub.deployer.delete_space(space.id, None).await.unwrap();
    assert!(
        hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::RemoveSpace { space: s } if *s == space.id))
    );
}

/// [4.1-B] A space that never got a backend because its first deployment
/// failed before anything was prepared has nothing anywhere: it is deleted
/// (C53).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_whose_first_deployment_prepared_nothing_is_deleted() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    // A bundle that is not a project of the space's type fails its plan.
    let begun = hub
        .begin(
            space.id,
            &[("openseat.toml", "not toml at all ["), ("main.py", "")],
        )
        .await;
    hub.finish(begun.id).await;
    assert_eq!(hub.store.space_backend(space.id).await.unwrap(), None);
    hub.deployer.delete_space(space.id, None).await.unwrap();
    assert!(hub.store.space(space.id).await.unwrap().is_none());
}

/// [4.1-B] F2: what a space recorded on no backend should run cannot be
/// read, and it is said so: the restarted Hub holds the space's
/// instances instead of stopping them as unknown (see the dispatcher's
/// `adopt_with`). Once assigned, the spec is read again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_spec_of_a_space_on_no_backend_is_reported_as_unreadable() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    as_before_backends_were_recorded(&hub).await;
    let specs = hub.deployer.wanted_specs().await.unwrap();
    assert!(specs.wanted.is_empty());
    assert_eq!(
        specs.failed.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
        [space.id]
    );
    assert_eq!(specs.failed[0].1.code, ErrorCode::InstanceLost);

    hub.store
        .assign_unassigned(DEFAULT, hub.now())
        .await
        .unwrap();
    let specs = hub.deployer.wanted_specs().await.unwrap();
    assert!(specs.failed.is_empty(), "{:?}", specs.failed);
    assert_eq!(specs.wanted.len(), 1);
}
