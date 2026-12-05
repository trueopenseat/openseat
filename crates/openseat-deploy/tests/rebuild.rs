//! Rebuilding spaces (stage 4, C41): one deployment after another of each
//! space's active version, by an administrator, with the fake backend.
//! That a rebuilt space goes on following its branch (C58) is tested in
//! `follow.rs`, beside the fake Git service.

mod common;

use common::*;
use openseat_deploy::approval::Part;
use openseat_deploy::rebuild::{NO_ACTIVE_VERSION, OWNER_INTEGRATION};
use openseat_exec::env::Platform;
use openseat_exec::fake::Behaviour;
use openseat_exec::fake::Call;
use openseat_store::model::{
    Attachment, DeploymentState, Integration, RebuildRow, ServerRole, Space, User,
};
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, GroupRepo, IntegrationRepo, RebuildRepo, UserRepo,
};
use openseat_types::api::deployments::DeploymentTrigger;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::integrations::{IntegrationKind, Template};
use openseat_types::api::rebuilds::{Rebuild, RebuildRequest, RebuildSpaceState, RebuildState};
use openseat_types::error::ErrorCode;
use openseat_types::id::{IntegrationId, RebuildId, SpaceId, UserId};

const SETTINGS: &str = "[launch]\nenv = { GREETING = \"hi\" }\n";

/// An administrator, who starts the rebuilds.
async fn admin(hub: &Hub) -> UserId {
    let now = hub.now();
    let user = User {
        id: UserId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: "operator".into(),
        email: None,
        role: ServerRole::Admin,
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

/// A space of the test's user, deployed once.
async fn deployed(hub: &Hub, name: &str) -> Space {
    let space = hub.space(name).await;
    let project = project(name, SETTINGS);
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    hub.reload(space.id).await
}

fn named(names: &[&str]) -> RebuildRequest {
    RebuildRequest {
        spaces: names.iter().map(|n| n.parse().unwrap()).collect(),
        ..RebuildRequest::default()
    }
}

/// Waits until the rebuild is no longer running.
async fn ended(hub: &Hub, id: RebuildId) -> Rebuild {
    for _ in 0..4000 {
        let rebuild = hub.deployer.rebuild(id).await.unwrap().unwrap();
        if rebuild.state != RebuildState::Running {
            return rebuild;
        }
        hub.breathe().await;
    }
    let rebuild = hub.deployer.rebuild(id).await.unwrap().unwrap();
    let deployments: Vec<_> = rebuild
        .spaces
        .iter()
        .filter_map(|s| s.deployment_id)
        .collect();
    let mut states = Vec::new();
    for id in deployments {
        states.push(hub.deployment(id).await.state);
    }
    panic!("the rebuild did not end: {rebuild:?}, its deployments {states:?}");
}

fn state_of(rebuild: &Rebuild, name: &str) -> RebuildSpaceState {
    rebuild
        .spaces
        .iter()
        .find(|s| s.space.as_str() == name)
        .unwrap_or_else(|| panic!("{name} is not in {rebuild:?}"))
        .state
}

/// The same host after an upgrade of its system: every environment is
/// built again. Its backend wraps the same fake with a hold of its own.
fn upgraded(host: &Host) -> Hub {
    let mut host = host.clone();
    host.backend = Scripted::new(host.fake.clone());
    let mut platform: Platform = platform();
    platform.os_version = "2".into();
    Hub::on_platform(host, config(), build_settings(), platform)
}

/// The next Hub on an upgraded host, with what a start does.
async fn started(hub: &Hub) -> Hub {
    let next = upgraded(&hub.host);
    next.deployer.recover().await.unwrap();
    let specs = next.deployer.wanted_specs().await.unwrap();
    next.dispatcher.adopt(specs.wanted).await.unwrap();
    next
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spaces_are_rebuilt_one_after_another_and_one_that_fails_is_left_as_it_was() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let b = deployed(&hub, "b").await;
    let c = deployed(&hub, "c").await;
    let before: Vec<_> = [a.id, b.id, c.id].into_iter().collect();
    // The second instance started from now on exits at once: `b`'s.
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(0));
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let first_event = hub.events.all().len();

    let started = hub
        .deployer
        .start_rebuild(admin, named(&["a", "b", "c"]))
        .await
        .unwrap();
    assert_eq!(started.state, RebuildState::Running);
    assert_eq!(started.requested_by.as_deref(), Some("operator"));
    let order: Vec<&str> = started.spaces.iter().map(|s| s.space.as_str()).collect();
    assert_eq!(order, ["a", "b", "c"]);
    let rebuild = ended(&hub, started.id).await;
    assert_eq!(rebuild.state, RebuildState::Finished);
    assert_eq!(state_of(&rebuild, "a"), RebuildSpaceState::Succeeded);
    assert_eq!(state_of(&rebuild, "b"), RebuildSpaceState::Failed);
    assert_eq!(state_of(&rebuild, "c"), RebuildSpaceState::Succeeded);
    let failed = rebuild
        .spaces
        .iter()
        .find(|s| s.space.as_str() == "b")
        .unwrap();
    assert!(failed.reason.is_some(), "{failed:?}");

    for (space, rebuilt) in [(&a, true), (&b, false), (&c, true)] {
        let now = hub.reload(space.id).await;
        let version = hub.active_version(space.id).await;
        // Settings are those the space had.
        assert_eq!(now.settings, space.settings);
        if rebuilt {
            assert_eq!(version.number, 2, "{}", space.name);
            let mine = rebuild
                .spaces
                .iter()
                .find(|s| s.space == space.name)
                .unwrap();
            let row = hub.deployment(mine.deployment_id.unwrap()).await;
            assert_eq!(row.trigger, DeploymentTrigger::Rebuild);
            assert_eq!(row.user_id, admin);
            assert!(row.keep_settings);
            assert_eq!(row.version_id, Some(version.id));
            assert_eq!(
                Some(version.bundle_id),
                hub.store
                    .version(space.active_version_id.unwrap())
                    .await
                    .unwrap()
                    .map(|v| v.bundle_id)
            );
            assert!(
                hub.log_lines(row.id)
                    .iter()
                    .any(|l| l.contains("rebuild of version 1 by operator")),
                "{:?}",
                hub.log_lines(row.id)
            );
        } else {
            assert_eq!(now.active_version_id, space.active_version_id);
        }
    }
    assert_eq!(before.len(), 3);

    // One deployment at a time: each began after the one before ended.
    let mut open: Option<String> = None;
    for event in &hub.events.all()[first_event..] {
        let Some(id) = event.detail.get("deployment").and_then(|d| d.as_str()) else {
            continue;
        };
        match event.kind.as_str() {
            "deployment.queued" => {
                assert!(open.is_none(), "two deployments at once");
                open = Some(id.to_owned());
            }
            "deployment.succeeded" | "deployment.failed" | "deployment.cancelled" => {
                assert_eq!(open.as_deref(), Some(id));
                open = None;
            }
            _ => assert_eq!(open.as_deref(), Some(id)),
        }
    }
    let started_event = hub.events.last("rebuild.started").unwrap();
    assert_eq!(started_event.actor_id, Some(admin));
    assert_eq!(started_event.detail["spaces"], 3);
    assert_eq!(started_event.detail["waiting"], 3);
    let finished = hub.events.last("rebuild.finished").unwrap();
    assert_eq!(finished.detail["rebuild"], started.id.to_string());
    assert_eq!(finished.detail["succeeded"], 2);
    assert_eq!(finished.detail["failed"], 1);
    assert_eq!(finished.detail["skipped"], 0);
}

fn integration(now: i64) -> Integration {
    Integration {
        id: IntegrationId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: "warehouse".into(),
        display_name: "Warehouse".into(),
        template: Template::Github,
        kind: IntegrationKind::User,
        base_url: None,
        endpoints: None,
        client_id: "id".into(),
        client_secret_key_id: "k".into(),
        client_secret_ciphertext: vec![1],
        scopes: vec!["read".into()],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_with_an_owner_integration_is_skipped_unless_asked_and_then_loses_the_approval() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let owned = deployed(&hub, "owned").await;
    deployed(&hub, "plain").await;
    let never = hub.space("never").await;
    let warehouse = integration(hub.now());
    hub.store.insert_integration(&warehouse).await.unwrap();
    hub.store
        .put_attachment(&Attachment {
            space_id: owned.id,
            integration_id: warehouse.id,
            attached_as: AttachedAs::Owner,
            attached_by: hub.user,
            attached_at: hub.now(),
        })
        .await
        .unwrap();
    // The owner's own deployment approved the version.
    let approved = hub.store.space_hub(owned.id).await.unwrap().approved;
    assert!(!openseat_deploy::approval::differing(&approved, &owned).contains(&Part::Version));

    let first = hub
        .deployer
        .start_rebuild(admin, named(&["plain", "owned", "never"]))
        .await
        .unwrap();
    // Those skipped come first, with their reasons.
    let order: Vec<(&str, RebuildSpaceState, Option<&str>)> = first
        .spaces
        .iter()
        .map(|s| (s.space.as_str(), s.state, s.reason.as_deref()))
        .collect();
    assert_eq!(
        order,
        [
            ("owned", RebuildSpaceState::Skipped, Some(OWNER_INTEGRATION)),
            ("never", RebuildSpaceState::Skipped, Some(NO_ACTIVE_VERSION)),
            ("plain", RebuildSpaceState::Waiting, None),
        ]
    );
    let first = ended(&hub, first.id).await;
    assert_eq!(state_of(&first, "plain"), RebuildSpaceState::Succeeded);
    assert_eq!(
        hub.reload(owned.id).await.active_version_id,
        owned.active_version_id
    );
    assert_eq!(
        hub.events.last("rebuild.finished").unwrap().detail["skipped"],
        2
    );

    // With the owner's integrations included it is rebuilt, and its owner
    // has to approve again.
    let second = hub
        .deployer
        .start_rebuild(
            admin,
            RebuildRequest {
                include_owner_integrations: true,
                ..named(&["owned"])
            },
        )
        .await
        .unwrap();
    let second = ended(&hub, second.id).await;
    assert_eq!(state_of(&second, "owned"), RebuildSpaceState::Succeeded);
    let now = hub.reload(owned.id).await;
    assert_ne!(now.active_version_id, owned.active_version_id);
    let approved = hub.store.space_hub(owned.id).await.unwrap().approved;
    assert!(openseat_deploy::approval::differing(&approved, &now).contains(&Part::Version));

    // `all` takes every space with an active version, by name.
    let all = hub
        .deployer
        .start_rebuild(
            admin,
            RebuildRequest {
                all: true,
                ..RebuildRequest::default()
            },
        )
        .await
        .unwrap();
    let names: Vec<&str> = all.spaces.iter().map(|s| s.space.as_str()).collect();
    assert_eq!(names, ["owned", "plain"]);
    ended(&hub, all.id).await;
    let _ = never;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_that_are_not_a_rebuild_are_refused() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    deployed(&hub, "a").await;
    for (request, code) in [
        (RebuildRequest::default(), ErrorCode::RequestInvalid),
        (
            RebuildRequest {
                all: true,
                ..named(&["a"])
            },
            ErrorCode::RequestInvalid,
        ),
        (
            RebuildRequest {
                to_backend: Some("other".into()),
                ..named(&["a"])
            },
            ErrorCode::RequestInvalid,
        ),
        (
            RebuildRequest {
                allow_weaker: true,
                ..named(&["a"])
            },
            ErrorCode::RequestInvalid,
        ),
        (named(&["a", "nowhere"]), ErrorCode::RequestNotFound),
    ] {
        let refused = hub
            .deployer
            .start_rebuild(admin, request.clone())
            .await
            .unwrap_err();
        assert_eq!(refused.code, code, "{request:?}");
    }
    // Nothing was stored.
    assert!(hub.store.running_rebuild().await.unwrap().is_none());
    assert!(hub.events.last("rebuild.started").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_rebuild_is_refused_and_a_cancel_lets_the_deployment_under_way_end() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let b = deployed(&hub, "b").await;
    let next = started(&hub).await;
    next.backend.hold_prepare(true);
    let rebuild = next
        .deployer
        .start_rebuild(admin, named(&["a", "b"]))
        .await
        .unwrap();
    next.until("a's build to begin", || async {
        next.backend.prepares_begun() == 1
    })
    .await;

    let refused = next
        .deployer
        .start_rebuild(admin, named(&["b"]))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::RebuildInProgress);
    assert_eq!(refused.detail.unwrap()["rebuild"], rebuild.id.to_string());
    // Two at once in the store: one is refused.
    let row = RebuildRow {
        id: RebuildId::new(),
        created_at: next.now(),
        updated_at: next.now(),
        revision: 1,
        requested_by: Some(admin),
        state: RebuildState::Running,
        to_backend: None,
        allow_weaker: false,
        include_owner_integrations: false,
    };
    assert!(!next.store.insert_rebuild(&row, &[]).await.unwrap());

    let cancelled = next
        .deployer
        .cancel_rebuild(rebuild.id, admin)
        .await
        .unwrap();
    assert_eq!(cancelled.state, RebuildState::Cancelled);
    assert_eq!(state_of(&cancelled, "a"), RebuildSpaceState::Deploying);
    assert_eq!(state_of(&cancelled, "b"), RebuildSpaceState::Skipped);
    let event = next.events.last("rebuild.cancelled").unwrap();
    assert_eq!(event.actor_id, Some(admin));
    assert_eq!(event.detail["skipped"], 1);
    assert_eq!(event.detail["deploying"], 1);

    // The deployment under way ends as it would have; none other starts.
    next.backend.hold_prepare(false);
    next.until("a's rebuild to be recorded", || async {
        state_of(
            &next.deployer.rebuild(rebuild.id).await.unwrap().unwrap(),
            "a",
        ) == RebuildSpaceState::Succeeded
    })
    .await;
    assert_eq!(next.active_version(a.id).await.number, 2);
    for _ in 0..20 {
        next.breathe().await;
    }
    assert_eq!(
        next.store
            .list_deployments(b.id, None, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(next.active_version(b.id).await.number, 1);
    assert!(next.events.last("rebuild.finished").is_none());
    // A new rebuild may begin.
    let again = next
        .deployer
        .start_rebuild(admin, named(&["b"]))
        .await
        .unwrap();
    assert_eq!(
        state_of(&ended(&next, again.id).await, "b"),
        RebuildSpaceState::Succeeded
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_stopped_during_a_rebuild_goes_on_with_the_next_space_and_deploys_none_twice() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let b = deployed(&hub, "b").await;
    let c = deployed(&hub, "c").await;
    let first = started(&hub).await;
    // The first Hub's build of `a` never ends: it stopped.
    first.backend.hold_prepare(true);
    let rebuild = first
        .deployer
        .start_rebuild(admin, named(&["a", "b", "c"]))
        .await
        .unwrap();
    first
        .until("a's build to begin", || async {
            first.backend.prepares_begun() == 1
        })
        .await;

    let second = started(&hub).await;
    second.deployer.resume_rebuild().await.unwrap();
    let ended = ended(&second, rebuild.id).await;
    assert_eq!(ended.state, RebuildState::Finished);
    let a_row = ended
        .spaces
        .iter()
        .find(|s| s.space.as_str() == "a")
        .unwrap();
    assert_eq!(a_row.state, RebuildSpaceState::Failed);
    assert_eq!(
        second
            .deployment(a_row.deployment_id.unwrap())
            .await
            .error_code,
        Some(ErrorCode::DeployInterrupted)
    );
    assert_eq!(state_of(&ended, "b"), RebuildSpaceState::Succeeded);
    assert_eq!(state_of(&ended, "c"), RebuildSpaceState::Succeeded);
    // `a` had its one deployment, cut off; the others one each.
    for (space, deployments) in [(&a, 2), (&b, 2), (&c, 2)] {
        assert_eq!(
            second
                .store
                .list_deployments(space.id, None, 10)
                .await
                .unwrap()
                .len(),
            deployments,
            "{}",
            space.name
        );
    }
    assert_eq!(
        second.reload(a.id).await.active_version_id,
        a.active_version_id
    );
    // Resuming again changes nothing.
    second.deployer.resume_rebuild().await.unwrap();
    assert!(second.store.running_rebuild().await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_with_a_deployment_under_way_is_rebuilt_after_it_from_what_it_made_active() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let next = started(&hub).await;
    // A person's deployment of a new bundle is under way.
    next.backend.hold_prepare(true);
    let project = project("a", SETTINGS);
    let mine = next
        .begin(
            a.id,
            &fastapi_files(&project, &format!("{MAIN_PY}\n# two\n")),
        )
        .await;
    next.until("the build to begin", || async {
        next.backend.prepares_begun() == 1
    })
    .await;
    let rebuild = next
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    for _ in 0..20 {
        next.breathe().await;
    }
    assert_eq!(
        next.store
            .list_deployments(a.id, None, 10)
            .await
            .unwrap()
            .len(),
        2
    );
    next.backend.hold_prepare(false);
    assert_eq!(next.finish(mine.id).await.state, DeploymentState::Succeeded);
    let ended = ended(&next, rebuild.id).await;
    assert_eq!(state_of(&ended, "a"), RebuildSpaceState::Succeeded);
    // The rebuild deployed what the person's deployment made active.
    let person = next
        .store
        .version(next.deployment(mine.id).await.version_id.unwrap());
    let person = person.await.unwrap().unwrap();
    let active = next.active_version(a.id).await;
    assert_eq!(active.number, 3);
    assert_eq!(active.bundle_id, person.bundle_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_deleted_during_a_rebuild_is_skipped_and_the_rest_goes_on() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    deployed(&hub, "a").await;
    let b = deployed(&hub, "b").await;
    let c = deployed(&hub, "c").await;
    let next = started(&hub).await;
    next.backend.hold_prepare(true);
    let rebuild = next
        .deployer
        .start_rebuild(admin, named(&["a", "b", "c"]))
        .await
        .unwrap();
    next.until("a's build to begin", || async {
        next.backend.prepares_begun() == 1
    })
    .await;
    next.deployer.delete_space(b.id, Some(admin)).await.unwrap();
    next.backend.hold_prepare(false);
    let ended = ended(&next, rebuild.id).await;
    assert_eq!(ended.state, RebuildState::Finished);
    let names: Vec<&str> = ended.spaces.iter().map(|s| s.space.as_str()).collect();
    // The deleted space keeps its row, under the name it had.
    assert_eq!(names, ["a", "b", "c"]);
    assert_eq!(state_of(&ended, "b"), RebuildSpaceState::Skipped);
    let gone = ended.spaces.iter().find(|s| s.space.as_str() == "b");
    assert_eq!(
        gone.unwrap().reason.as_deref(),
        Some(openseat_store::model::REBUILD_SPACE_DELETED)
    );
    assert_eq!(state_of(&ended, "c"), RebuildSpaceState::Succeeded);
    assert_eq!(next.active_version(c.id).await.number, 2);
    let _: SpaceId = b.id;
}

/// [4.1-C] A rebuild of all spaces skips, with the reason, a space on a
/// stopped backend and one on a backend that is no longer configured, and
/// rebuilds the others (C59, C32). A rebuild checks `publishers` against
/// the space's owner, not the administrator who asked (C29).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_skips_spaces_on_a_stopped_or_missing_backend_and_checks_the_owner() {
    let mut config = config();
    config.publishers.insert("b".into(), vec!["team".into()]);
    let (hub, b) = Hub::with_backends_a_and_b_and(config).await;
    let admin = admin(&hub).await;
    hub.group("team", &[hub.user]).await;
    let on_a = deployed(&hub, "on-a").await;
    let gone = deployed(&hub, "gone").await;
    hub.store
        .set_space_backend(gone.id, "a", "removed")
        .await
        .unwrap();
    let stopped = hub.space("stopped").await;
    let project = project("stopped", "[backend]\nname = \"b\"\n");
    hub.deploy(stopped.id, &fastapi_files(&project, MAIN_PY))
        .await;
    hub.store
        .set_backend_state(
            "b",
            openseat_exec::set::BackendState::Stopped,
            None,
            hub.now(),
        )
        .await
        .unwrap();
    b.fake.clear_calls();

    let rebuild = hub
        .deployer
        .start_rebuild(
            admin,
            RebuildRequest {
                all: true,
                ..RebuildRequest::default()
            },
        )
        .await
        .unwrap();
    let rebuild = ended(&hub, rebuild.id).await;
    let reason = |name: &str| {
        rebuild
            .spaces
            .iter()
            .find(|s| s.space.as_str() == name)
            .and_then(|s| s.reason.clone())
            .unwrap_or_default()
    };
    assert_eq!(state_of(&rebuild, "gone"), RebuildSpaceState::Skipped);
    assert!(
        reason("gone").contains("`removed`") && reason("gone").contains("[[backends]]"),
        "{}",
        reason("gone")
    );
    assert_eq!(state_of(&rebuild, "stopped"), RebuildSpaceState::Skipped);
    assert!(
        reason("stopped").contains("`b` is stopped")
            && reason("stopped").contains("admin backends open b"),
        "{}",
        reason("stopped")
    );
    assert_eq!(state_of(&rebuild, "on-a"), RebuildSpaceState::Succeeded);
    assert_ne!(
        hub.reload(on_a.id).await.active_version_id,
        on_a.active_version_id
    );
    assert!(
        b.fake.calls().iter().all(|c| matches!(c, Call::List)),
        "{:?}",
        b.fake.calls()
    );

    // Open again, `b` admits the space's owner only by `publishers`: once
    // the owner leaves the group, the administrator's rebuild fails.
    hub.store
        .set_backend_state("b", openseat_exec::set::BackendState::Open, None, hub.now())
        .await
        .unwrap();
    let team = hub.store.group_by_name("team").await.unwrap().unwrap();
    hub.store
        .remove_group_member(team.id, hub.user)
        .await
        .unwrap();
    let again = hub
        .deployer
        .start_rebuild(admin, named(&["stopped"]))
        .await
        .unwrap();
    let again = ended(&hub, again.id).await;
    assert_eq!(state_of(&again, "stopped"), RebuildSpaceState::Failed);
    let deployment = again.spaces[0].deployment_id.unwrap();
    let row = hub.store.deployment(deployment).await.unwrap().unwrap();
    assert_eq!(row.error_code, Some(ErrorCode::BackendNotAllowed));
}
