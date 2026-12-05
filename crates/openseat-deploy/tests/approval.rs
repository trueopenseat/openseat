//! The backend in the owner's approval (C56): which deployments approve
//! it, a space moved to another backend, and an approval from before
//! stage 4 at the upgrade's assignment (C48, C60).

mod common;

use common::*;
use openseat_deploy::approval::{self, Part};
use openseat_store::model::{Approved, ServerRole, Space, User};
use openseat_store::repo::{BackendRepo, EnvironmentRepo, IntegrationRepo, UserRepo};
use openseat_types::config::DEFAULT_BACKEND_NAME;
use openseat_types::id::{SpaceId, UserId};

async fn approved(hub: &Hub, space: SpaceId) -> Approved {
    hub.store.space_hub(space).await.unwrap().approved
}

async fn deploy_as(hub: &Hub, space: &Space, user: UserId, version: &str) {
    let project = project(space.name.as_str(), "");
    let main = format!("{MAIN_PY}\n# {version}\n");
    let bundle = hub.upload(space.id, &fastapi_files(&project, &main)).await;
    let begun = hub
        .deployer
        .create_deployment(space.id, bundle, user, false)
        .await
        .unwrap();
    let ended = hub.finish(begun.id).await;
    assert_eq!(
        ended.state,
        openseat_store::model::DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&ended)
    );
}

async fn collaborator(hub: &Hub) -> UserId {
    let user = User {
        id: UserId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        name: "bob".into(),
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

/// The owner's first deployment approves the backend the Hub gave the
/// space; a move to another backend withdraws the approval, the owner's
/// next deployment, which runs on the new backend, does not give it back,
/// and approving does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_moved_to_another_backend_needs_the_owners_approval_again() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    let space = hub.space("sales").await;
    deploy_as(&hub, &space, hub.user, "1").await;
    let on_a = hub.reload(space.id).await;
    assert_eq!(on_a.backend.as_deref(), Some("a"));
    let first = approved(&hub, space.id).await;
    assert_eq!(first.backend.as_deref(), Some("a"));
    assert!(!approval::differing(&first, &on_a).contains(&Part::Backend));
    // The secrets were never approved here; everything else is.
    hub.store
        .set_approved(space.id, &approval::everything(&on_a, hub.user, 1), 1)
        .await
        .unwrap();
    let all = approved(&hub, space.id).await;
    assert!(approval::is_approved(&all, &on_a, on_a.active_version_id));

    // The space is moved to `b`.
    hub.store
        .set_space_backend(space.id, "a", "b")
        .await
        .unwrap();
    let on_b = hub.reload(space.id).await;
    assert_eq!(approval::differing(&all, &on_b), [Part::Backend]);
    assert!(!approval::is_approved(&all, &on_b, on_b.active_version_id));

    // The owner's routine deployment, on `b`, approves the version and
    // the settings, never the backend.
    let starts = |fake: &openseat_exec::fake::FakeBackend| {
        fake.calls()
            .iter()
            .filter(|call| matches!(call, openseat_exec::fake::Call::Start { .. }))
            .count()
    };
    assert_eq!(starts(&b.fake), 0);
    deploy_as(&hub, &space, hub.user, "2").await;
    let deployed = hub.reload(space.id).await;
    assert_eq!(
        hub.active_version(space.id).await.backend.as_deref(),
        Some("b")
    );
    assert_eq!(starts(&b.fake), 1);
    // Its environment is one of `b`'s, recorded on `b`: no key is shared
    // with what `a` built.
    let version = hub.active_version(space.id).await;
    let environment = hub
        .store
        .environment(version.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(environment.backend.as_deref(), Some("b"));
    let after = approved(&hub, space.id).await;
    assert_eq!(after.version_id, deployed.active_version_id);
    assert_eq!(after.backend.as_deref(), Some("a"));
    assert_eq!(approval::differing(&after, &deployed), [Part::Backend]);

    // `approve` approves the whole state, the backend included.
    let again = approval::everything(&deployed, hub.user, 2);
    assert_eq!(again.backend.as_deref(), Some("b"));
    hub.store.set_approved(space.id, &again, 2).await.unwrap();
    assert!(approval::differing(&approved(&hub, space.id).await, &deployed).is_empty());
}

/// A first deployment by someone else approves nothing, and the owner's
/// deployment after it approves no backend: the owner did not choose it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_deployment_by_another_user_approves_no_backend() {
    let hub = Hub::new().await;
    let bob = collaborator(&hub).await;
    let space = hub.space("sales").await;
    deploy_as(&hub, &space, bob, "1").await;
    assert_eq!(
        hub.reload(space.id).await.backend.as_deref(),
        Some(DEFAULT_BACKEND_NAME)
    );
    assert_eq!(approved(&hub, space.id).await, Approved::default());

    deploy_as(&hub, &space, hub.user, "2").await;
    let after = approved(&hub, space.id).await;
    let current = hub.reload(space.id).await;
    assert_eq!(after.version_id, current.active_version_id);
    assert_eq!(after.backend, None);
    assert!(approval::differing(&after, &current).contains(&Part::Backend));
}

/// The owner's first deployment of a new space approves the backend the
/// Hub gave it, as it approves its version and settings: on a Hub whose
/// only backend is `default`, as an installation without `[[backends]]`
/// has, only the secrets differ, as before stage 4 (C48).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_first_deployment_approves_the_backend_the_hub_gave() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    assert_eq!(space.backend, None);
    deploy_as(&hub, &space, hub.user, "1").await;
    let current = hub.reload(space.id).await;
    assert_eq!(current.backend.as_deref(), Some(DEFAULT_BACKEND_NAME));
    let after = approved(&hub, space.id).await;
    assert_eq!(after.backend.as_deref(), Some(DEFAULT_BACKEND_NAME));
    assert_eq!(approval::differing(&after, &current), [Part::Secrets]);
}

/// The owner's first deployment fails after the space's backend was
/// recorded; the owner's next one succeeds there and approves it (C54):
/// every deployment so far was the owner's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_retry_after_a_failed_first_deployment_approves_the_backend() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    hub.fake
        .push_behaviour(openseat_exec::fake::Behaviour::ExitsAtStart { code: 3 });
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, openseat_store::model::DeploymentState::Failed);
    assert_eq!(
        hub.reload(space.id).await.backend.as_deref(),
        Some(DEFAULT_BACKEND_NAME)
    );
    assert_eq!(approved(&hub, space.id).await, Approved::default());

    deploy_as(&hub, &space, hub.user, "2").await;
    let current = hub.reload(space.id).await;
    let after = approved(&hub, space.id).await;
    assert_eq!(after.backend.as_deref(), Some(DEFAULT_BACKEND_NAME));
    assert_eq!(approval::differing(&after, &current), [Part::Secrets]);
}

/// An approval given before stage 4, of a space deployed then, is still
/// valid after the upgrade's assignment, with the same digests (C48).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_from_before_the_stage_holds_after_the_assignment() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    deploy_as(&hub, &space, hub.user, "1").await;
    // Back to what stage 3d left: no backend on the space, its versions,
    // its environments or the owner's approval.
    for table in ["spaces", "versions", "environments"] {
        hub.on_the_database(&format!("UPDATE {table} SET backend = NULL"))
            .await;
    }
    hub.on_the_database("UPDATE space_hub SET approved_backend = NULL")
        .await;
    let before = hub.reload(space.id).await;
    assert_eq!(before.backend, None);
    assert_eq!(hub.active_version(space.id).await.backend, None);
    hub.store
        .set_approved(space.id, &approval::everything(&before, hub.user, 1), 1)
        .await
        .unwrap();
    let given = approved(&hub, space.id).await;
    assert_eq!(given.backend, None);
    let shown = approval::view(&given, &before, false);
    assert!(shown.approved);
    let unit = approval::unit_digest(&before, before.active_version_id.unwrap());

    assert_eq!(
        hub.store
            .assign_unassigned(DEFAULT_BACKEND_NAME, hub.now())
            .await
            .unwrap(),
        1
    );
    let after = hub.reload(space.id).await;
    assert_eq!(after.backend.as_deref(), Some(DEFAULT_BACKEND_NAME));
    let assigned = approved(&hub, space.id).await;
    assert_eq!(assigned.backend.as_deref(), Some(DEFAULT_BACKEND_NAME));
    assert!(approval::differing(&assigned, &after).is_empty());
    let shown_after = approval::view(&assigned, &after, false);
    assert!(shown_after.approved);
    assert_eq!(shown_after.current_state, shown.current_state);
    assert_eq!(shown_after.approved_state, shown.approved_state);
    assert_eq!(
        approval::unit_digest(&after, after.active_version_id.unwrap()),
        unit
    );
    assert_eq!(
        approval::owner_token_allowed(&assigned, &after, false, [Some(unit.as_str())]),
        Ok(())
    );

    // The owner approves again, as `integrations approve` stores it: the
    // approval still names `default`, it is not erased.
    hub.store
        .set_approved(space.id, &approval::everything(&after, hub.user, 2), 2)
        .await
        .unwrap();
    let again = approved(&hub, space.id).await;
    assert_eq!(again.backend.as_deref(), Some(DEFAULT_BACKEND_NAME));
    assert!(approval::differing(&again, &after).is_empty());
    assert_eq!(
        approval::owner_token_allowed(&again, &after, false, [Some(unit.as_str())]),
        Ok(())
    );
    // Nor by attaching an integration as the owner's.
    let attached = approval::everything_but_the_backend(&again, &after, hub.user, 3);
    hub.store
        .set_approved(space.id, &attached, 3)
        .await
        .unwrap();
    let attached = approved(&hub, space.id).await;
    assert_eq!(attached.backend.as_deref(), Some(DEFAULT_BACKEND_NAME));
    assert!(approval::differing(&attached, &after).is_empty());
}
