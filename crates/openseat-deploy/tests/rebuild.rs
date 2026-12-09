//! Rebuilding spaces (stage 4, C41): one deployment after another of each
//! space's active version, by an administrator, with the fake backend.
//! That a rebuilt space goes on following its branch (C58) is tested in
//! `follow.rs`, beside the fake Git service.

mod common;

use common::*;
use openseat_deploy::approval::Part;
use openseat_deploy::rebuild::{
    CANCELLED, NO_ACTIVE_VERSION, NO_LONGER_ADMIN, OWNER_ATTACHED_MEANWHILE, OWNER_INTEGRATION,
};
use openseat_exec::env::Platform;
use openseat_exec::fake::Behaviour;
use openseat_exec::fake::Call;
use openseat_store::model::{
    Attachment, DeploymentState, Integration, RebuildRow, RebuildSpaceRow, ServerRole, Space, User,
};
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, GroupRepo, IntegrationRepo, RebuildRepo, SpaceRepo, UserRepo,
};
use openseat_types::api::deployments::DeploymentTrigger;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::integrations::{IntegrationKind, Template};
use openseat_types::api::rebuilds::{Rebuild, RebuildRequest, RebuildSpaceState, RebuildState};
use openseat_types::error::ErrorCode;
use openseat_types::id::{IntegrationId, RebuildId, SpaceId, UserId};
use std::time::Duration;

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
/// A finished rebuild is returned once its `rebuild.finished` event is
/// written too: the event follows the store's write of its end.
async fn ended(hub: &Hub, id: RebuildId) -> Rebuild {
    let finished = || {
        hub.events
            .all()
            .iter()
            .any(|e| e.kind == "rebuild.finished" && e.detail["rebuild"] == id.to_string())
    };
    let mut waited = 0;
    for _ in 0..4000 {
        let rebuild = hub.deployer.rebuild(id).await.unwrap().unwrap();
        // A rebuild a stopped Hub ended has its event in that Hub's sink.
        if rebuild.state != RebuildState::Running
            && (rebuild.state != RebuildState::Finished || finished() || waited >= 200)
        {
            return rebuild;
        }
        if rebuild.state != RebuildState::Running {
            waited += 1;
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
    // The owner's token is withheld from every unit until the owner
    // approves the rebuilt state; then it is handed out again.
    let version = now.active_version_id.unwrap();
    let unit = openseat_deploy::approval::unit_digest(&now, version);
    assert_eq!(
        openseat_deploy::approval::owner_token_allowed(
            &approved,
            &now,
            false,
            [Some(unit.as_str())]
        ),
        Err(openseat_deploy::approval::Withheld::StateNotApproved)
    );
    let owner_approves = openseat_deploy::approval::everything(&now, hub.user, hub.now());
    hub.store
        .set_approved(owned.id, &owner_approves, hub.now())
        .await
        .unwrap();
    let approved = hub.store.space_hub(owned.id).await.unwrap().approved;
    assert_eq!(
        openseat_deploy::approval::owner_token_allowed(
            &approved,
            &now,
            false,
            [Some(unit.as_str())]
        ),
        Ok(())
    );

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
        // A move to the backend the space is on already, and one to a
        // backend this Hub does not have (moves: `moving.rs`).
        (
            RebuildRequest {
                to_backend: Some(DEFAULT.into()),
                ..named(&["a"])
            },
            ErrorCode::RequestInvalid,
        ),
        (
            RebuildRequest {
                to_backend: Some("other".into()),
                ..named(&["a"])
            },
            ErrorCode::BackendUnknown,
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

/// Waits until `done` holds, moving the clock by `step` between looks, so
/// that the pauses of a task that tries again pass.
async fn until_moving<F, Fut>(hub: &Hub, what: &str, step: Duration, mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..2000 {
        if done().await {
            return;
        }
        hub.clock.advance(step);
        hub.breathe().await;
    }
    panic!("{what} did not happen");
}

/// A rebuild started right after a cancel, while the cancelled rebuild's
/// deployment still runs, is driven once that deployment ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_started_after_a_cancel_while_the_build_runs_is_driven_after_it() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    deployed(&hub, "a").await;
    let b = deployed(&hub, "b").await;
    let next = started(&hub).await;
    next.backend.hold_prepare(true);
    let first = next
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    next.until("a's build to begin", || async {
        next.backend.prepares_begun() == 1
    })
    .await;
    next.deployer.cancel_rebuild(first.id, admin).await.unwrap();
    // Allowed: the first is no longer running.
    let second = next
        .deployer
        .start_rebuild(admin, named(&["b"]))
        .await
        .unwrap();
    next.backend.hold_prepare(false);
    next.until("a's rebuild to be recorded", || async {
        state_of(
            &next.deployer.rebuild(first.id).await.unwrap().unwrap(),
            "a",
        ) == RebuildSpaceState::Succeeded
    })
    .await;
    let second = ended(&next, second.id).await;
    assert_eq!(second.state, RebuildState::Finished);
    assert_eq!(state_of(&second, "b"), RebuildSpaceState::Succeeded);
    assert_eq!(next.active_version(b.id).await.number, 2);
    // And the next one may start.
    let third = next
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    assert_eq!(
        state_of(&ended(&next, third.id).await, "a"),
        RebuildSpaceState::Succeeded
    );
}

/// Two starts at the moment a rebuild ends: one is refused, the other is
/// driven to its end, round after round.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_starts_racing_the_end_of_a_rebuild_leave_one_driven() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    deployed(&hub, "a").await;
    let mut last = hub
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    for round in 0..6 {
        let rebuild = ended(&hub, last.id).await;
        assert_eq!(state_of(&rebuild, "a"), RebuildSpaceState::Succeeded);
        let (one, two) = tokio::join!(
            hub.deployer.start_rebuild(admin, named(&["a"])),
            hub.deployer.start_rebuild(admin, named(&["a"])),
        );
        last = match (one, two) {
            (Ok(started), Err(refused)) | (Err(refused), Ok(started)) => {
                assert_eq!(refused.code, ErrorCode::RebuildInProgress, "round {round}");
                started
            }
            other => {
                // What each start left, for the one who reads the failure.
                let mut now = Vec::new();
                for started in [&other.0, &other.1].into_iter().flatten() {
                    now.push(hub.deployer.rebuild(started.id).await);
                }
                panic!("round {round}: {other:?}; the rebuilds now: {now:?}")
            }
        };
    }
    let rebuild = ended(&hub, last.id).await;
    assert_eq!(state_of(&rebuild, "a"), RebuildSpaceState::Succeeded);
}

/// A cancel while the rebuild waits for a person's deployment of the
/// space: the space is skipped, with no deployment of the rebuild.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_while_waiting_for_a_persons_deployment_skips_the_space() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let next = started(&hub).await;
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
    next.until("the rebuild to wait for the space", || async {
        state_of(
            &next.deployer.rebuild(rebuild.id).await.unwrap().unwrap(),
            "a",
        ) == RebuildSpaceState::Deploying
    })
    .await;
    next.deployer
        .cancel_rebuild(rebuild.id, admin)
        .await
        .unwrap();
    next.backend.hold_prepare(false);
    assert_eq!(next.finish(mine.id).await.state, DeploymentState::Succeeded);
    next.until("the space to take its end", || async {
        state_of(
            &next.deployer.rebuild(rebuild.id).await.unwrap().unwrap(),
            "a",
        ) == RebuildSpaceState::Skipped
    })
    .await;
    let after = next.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
    assert_eq!(after.state, RebuildState::Cancelled);
    assert_eq!(after.spaces[0].deployment_id, None);
    assert_eq!(after.spaces[0].reason.as_deref(), Some(CANCELLED));
    // Only the person's deployment ran.
    assert_eq!(
        next.store
            .list_deployments(a.id, None, 10)
            .await
            .unwrap()
            .len(),
        2
    );
}

/// What a Hub stopped at the wrong moment leaves of rebuilds that are
/// over takes its end at the next start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_hub_gives_their_end_to_spaces_of_rebuilds_that_are_over() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    deployed(&hub, "a").await;
    let b = deployed(&hub, "b").await;
    let c = deployed(&hub, "c").await;
    let first = started(&hub).await;
    // A rebuild cancelled while `a` builds; the Hub stops before the
    // build ends.
    first.backend.hold_prepare(true);
    let cancelled = first
        .deployer
        .start_rebuild(admin, named(&["a", "b"]))
        .await
        .unwrap();
    first
        .until("a's build to begin", || async {
            first.backend.prepares_begun() == 1
        })
        .await;
    first
        .deployer
        .cancel_rebuild(cancelled.id, admin)
        .await
        .unwrap();
    // A rebuild stored as over with spaces that never took their end, as
    // a Hub of an earlier release could leave it.
    let now = hub.now();
    let left = RebuildRow {
        id: RebuildId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        requested_by: Some(admin),
        state: RebuildState::Cancelled,
        to_backend: None,
        allow_weaker: false,
        include_owner_integrations: false,
    };
    let row = |space: &Space, position, state| RebuildSpaceRow {
        rebuild_id: left.id,
        space_id: space.id,
        space_name: space.name.clone(),
        position,
        state,
        phase: None,
        deployment_id: None,
        reason: None,
        held_since: None,
        from_backend: None,
    };
    assert!(
        hub.store
            .insert_rebuild(
                &left,
                &[
                    row(&b, 0, RebuildSpaceState::Deploying),
                    row(&c, 1, RebuildSpaceState::Waiting)
                ]
            )
            .await
            .unwrap()
    );

    let second = started(&hub).await;
    second.deployer.resume_rebuild().await.unwrap();
    let cancelled = second
        .deployer
        .rebuild(cancelled.id)
        .await
        .unwrap()
        .unwrap();
    let a_row = &cancelled.spaces[0];
    assert_eq!(a_row.state, RebuildSpaceState::Failed, "{cancelled:?}");
    assert_eq!(
        second
            .deployment(a_row.deployment_id.unwrap())
            .await
            .error_code,
        Some(ErrorCode::DeployInterrupted)
    );
    assert_eq!(state_of(&cancelled, "b"), RebuildSpaceState::Skipped);
    let left = second.deployer.rebuild(left.id).await.unwrap().unwrap();
    for space in &left.spaces {
        assert_eq!(space.state, RebuildSpaceState::Skipped, "{left:?}");
        assert_eq!(space.reason.as_deref(), Some(CANCELLED));
    }
    assert_eq!(second.store.unsettled_rebuilds().await.unwrap(), Vec::new());
}

/// The store fails while a space's end is recorded: the task tries again
/// after a pause and the rebuild ends. When it keeps failing, the rebuild
/// ends with the reason, and the space's end is recorded at the next look.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_that_fails_for_a_while_does_not_leave_a_rebuild_without_a_driver() {
    let hub = Hub::new().await;
    if hub.sqlite_only("a_store_that_fails_for_a_while_does_not_leave_a_rebuild_without_a_driver") {
        return;
    }
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    deployed(&hub, "b").await;
    let busy = "CREATE TRIGGER busy BEFORE UPDATE ON rebuild_spaces
                WHEN NEW.state = 'succeeded'
                BEGIN SELECT RAISE(ABORT, 'the disk is busy'); END";
    hub.on_the_database(busy).await;
    let rebuild = hub
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    // The rebuild's deployment of `a` ends without moving the clock.
    let (store, a_id) = (&hub.store, a.id);
    let deployed_a = |count: usize| async move {
        let rows = store.list_deployments(a_id, None, 10).await.unwrap();
        rows.len() == count && rows.iter().all(|d| d.state.is_terminal())
    };
    hub.until("a's deployment to end", || deployed_a(2)).await;
    for _ in 0..50 {
        hub.breathe().await;
    }
    let now = hub.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
    assert_eq!(now.state, RebuildState::Running);
    assert_eq!(state_of(&now, "a"), RebuildSpaceState::Deploying);
    // Free again: the next try records it, and the rebuild ends.
    hub.on_the_database("DROP TRIGGER busy").await;
    until_moving(
        &hub,
        "the rebuild to end",
        Duration::from_secs(1),
        || async {
            hub.deployer
                .rebuild(rebuild.id)
                .await
                .unwrap()
                .unwrap()
                .state
                == RebuildState::Finished
        },
    )
    .await;
    let done = hub.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
    assert_eq!(state_of(&done, "a"), RebuildSpaceState::Succeeded);
    assert_eq!(hub.active_version(a.id).await.number, 2);

    // Failing for good: the rebuild ends, the space still waiting fails
    // with the reason.
    hub.on_the_database(busy).await;
    let rebuild = hub
        .deployer
        .start_rebuild(admin, named(&["a", "b"]))
        .await
        .unwrap();
    hub.until("a's deployment to end", || deployed_a(3)).await;
    until_moving(
        &hub,
        "the rebuild to end",
        Duration::from_secs(60),
        || async {
            hub.deployer
                .rebuild(rebuild.id)
                .await
                .unwrap()
                .unwrap()
                .state
                != RebuildState::Running
        },
    )
    .await;
    let gave_up = hub.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
    assert_eq!(gave_up.state, RebuildState::Finished);
    assert_eq!(state_of(&gave_up, "a"), RebuildSpaceState::Deploying);
    assert_eq!(state_of(&gave_up, "b"), RebuildSpaceState::Failed);
    let reason = gave_up.spaces[1].reason.clone().unwrap();
    assert!(
        reason.starts_with("the Hub could not go on with the rebuild"),
        "{reason}"
    );
    let event = hub.events.last("rebuild.finished").unwrap();
    assert_eq!(event.detail["rebuild"], rebuild.id.to_string());
    assert!(event.detail["error"].is_string(), "{event:?}");
    // A new rebuild is not refused.
    hub.on_the_database("DROP TRIGGER busy").await;
    until_moving(
        &hub,
        "a's end to be recorded",
        Duration::from_secs(60),
        || async {
            state_of(
                &hub.deployer.rebuild(rebuild.id).await.unwrap().unwrap(),
                "a",
            ) == RebuildSpaceState::Succeeded
        },
    )
    .await;
    assert_eq!(hub.active_version(a.id).await.number, 3);
    let again = hub
        .deployer
        .start_rebuild(admin, named(&["b"]))
        .await
        .unwrap();
    assert_eq!(
        state_of(&ended(&hub, again.id).await, "b"),
        RebuildSpaceState::Succeeded
    );
}

/// An administrator who is demoted or disabled during a rebuild deploys
/// no further space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_by_an_administrator_who_is_demoted_or_disabled_deploys_no_further_space() {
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
    let mut user = next.store.user(admin).await.unwrap().unwrap();
    user.role = ServerRole::Publisher;
    let user = next.store.update_user(&user).await.unwrap();
    next.backend.hold_prepare(false);
    let rebuild = ended(&next, rebuild.id).await;
    // The deployment under way ends as it would have.
    assert_eq!(state_of(&rebuild, "a"), RebuildSpaceState::Succeeded);
    assert_eq!(next.active_version(a.id).await.number, 2);
    assert_eq!(state_of(&rebuild, "b"), RebuildSpaceState::Skipped);
    assert_eq!(rebuild.spaces[1].reason.as_deref(), Some(NO_LONGER_ADMIN));
    assert_eq!(next.active_version(b.id).await.number, 1);
    assert_eq!(
        next.events.last("rebuild.finished").unwrap().detail["skipped"],
        1
    );

    // An administrator again, but disabled.
    let mut user = user;
    user.role = ServerRole::Admin;
    user.disabled = true;
    next.store.update_user(&user).await.unwrap();
    let rebuild = next
        .deployer
        .start_rebuild(admin, named(&["b"]))
        .await
        .unwrap();
    let rebuild = ended(&next, rebuild.id).await;
    assert_eq!(state_of(&rebuild, "b"), RebuildSpaceState::Skipped);
    assert_eq!(next.active_version(b.id).await.number, 1);
}

/// An integration attached as `owner` while a space's rebuild builds: the
/// rebuild leaves the space as it is, and the owner's approval stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_integration_attached_during_the_build_keeps_the_space_as_it_was() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let next = started(&hub).await;
    next.backend.hold_prepare(true);
    let rebuild = next
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    next.until("a's build to begin", || async {
        next.backend.prepares_begun() == 1
    })
    .await;
    let warehouse = integration(next.now());
    next.store.insert_integration(&warehouse).await.unwrap();
    next.store
        .put_attachment(&Attachment {
            space_id: a.id,
            integration_id: warehouse.id,
            attached_as: AttachedAs::Owner,
            attached_by: next.user,
            attached_at: next.now(),
        })
        .await
        .unwrap();
    next.backend.hold_prepare(false);
    let rebuild = ended(&next, rebuild.id).await;
    assert_eq!(state_of(&rebuild, "a"), RebuildSpaceState::Failed);
    assert_eq!(
        rebuild.spaces[0].reason.as_deref(),
        Some(OWNER_ATTACHED_MEANWHILE)
    );
    let now = next.reload(a.id).await;
    assert_eq!(now.active_version_id, a.active_version_id);
    let approved = next.store.space_hub(a.id).await.unwrap().approved;
    assert!(!openseat_deploy::approval::differing(&approved, &now).contains(&Part::Version));
}

/// Drives a rebuild to its end, moving the clock by a second only while
/// no deployment of its spaces runs: the pauses of the task that tries
/// again pass, and no deployment's time limit is reached.
async fn ended_moving(hub: &Hub, id: RebuildId) -> Rebuild {
    ended_moving_when(hub, id, 0).await
}

/// As [`ended_moving`], but the clock moves only while more than `idle`
/// sleeps wait: the driver's pause after a failure, not a space between
/// its mark and its end.
async fn ended_moving_when(hub: &Hub, id: RebuildId, idle: usize) -> Rebuild {
    for _ in 0..3000 {
        let rebuild = hub.deployer.rebuild(id).await.unwrap().unwrap();
        if rebuild.state != RebuildState::Running {
            return rebuild;
        }
        let mut busy = false;
        for space in &rebuild.spaces {
            let space = hub
                .store
                .space_by_name(space.space.as_str())
                .await
                .unwrap()
                .unwrap();
            let newest = hub.store.list_deployments(space.id, None, 1).await.unwrap();
            busy |= newest.iter().any(|d| !d.state.is_terminal());
        }
        if !busy && (idle == 0 || hub.clock.sleepers() > idle) {
            hub.clock.advance(Duration::from_secs(1));
        }
        hub.breathe().await;
    }
    panic!("the rebuild did not end");
}

/// Short failures of the store, each gone at the first try again, with
/// spaces rebuilt in between: they are not counted together, and the
/// rebuild goes on to its end. (Failures in a row end it: see
/// `a_store_that_fails_for_a_while_does_not_leave_a_rebuild_without_a_driver`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn separate_short_failures_of_the_store_do_not_end_a_long_rebuild() {
    let hub = Hub::new().await;
    if hub.sqlite_only("separate_short_failures_of_the_store_do_not_end_a_long_rebuild") {
        return;
    }
    let admin = admin(&hub).await;
    let names = ["a", "b", "c", "d", "e", "f"];
    for name in names {
        deployed(&hub, name).await;
    }
    // The end of each space fails once: when it is written at the moment
    // the space was marked, which the clock does not pass until the task
    // pauses.
    hub.on_the_database("CREATE TABLE marked (space_id TEXT PRIMARY KEY, at INTEGER)")
        .await;
    hub.on_the_database(
        "CREATE TRIGGER mark AFTER UPDATE ON rebuild_spaces
         WHEN NEW.state = 'deploying' AND OLD.state = 'waiting'
         BEGIN
            INSERT OR REPLACE INTO marked VALUES
                (NEW.space_id, (SELECT updated_at FROM rebuilds WHERE id = NEW.rebuild_id));
         END",
    )
    .await;
    hub.on_the_database(
        "CREATE TRIGGER once BEFORE UPDATE ON rebuild_spaces
         WHEN NEW.state = 'succeeded'
           AND (SELECT at FROM marked WHERE space_id = NEW.space_id)
               = (SELECT updated_at FROM rebuilds WHERE id = NEW.rebuild_id)
         BEGIN SELECT RAISE(ABORT, 'the disk is busy'); END",
    )
    .await;
    // The clock moves only while the driver pauses after a failure, so
    // that each space's end fails exactly once.
    let idle = hub.clock.sleepers();
    let rebuild = hub
        .deployer
        .start_rebuild(admin, named(&names))
        .await
        .unwrap();
    let rebuild = ended_moving_when(&hub, rebuild.id, idle).await;
    assert_eq!(rebuild.state, RebuildState::Finished, "{rebuild:?}");
    for name in names {
        assert_eq!(
            state_of(&rebuild, name),
            RebuildSpaceState::Succeeded,
            "{rebuild:?}"
        );
    }
    let event = hub.events.last("rebuild.finished").unwrap();
    assert!(event.detail.get("error").is_none(), "{event:?}");
    assert_eq!(event.detail["succeeded"], 6);
}

/// The write of a space's deployment and the write of its end both fail.
/// The task that tries again records the deployment's outcome, from what
/// it kept in memory; a Hub started meanwhile finds the deployment in the
/// store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_whose_writes_failed_is_recorded_with_its_outcome() {
    for restarted in [false, true] {
        let hub = Hub::new().await;
        if hub.sqlite_only("a_deployment_whose_writes_failed_is_recorded_with_its_outcome") {
            return;
        }
        let admin = admin(&hub).await;
        let a = deployed(&hub, "a").await;
        // Every write that names a deployment fails until a second has
        // passed.
        hub.on_the_database("CREATE TABLE fail_until (at INTEGER)")
            .await;
        hub.on_the_database(&format!(
            "INSERT INTO fail_until VALUES ({})",
            hub.now() + 500
        ))
        .await;
        hub.on_the_database(
            "CREATE TRIGGER busy BEFORE UPDATE ON rebuild_spaces
             WHEN NEW.deployment_id IS NOT NULL
               AND (SELECT updated_at FROM rebuilds WHERE id = NEW.rebuild_id)
                   < (SELECT at FROM fail_until)
             BEGIN SELECT RAISE(ABORT, 'the disk is busy'); END",
        )
        .await;
        let rebuild = hub
            .deployer
            .start_rebuild(admin, named(&["a"]))
            .await
            .unwrap();
        hub.until("a's deployment to end", || async {
            let rows = hub.store.list_deployments(a.id, None, 10).await.unwrap();
            rows.len() == 2 && rows.iter().all(|d| d.state.is_terminal())
        })
        .await;
        for _ in 0..50 {
            hub.breathe().await;
        }
        let deployment = hub.store.list_deployments(a.id, None, 1).await.unwrap()[0].clone();
        assert_eq!(deployment.trigger, DeploymentTrigger::Rebuild);
        assert_eq!(deployment.state, DeploymentState::Succeeded);
        let now = hub.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
        assert_eq!(state_of(&now, "a"), RebuildSpaceState::Deploying);
        assert_eq!(now.spaces[0].deployment_id, None);

        let ended = if restarted {
            // The next Hub has nothing in memory.
            hub.on_the_database("DROP TRIGGER busy").await;
            let next = started(&hub).await;
            next.deployer.resume_rebuild().await.unwrap();
            ended(&next, rebuild.id).await
        } else {
            ended_moving(&hub, rebuild.id).await
        };
        assert_eq!(ended.state, RebuildState::Finished, "{ended:?}");
        assert_eq!(
            state_of(&ended, "a"),
            RebuildSpaceState::Succeeded,
            "restarted: {restarted}, {ended:?}"
        );
        assert_eq!(ended.spaces[0].deployment_id, Some(deployment.id));
        assert_eq!(ended.spaces[0].reason, None);
        assert_eq!(hub.active_version(a.id).await.number, 2);
    }
}

/// An environment whose record names another platform while spaces still
/// run from it (only a record changed while the Hub runs leaves it so) is
/// not built again in its place under them: the deployment is refused,
/// names them and says what to do, and they go on. A Hub started since
/// does not run them, and the rebuild then goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_still_in_use_is_not_built_again_in_its_place() {
    use openseat_exec::env::{EnvRecord, RECORD_FILE};
    use openseat_store::repo::EnvironmentRepo;
    use openseat_types::api::instances::InstanceState;

    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let b = deployed(&hub, "b").await;
    let environment_id = hub.active_version(a.id).await.environment_id.unwrap();
    assert_eq!(
        hub.active_version(b.id).await.environment_id,
        Some(environment_id),
        "the two spaces share one environment"
    );
    let key = hub
        .store
        .environment(environment_id)
        .await
        .unwrap()
        .unwrap()
        .key;
    let mut before = platform();
    before.os_version = "0".into();
    let dir = hub.layout.environment(&key);
    std::fs::create_dir_all(&dir).unwrap();
    let record = EnvRecord {
        key: key.clone(),
        kind: openseat_exec::EnvKind::PythonUvLock,
        platform: before,
        interpreter: openseat_exec::Interpreter {
            version: "3.12.0".into(),
            path: "/usr/bin/python3".into(),
        },
        private_space_id: None,
        built_at: 0,
    };
    std::fs::write(dir.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(hub.deployer.platform_changed(a.id).await.unwrap());
    let serving = hub.instances(a.id, InstanceState::Ready);
    assert_eq!(serving.len(), 1);
    let builds = hub.backend.prepares_begun();

    let rebuild = hub
        .deployer
        .start_rebuild(admin, named(&["b"]))
        .await
        .unwrap();
    let rebuild = ended(&hub, rebuild.id).await;
    assert_eq!(
        state_of(&rebuild, "b"),
        RebuildSpaceState::Failed,
        "{rebuild:?}"
    );
    let deployment = hub
        .deployment(rebuild.spaces[0].deployment_id.unwrap())
        .await;
    assert_eq!(deployment.error_code, Some(ErrorCode::DeployCancelled));
    let reason = rebuild.spaces[0].reason.clone().unwrap();
    for part in ["a, b", "restart the Hub", "deploy again"] {
        assert!(reason.contains(part), "{reason}");
    }
    assert_eq!(hub.backend.prepares_begun(), builds, "nothing was built");
    assert_eq!(
        hub.instances(a.id, InstanceState::Ready),
        serving,
        "a still serves from it"
    );
    assert_eq!(hub.active_version(b.id).await.number, 1);

    // The next Hub on this host does not start them; the rebuild goes
    // through then.
    let next = Hub::on(hub.host.clone(), config());
    next.deployer.recover().await.unwrap();
    let specs = next.deployer.wanted_specs().await.unwrap();
    assert_eq!(specs.platform_changed.len(), 2, "{specs:?}");
    next.dispatcher.adopt(specs.wanted).await.unwrap();
    next.until("a's instance to stop", || async {
        next.instances(a.id, InstanceState::Ready).is_empty()
    })
    .await;
    let rebuild = next
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    let rebuild = ended(&next, rebuild.id).await;
    assert_eq!(
        state_of(&rebuild, "a"),
        RebuildSpaceState::Succeeded,
        "{rebuild:?}"
    );
    assert_eq!(next.backend.prepares_begun(), builds + 1);
}

/// A space whose deployment could not be stored with its rebuild is
/// given that rebuild's deployment, found by its time: not the one a
/// later rebuild made of the same space, and none when the rebuild made
/// none before the next one was made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_found_by_its_time_is_the_one_of_its_own_rebuild() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let before = hub.now();
    hub.clock.advance(Duration::from_secs(1));
    let first = hub
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    let first = ended(&hub, first.id).await;
    let own = first.spaces[0].deployment_id.unwrap();
    hub.clock.advance(Duration::from_secs(1));
    let second = hub
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    let second = ended(&hub, second.id).await;
    let later = second.spaces[0].deployment_id.unwrap();
    assert_ne!(own, later);

    // The first rebuild's space as both writes failing leave it, and a
    // rebuild made before both that never made its deployment.
    hub.on_the_database(&format!(
        "UPDATE rebuild_spaces SET state = 'deploying', deployment_id = NULL
         WHERE rebuild_id = '{}'",
        first.id
    ))
    .await;
    let none = RebuildRow {
        id: RebuildId::new(),
        created_at: before,
        updated_at: before,
        revision: 1,
        requested_by: Some(admin),
        state: RebuildState::Finished,
        to_backend: None,
        allow_weaker: false,
        include_owner_integrations: false,
    };
    let row = RebuildSpaceRow {
        rebuild_id: none.id,
        space_id: a.id,
        space_name: a.name.clone(),
        position: 0,
        state: RebuildSpaceState::Deploying,
        phase: None,
        deployment_id: None,
        reason: None,
        held_since: None,
        from_backend: None,
    };
    assert!(hub.store.insert_rebuild(&none, &[row]).await.unwrap());

    hub.deployer.resume_rebuild().await.unwrap();
    let settled = |id: RebuildId| {
        let hub = &hub;
        async move {
            let rebuild = hub.deployer.rebuild(id).await.unwrap().unwrap();
            (rebuild.spaces[0].state != RebuildSpaceState::Deploying).then_some(rebuild)
        }
    };
    hub.until("both to be settled", || async {
        settled(first.id).await.is_some() && settled(none.id).await.is_some()
    })
    .await;
    let first = settled(first.id).await.unwrap();
    assert_eq!(first.spaces[0].deployment_id, Some(own), "{first:?}");
    assert_eq!(first.spaces[0].state, RebuildSpaceState::Succeeded);
    let none = settled(none.id).await.unwrap();
    assert_eq!(none.spaces[0].deployment_id, None, "{none:?}");
    assert_eq!(none.spaces[0].state, RebuildSpaceState::Failed);
}

/// Two rebuilds made in the same millisecond as the first one's
/// deployment, both of whose spaces could not be stored with their
/// deployments: each is given its own, by the order of the ids.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebuilds_in_one_millisecond_are_each_given_their_own_deployment() {
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    deployed(&hub, "a").await;
    // The clock does not move: every row is made at the same time.
    let first = hub
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    let first = ended(&hub, first.id).await;
    let own = first.spaces[0].deployment_id.unwrap();
    let second = hub
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    let second = ended(&hub, second.id).await;
    let later = second.spaces[0].deployment_id.unwrap();
    assert_eq!(first.created_at, second.created_at);
    assert_eq!(
        hub.deployment(own).await.created_at,
        hub.deployment(later).await.created_at
    );

    hub.on_the_database(&format!(
        "UPDATE rebuild_spaces SET state = 'deploying', deployment_id = NULL
         WHERE rebuild_id IN ('{}', '{}')",
        first.id, second.id
    ))
    .await;
    hub.deployer.resume_rebuild().await.unwrap();
    let settled = |id: RebuildId| {
        let hub = &hub;
        async move {
            let rebuild = hub.deployer.rebuild(id).await.unwrap().unwrap();
            (rebuild.spaces[0].state != RebuildSpaceState::Deploying).then_some(rebuild)
        }
    };
    hub.until("both to be settled", || async {
        settled(first.id).await.is_some() && settled(second.id).await.is_some()
    })
    .await;
    let first = settled(first.id).await.unwrap();
    assert_eq!(first.spaces[0].deployment_id, Some(own), "{first:?}");
    assert_eq!(first.spaces[0].state, RebuildSpaceState::Succeeded);
    let second = settled(second.id).await.unwrap();
    assert_eq!(second.spaces[0].deployment_id, Some(later), "{second:?}");
    assert_eq!(second.spaces[0].state, RebuildSpaceState::Succeeded);
}

/// An environment of another platform with its record, as a Hub of the
/// host before an upgrade left it, and the next Hub, which runs none of
/// the spaces that use it.
async fn built_before_and_started(hub: &Hub, space: SpaceId) -> Hub {
    use openseat_exec::env::{EnvRecord, RECORD_FILE};
    use openseat_store::repo::EnvironmentRepo;
    use openseat_types::api::instances::InstanceState;
    let environment_id = hub.active_version(space).await.environment_id.unwrap();
    let key = hub
        .store
        .environment(environment_id)
        .await
        .unwrap()
        .unwrap()
        .key;
    let mut before = platform();
    before.os_version = "0".into();
    let record = EnvRecord {
        key: key.clone(),
        kind: openseat_exec::EnvKind::PythonUvLock,
        platform: before,
        interpreter: openseat_exec::Interpreter {
            version: "3.12.0".into(),
            path: "/usr/bin/python3".into(),
        },
        private_space_id: None,
        built_at: 0,
    };
    let dir = hub.layout.environment(&key);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();
    let next = Hub::on(hub.host.clone(), config());
    next.deployer.recover().await.unwrap();
    let specs = next.deployer.wanted_specs().await.unwrap();
    next.dispatcher.adopt(specs.wanted).await.unwrap();
    next.until("no instance", || async {
        next.instances(space, InstanceState::Ready).is_empty()
    })
    .await;
    next
}

/// C124(4): an environment built for another platform whose row names no
/// backend is still built again in its place, with the check of what uses
/// it: the check is asked of the backend that builds, not of the record,
/// so the build is not refused with `deploy.unchecked_replace`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_in_place_of_an_environment_recorded_nowhere_is_checked() {
    use openseat_store::repo::EnvironmentRepo;
    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let environment_id = hub.active_version(a.id).await.environment_id.unwrap();
    let next = built_before_and_started(&hub, a.id).await;
    next.on_the_database("UPDATE environments SET backend = NULL")
        .await;
    let row = next
        .store
        .environment(environment_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.backend, None);
    assert_eq!(next.envs.platform_changed(&row.key), Some(true));

    let rebuild = next
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    let rebuild = ended(&next, rebuild.id).await;
    assert_eq!(
        state_of(&rebuild, "a"),
        RebuildSpaceState::Succeeded,
        "{rebuild:?}"
    );
}

/// A build in place that a stop of the Hub cut off, under a key that is
/// never deployed again, is put right at the next start (C121(7)): the
/// earlier environment is back, and neither the note of the build nor
/// what it wrote is left.
#[tokio::test]
async fn a_build_in_place_cut_off_by_a_stop_is_put_right_at_the_next_start() {
    use openseat_exec::env::{EnvRecord, RECORD_FILE};
    use openseat_store::repo::EnvironmentRepo;
    let hub = Hub::new().await;
    let space = deployed(&hub, "sales").await;
    let environment_id = hub.active_version(space.id).await.environment_id.unwrap();
    let key = hub
        .store
        .environment(environment_id)
        .await
        .unwrap()
        .unwrap()
        .key;
    let mut before = platform();
    before.os_version = "0".into();
    let record = EnvRecord {
        key: key.clone(),
        kind: openseat_exec::EnvKind::PythonUvLock,
        platform: before,
        interpreter: openseat_exec::Interpreter {
            version: "3.12.0".into(),
            path: "/usr/bin/python3".into(),
        },
        private_space_id: None,
        built_at: 0,
    };
    let env = hub.layout.environment(&key);
    std::fs::create_dir_all(&env).unwrap();
    std::fs::write(env.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();
    // What the stop left: the earlier environment aside, the note of the
    // build, and a half-written tree at the key's place.
    let aside = env.with_file_name(format!(".replaced-{key}"));
    let note = env.with_file_name(format!(".building-{key}"));
    std::fs::rename(&env, &aside).unwrap();
    std::fs::create_dir_all(env.join("lib")).unwrap();
    std::fs::write(env.join("lib/half-written"), "junk").unwrap();
    std::fs::write(&note, openseat_types::id::BuildId::new().to_string()).unwrap();
    assert_eq!(hub.envs.record(&key), None);

    let next = Hub::on(hub.host.clone(), config());
    next.deployer.recover().await.unwrap();
    assert!(!note.exists(), "the note is gone");
    assert!(!aside.exists(), "nothing is left beside it");
    assert!(!env.join("lib/half-written").exists());
    assert_eq!(next.envs.record(&key).unwrap().platform.os_version, "0");
    assert_eq!(next.envs.platform_changed(&key), Some(true));
}

/// While an environment is built again in its place, an instance of a
/// space that shares it does not start on this node: its start waits.
/// The check made again under the key's lock, right before the
/// environment would be moved aside, sees it under way, and the rebuild
/// is refused rather than built under it; the instance then starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sharer_that_starts_during_a_build_in_place_waits_and_is_seen_under_the_lock() {
    use openseat_dispatch::Gate;
    use openseat_types::api::instances::InstanceState;

    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let b = deployed(&hub, "b").await;
    let b_spec = hub
        .deployer
        .wanted_specs()
        .await
        .unwrap()
        .wanted
        .into_iter()
        .find(|(space, _)| *space == b.id)
        .unwrap()
        .1;
    let next = built_before_and_started(&hub, a.id).await;
    assert!(next.instances(b.id, InstanceState::Ready).is_empty());

    let builds = next.backend.prepares_begun();
    next.backend.hold_prepare(true);
    let rebuild = next
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    next.until("the build to begin", || async {
        next.backend.prepares_begun() > builds
    })
    .await;
    // `b` is wanted again during the build: its start waits.
    let starts = |hub: &Hub| {
        hub.fake
            .calls()
            .into_iter()
            .filter(|call| matches!(call, Call::Start { .. }))
            .count()
    };
    let started = starts(&next);
    let _ = next.dispatcher.set_spec(b.id, b_spec, Gate::Deploy);
    for _ in 0..100 {
        next.breathe().await;
    }
    assert_eq!(starts(&next), started, "b started during the build");
    assert!(next.instances(b.id, InstanceState::Ready).is_empty());

    next.backend.hold_prepare(false);
    let rebuild = ended(&next, rebuild.id).await;
    assert_eq!(
        state_of(&rebuild, "a"),
        RebuildSpaceState::Failed,
        "{rebuild:?}"
    );
    let reason = rebuild.spaces[0].reason.clone().unwrap();
    assert!(reason.contains("by b:"), "{reason}");
    next.until("b to start once the build ended", || async {
        next.instances(b.id, InstanceState::Ready).len() == 1
    })
    .await;
}

/// A deployment that waited for the hold of a build in place asks again
/// whether a build is still needed (C121(7)): the build it waited for
/// made the environment this platform's, so it reuses it, and a start of
/// a sharer that waited behind it does not have it refused as "still in
/// use".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_waited_for_a_build_in_place_reuses_what_it_built() {
    use openseat_dispatch::Gate;
    use openseat_exec::env::{EnvRecord, RECORD_FILE};
    use openseat_store::repo::EnvironmentRepo;
    use openseat_types::api::instances::InstanceState;

    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let b = deployed(&hub, "b").await;
    let c = deployed(&hub, "c").await;
    let c_spec = hub
        .deployer
        .wanted_specs()
        .await
        .unwrap()
        .wanted
        .into_iter()
        .find(|(space, _)| *space == c.id)
        .unwrap()
        .1;
    let environment_id = hub.active_version(a.id).await.environment_id.unwrap();
    let key = hub
        .store
        .environment(environment_id)
        .await
        .unwrap()
        .unwrap()
        .key;
    let next = built_before_and_started(&hub, a.id).await;
    assert_eq!(next.envs.platform_changed(&key), Some(true));

    // The rebuild of `a` builds in place, and is held in its build.
    let builds = next.backend.prepares_begun();
    next.backend.hold_prepare(true);
    let rebuild = next
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    next.until("the build to begin", || async {
        next.backend.prepares_begun() > builds
    })
    .await;
    // A deployment of `b` waits for the hold, and a start of `c` behind it.
    let project = project("b", SETTINGS);
    let waiting = next.begin(b.id, &fastapi_files(&project, MAIN_PY)).await;
    next.until_state(waiting.id, DeploymentState::Restoring)
        .await;
    for _ in 0..50 {
        next.breathe().await;
    }
    let _ = next.dispatcher.set_spec(c.id, c_spec, Gate::Deploy);
    for _ in 0..50 {
        next.breathe().await;
    }

    // The build makes it this platform's, and ends.
    let record = EnvRecord {
        key: key.clone(),
        kind: openseat_exec::EnvKind::PythonUvLock,
        platform: platform(),
        interpreter: openseat_exec::Interpreter {
            version: "3.12.0".into(),
            path: "/usr/bin/python3".into(),
        },
        private_space_id: None,
        built_at: 0,
    };
    let dir = next.layout.environment(&key);
    std::fs::write(dir.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();
    next.backend.hold_prepare(false);
    let rebuild = ended(&next, rebuild.id).await;
    assert_eq!(
        state_of(&rebuild, "a"),
        RebuildSpaceState::Succeeded,
        "{rebuild:?}"
    );

    let ended = next.finish(waiting.id).await;
    assert_eq!(
        ended.state,
        DeploymentState::Succeeded,
        "{:?}",
        next.deployer.deployment_error(&ended)
    );
    next.until("c to start", || async {
        next.instances(c.id, InstanceState::Ready).len() == 1
    })
    .await;
}

/// The check that nothing uses the environment is made again under the
/// key's lock, right before it would be moved aside: a run that began to
/// use it while the build waited for its turn has the rebuild refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_that_appears_before_the_build_in_place_is_seen_again_under_the_lock() {
    use openseat_store::model::Run;
    use openseat_store::repo::RunRepo;
    use openseat_types::api::runs::{RunState, RunTrigger};

    let hub = Hub::new().await;
    let admin = admin(&hub).await;
    let a = deployed(&hub, "a").await;
    let version = hub.active_version(a.id).await;
    let next = built_before_and_started(&hub, a.id).await;

    let builds = next.backend.prepares_begun();
    next.backend.hold_prepare(true);
    let rebuild = next
        .deployer
        .start_rebuild(admin, named(&["a"]))
        .await
        .unwrap();
    next.until("the build to wait", || async {
        next.backend.prepares_begun() > builds
    })
    .await;
    let now = next.now();
    let run = Run {
        id: openseat_types::id::RunId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        space_id: a.id,
        version_id: version.id,
        version_number: version.number,
        trigger: RunTrigger::Api,
        retry_of: None,
        attempt: 1,
        requested_by: None,
        state: RunState::Running,
        not_before: None,
        exit_code: None,
        reason: None,
        message: None,
        started_at: Some(now),
        finished_at: None,
        instance_id: None,
        time_limit: None,
        node_id: String::new(),
        scheduled_for: None,
        params: None,
        params_given: false,
        variant: String::new(),
        has_deadline: false,
    };
    next.store.insert_run(&run).await.unwrap();
    next.backend.hold_prepare(false);
    let rebuild = ended(&next, rebuild.id).await;
    assert_eq!(
        state_of(&rebuild, "a"),
        RebuildSpaceState::Failed,
        "{rebuild:?}"
    );
    let reason = rebuild.spaces[0].reason.clone().unwrap();
    assert!(reason.contains("by a:"), "{reason}");
    assert!(reason.contains("openseat runs cancel"), "{reason}");
}
