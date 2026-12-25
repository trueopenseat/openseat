//! The deployer on the set of backends (stage 4): what a deployment
//! prepares is on the backend recorded for the space before it is
//! prepared (C54), and what is recorded on a backend that is not
//! configured is refused, never served by another (C53).

mod common;

use common::*;
use openseat_dispatch::InstanceState;
use openseat_exec::fake::{Behaviour, Call};
use openseat_exec::set::BackendState;
use openseat_store::model::EnvironmentState;
use openseat_store::model::{Deployment, DeploymentState, Space};
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, EnvironmentRepo, GroupRepo, RemainsRepo, SpaceRepo,
};
use openseat_types::api::Phase;
use openseat_types::error::ErrorCode;
use openseat_types::id::SpaceId;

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

/// A deleted space's container-side id is held while the row of remains
/// for its data on its backend is left, and released by the store in the
/// step that ends that row because the data is gone (C125(1), C126(7),
/// C132(1)): a space made afterwards gets it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_space_s_container_uid_is_released_once_its_data_is_removed() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    hub.store
        .record_space_backend(space.id, DEFAULT)
        .await
        .unwrap();
    assert_eq!(
        hub.store
            .allocate_container_uid(space.id, 10_000, 10_001)
            .await
            .unwrap(),
        Some(10_000)
    );
    let said = hub.deployer.delete_space(space.id, None).await.unwrap();
    assert_eq!(said.waiting, 0, "{said:?}");
    assert!(
        hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::RemoveSpace { space: s } if *s == space.id))
    );
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    assert_eq!(hub.store.container_uids().await.unwrap(), Vec::new());
    let next = hub.space("orders").await;
    assert_eq!(
        hub.store
            .allocate_container_uid(next.id, 10_000, 10_001)
            .await
            .unwrap(),
        Some(10_000)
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
/// on the default instead: the deployment fails in its plan phase with
/// `backend.unknown`, naming the backend, before anything is built (C32),
/// and its deletion refuses before anything is deleted (C53).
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
        .assert_failed(&ended, ErrorCode::BackendUnknown, Phase::Plan)
        .await;
    assert!(error.message.contains("`gone`"), "{}", error.message);
    assert!(error.message.contains("[[backends]]"), "{}", error.message);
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

/// A project file with `[backend] name` when `backend` is given.
fn naming(name: &str, backend: Option<&str>) -> String {
    match backend {
        Some(backend) => project(name, &format!("[backend]\nname = \"{backend}\"\n")),
        None => project(name, ""),
    }
}

/// Whether the fake prepared the space's directory or runs an instance
/// of it.
fn touched(fake: &openseat_exec::fake::FakeBackend, space: SpaceId) -> bool {
    fake.calls()
        .iter()
        .any(|c| matches!(c, Call::PrepareSpace { space: s } if *s == space))
        || fake.specs().iter().any(|spec| spec.space_id == space)
}

async fn failed(hub: &Hub, begun: &Deployment, code: ErrorCode) -> String {
    let ended = hub.finish(begun.id).await;
    hub.assert_failed(&ended, code, Phase::Plan).await.message
}

/// [4.1-C] A new space whose project file has `[backend] name = "b"` is
/// on `b`; one without, on the default. A later deployment naming `a`
/// fails in the plan phase with `backend.mismatch`; one naming `b` passes
/// (C28).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_is_on_the_backend_its_first_project_file_names_and_stays_there() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    let named = hub.space("named").await;
    let plain = hub.space("plain").await;
    hub.deploy(
        named.id,
        &fastapi_files(&naming("named", Some("b")), MAIN_PY),
    )
    .await;
    hub.deploy(plain.id, &fastapi_files(&naming("plain", None), MAIN_PY))
        .await;
    assert_eq!(hub.reload(named.id).await.backend.as_deref(), Some("b"));
    assert_eq!(hub.reload(plain.id).await.backend.as_deref(), Some("a"));
    assert_eq!(
        hub.active_version(named.id).await.backend.as_deref(),
        Some("b")
    );
    assert!(touched(&b.fake, named.id));
    assert!(!touched(&hub.fake, named.id));
    assert!(!touched(&b.fake, plain.id));

    // A later project file naming another backend fails its plan.
    let begun = hub
        .begin(
            named.id,
            &fastapi_files(&naming("named", Some("a")), MAIN_PY),
        )
        .await;
    let message = failed(&hub, &begun, ErrorCode::BackendMismatch).await;
    assert!(
        message.contains("`b`") && message.contains("--to-backend a"),
        "{message}"
    );
    assert!(!touched(&hub.fake, named.id));
    // Naming its own backend, or none, passes.
    hub.deploy(
        named.id,
        &fastapi_files(&naming("named", Some("b")), "# again\n"),
    )
    .await;
    hub.deploy(named.id, &fastapi_files(&naming("named", None), "# more\n"))
        .await;
    assert_eq!(hub.reload(named.id).await.backend.as_deref(), Some("b"));
    assert!(!touched(&hub.fake, named.id));
    // `[backend] image` has no effect on a backend without images, and
    // says so.
    let with_image = project("named", "[backend]\nname = \"b\"\nimage = \"geo\"\n");
    let done = hub
        .deploy(named.id, &fastapi_files(&with_image, "# image\n"))
        .await;
    assert!(
        hub.log_lines(done.id)
            .iter()
            .any(|l| l.contains("image = \"geo\"") && l.contains("no images")),
        "{:?}",
        hub.log_lines(done.id)
    );
}

/// [4.1-C] A first deployment naming an unknown backend fails with
/// `backend.unknown`; a closed one, `backend.closed`; one whose
/// `publishers` excludes the user, `backend.not_allowed`. A later
/// deployment and a rollback by a user `b` no longer admits fail the same
/// way. In no case is the space deployed elsewhere (C29, C31).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_that_is_unknown_closed_or_not_allowed_refuses_and_nothing_falls_through() {
    let mut config = config();
    config.publishers.insert("b".into(), vec!["team".into()]);
    let (hub, b) = Hub::with_backends_a_and_b_and(config).await;
    let member = hub.user("bob").await;
    hub.group("team", &[member]).await;
    let untouched = |space: &Space| {
        assert!(!touched(&hub.fake, space.id), "{:?}", hub.fake.calls());
        assert!(!touched(&b.fake, space.id), "{:?}", b.fake.calls());
    };

    // Unknown: the message lists the backends there are.
    let unknown = hub.space("unknown").await;
    let begun = hub
        .begin(
            unknown.id,
            &fastapi_files(&naming("unknown", Some("gone")), MAIN_PY),
        )
        .await;
    let message = failed(&hub, &begun, ErrorCode::BackendUnknown).await;
    assert!(
        message.contains("`gone`") && message.contains("`a`, `b`"),
        "{message}"
    );
    assert_eq!(ErrorCode::BackendUnknown.http_status(), Some(400));

    // Not among `b`'s publishers: the test's user is in no group.
    let refused = hub.space("refused").await;
    let begun = hub
        .begin(
            refused.id,
            &fastapi_files(&naming("refused", Some("b")), MAIN_PY),
        )
        .await;
    let message = failed(&hub, &begun, ErrorCode::BackendNotAllowed).await;
    assert!(
        message.contains("`alice`") && message.contains("`team`"),
        "{message}"
    );

    // Closed: even for a member.
    hub.store
        .set_backend_state("b", BackendState::Closed, None, hub.now())
        .await
        .unwrap();
    let closed = hub.space("closed").await;
    let begun = hub
        .begin_as(
            closed.id,
            member,
            &fastapi_files(&naming("closed", Some("b")), MAIN_PY),
        )
        .await;
    let message = failed(&hub, &begun, ErrorCode::BackendClosed).await;
    assert!(message.contains("`b` is closed"), "{message}");
    for space in [&unknown, &refused, &closed] {
        untouched(space);
        assert_eq!(hub.store.space_backend(space.id).await.unwrap(), None);
    }

    // A member deploys twice to `b` while it is open.
    hub.store
        .set_backend_state("b", BackendState::Open, None, hub.now())
        .await
        .unwrap();
    let kept = hub.space("kept").await;
    for main in [MAIN_PY, "# two\n"] {
        let begun = hub
            .begin_as(
                kept.id,
                member,
                &fastapi_files(&naming("kept", Some("b")), main),
            )
            .await;
        let ended = hub.finish(begun.id).await;
        assert_eq!(ended.state, DeploymentState::Succeeded);
    }
    let active = hub.active_version(kept.id).await;
    // Then `b` no longer admits them.
    let team = hub.store.group_by_name("team").await.unwrap().unwrap();
    hub.store
        .remove_group_member(team.id, member)
        .await
        .unwrap();
    let begun = hub
        .begin_as(
            kept.id,
            member,
            &fastapi_files(&naming("kept", None), "# 3\n"),
        )
        .await;
    failed(&hub, &begun, ErrorCode::BackendNotAllowed).await;
    let refused = hub
        .deployer
        .activate_version(
            kept.id,
            member,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        refused.code,
        ErrorCode::BackendNotAllowed,
        "{}",
        refused.message
    );
    assert_eq!(hub.active_version(kept.id).await.id, active.id);
    assert_eq!(hub.reload(kept.id).await.backend.as_deref(), Some("b"));
    assert!(!touched(&hub.fake, kept.id));
}

/// [4.1-C] A rollback to a version built on another backend fails with
/// `backend.mismatch`, and the space keeps what it runs (C31).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_to_a_version_of_another_backend_is_refused() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    let space = hub.space("sales").await;
    hub.deploy(space.id, &fastapi_files(&naming("sales", None), MAIN_PY))
        .await;
    // As a move does.
    hub.store
        .set_space_backend(space.id, "a", "b")
        .await
        .unwrap();
    hub.deploy(space.id, &fastapi_files(&naming("sales", None), "# on b\n"))
        .await;
    let on_b = hub.active_version(space.id).await;
    assert_eq!(on_b.backend.as_deref(), Some("b"));
    let refused = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BackendMismatch);
    assert!(
        refused.message.contains("built on the backend `a`")
            && refused.message.contains("`openseat versions`"),
        "{}",
        refused.message
    );
    assert_eq!(hub.active_version(space.id).await.id, on_b.id);
    assert!(touched(&b.fake, space.id));
    // A version of its own backend is activated.
    hub.deploy(space.id, &fastapi_files(&naming("sales", None), "# 3\n"))
        .await;
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            2,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.succeeded(&change).await;
    assert_eq!(hub.active_version(space.id).await.id, on_b.id);
}

/// [4.1-C] `close` of the default backend is `backend.is_default`.
/// Closing `b` leaves its instances serving and lets a redeployment, a
/// rollback and a rebuild of a space on it succeed; it refuses a new
/// space's first deployment. Each change is a `backend.state_changed`
/// event with its actor (C59).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_backend_takes_no_new_space_and_its_spaces_go_on() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    let admin = hub.administrator("operator").await;
    let refused = hub
        .deployer
        .set_backend_state("a", BackendState::Closed, admin)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BackendIsDefault);
    assert_eq!(refused.code.http_status(), Some(409));
    assert!(
        refused.message.contains("default = true"),
        "{}",
        refused.message
    );

    let space = hub.space("sales").await;
    hub.deploy(
        space.id,
        &fastapi_files(&naming("sales", Some("b")), MAIN_PY),
    )
    .await;
    let row = hub
        .deployer
        .set_backend_state("b", BackendState::Closed, admin)
        .await
        .unwrap();
    assert_eq!(row.state, BackendState::Closed);
    let event = hub.events.last("backend.state_changed").unwrap();
    assert_eq!(event.actor_id, Some(admin));
    assert_eq!(event.detail["backend"], "b");
    assert_eq!(event.detail["from"], "open");
    assert_eq!(event.detail["to"], "closed");
    // Its instance serves on.
    assert_eq!(hub.instances(space.id, InstanceState::Ready).len(), 1);
    // A redeployment, a rollback and a rebuild succeed.
    hub.deploy(
        space.id,
        &fastapi_files(&naming("sales", Some("b")), "# 2\n"),
    )
    .await;
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.succeeded(&change).await;
    let rebuild = hub
        .deployer
        .start_rebuild(
            admin,
            openseat_types::api::rebuilds::RebuildRequest {
                spaces: vec!["sales".parse().unwrap()],
                ..Default::default()
            },
            &|_| true,
            &|_| true,
            &|_| true,
        )
        .await
        .unwrap();
    hub.until("the rebuild to end", || async {
        hub.deployer
            .rebuild(rebuild.id)
            .await
            .unwrap()
            .unwrap()
            .state
            != openseat_types::api::rebuilds::RebuildState::Running
    })
    .await;
    let rebuilt = hub.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
    assert_eq!(
        rebuilt.spaces[0].state,
        openseat_types::api::rebuilds::RebuildSpaceState::Succeeded,
        "{rebuilt:?}"
    );
    // A new space is refused there.
    let new = hub.space("new").await;
    let begun = hub
        .begin(new.id, &fastapi_files(&naming("new", Some("b")), MAIN_PY))
        .await;
    failed(&hub, &begun, ErrorCode::BackendClosed).await;
    assert!(!touched(&b.fake, new.id));
    assert!(!touched(&hub.fake, new.id));
}

/// [4.1-C] Stopping `b` stops its spaces' instances and their runs under
/// way; a new space naming it fails with `backend.stopped`; `open` gives
/// the spaces their instances back. Stopping the default does the same
/// to its spaces, and a new space without `[backend]` then fails with
/// `backend.stopped` (C59).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_backend_runs_nothing_until_it_is_opened() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    hub.deployer.start_runner();
    let admin = hub.administrator("operator").await;
    let service = hub.space("svc").await;
    hub.deploy(
        service.id,
        &fastapi_files(&naming("svc", Some("b")), MAIN_PY),
    )
    .await;
    let on_a = hub.space("other").await;
    hub.deploy(on_a.id, &fastapi_files(&naming("other", None), MAIN_PY))
        .await;
    let job = job_on(&hub, "job", Some("b")).await;
    b.fake
        .set_run_behaviour(openseat_exec::fake::RunBehaviour::Hangs);
    let run = hub
        .deployer
        .request_run(job.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the run to start on b", || async {
        b.fake.running_runs().contains(&run.id)
    })
    .await;
    let running = hub.instances(service.id, InstanceState::Ready);
    assert_eq!(running.len(), 1);

    hub.deployer
        .set_backend_state("b", BackendState::Stopped, admin)
        .await
        .unwrap();
    let stopped = |c: &Call| matches!(c, Call::Stop { instance, .. } if *instance == running[0]);
    assert!(b.fake.calls().iter().any(stopped), "{:?}", b.fake.calls());
    assert!(hub.dispatcher.status(service.id).is_none());
    // The runner looks at a run as the clock moves.
    let cancelled = hub.run_ended(run.id).await;
    assert_eq!(
        cancelled.state,
        openseat_types::api::runs::RunState::Cancelled
    );
    assert!(
        b.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::StopRun { run: r } if *r == run.id))
    );
    // The event follows the state: the runner records it after the
    // store has the run's end, and events are queued, never written with
    // the state (`EventSink::record`).
    hub.until("the event of the cancelled run", || async {
        hub.events.last("run.cancelled").is_some()
    })
    .await;
    assert!(hub.deployer.backend_stopped(service.id).await.unwrap());
    // The space on `a` is not touched.
    assert_eq!(hub.instances(on_a.id, InstanceState::Ready).len(), 1);
    let new = hub.space("new").await;
    let begun = hub
        .begin(new.id, &fastapi_files(&naming("new", Some("b")), MAIN_PY))
        .await;
    failed(&hub, &begun, ErrorCode::BackendStopped).await;
    // A restarted Hub gives the dispatcher nothing of it either.
    let specs = hub.deployer.wanted_specs().await.unwrap();
    assert!(specs.stopped.contains(&service.id), "{:?}", specs.stopped);
    assert!(!specs.wanted.iter().any(|(s, _)| *s == service.id));

    // Opened again, the space gets its instance back on `b`.
    hub.deployer
        .set_backend_state("b", BackendState::Open, admin)
        .await
        .unwrap();
    hub.until("the dispatcher to know the space again", || async {
        hub.dispatcher.status(service.id).is_some()
    })
    .await;
    // A request starts its instance there.
    let openseat_dispatch::Acquired::Granted(lease) = hub
        .dispatcher
        .acquire(service.id, openseat_dispatch::Request::held())
        .await
    else {
        panic!("the space did not grant a slot");
    };
    assert!(
        b.fake
            .specs()
            .iter()
            .any(|spec| spec.instance_id == *lease.instance_id())
    );
    drop(lease);
    assert!(!touched(&hub.fake, service.id));

    // The default may be stopped too: a new space naming no backend fails.
    hub.deployer
        .set_backend_state("a", BackendState::Stopped, admin)
        .await
        .unwrap();
    assert!(hub.dispatcher.status(on_a.id).is_none());
    let begun = hub
        .begin(new.id, &fastapi_files(&naming("new", None), MAIN_PY))
        .await;
    let message = failed(&hub, &begun, ErrorCode::BackendStopped).await;
    assert!(message.contains("`a`"), "{message}");
    assert_eq!(hub.store.space_backend(new.id).await.unwrap(), None);
}

/// A deployed `script-bash` space, on `backend` when given.
async fn job_on(hub: &Hub, name: &str, backend: Option<&str>) -> Space {
    let space = hub
        .deployer
        .ensure_space(&name.parse().unwrap(), "script-bash", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let more = match backend {
        Some(backend) => format!("[backend]\nname = \"{backend}\"\n"),
        None => String::new(),
    };
    let project = format!(
        "schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n\n{more}"
    );
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    hub.reload(space.id).await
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
    // `503` `backend.missing`, naming the way out (piece 4.1-C after its
    // review: it was `instance.lost`, which named none).
    assert_eq!(refused.code, ErrorCode::BackendMissing, "{refused:?}");
    assert!(refused.message.contains("sales"), "{}", refused.message);
    assert!(
        refused.message.contains("openseat-hub backend assign"),
        "{}",
        refused.message
    );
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

/// Whether `b`'s recorded state and what the dispatcher runs agree: an
/// open backend has its service placed, and an instance that serves it
/// is not stopped behind the dispatcher's back; a stopped one has
/// nothing placed.
async fn agrees(hub: &Hub, b: &Scripted, service: SpaceId, round: usize) {
    let state = hub.store.backend_state("b").await.unwrap().unwrap();
    match state {
        BackendState::Stopped => {
            assert!(
                hub.dispatcher.status(service).is_none(),
                "round {round}: a stopped backend's space is placed"
            );
        }
        BackendState::Open => {
            assert!(
                hub.dispatcher.status(service).is_some(),
                "round {round}: an open backend's space is not placed"
            );
            let openseat_dispatch::Acquired::Granted(lease) = hub
                .dispatcher
                .acquire(service, openseat_dispatch::Request::held())
                .await
            else {
                panic!("round {round}: the space did not grant a slot");
            };
            let instance = lease.instance_id().clone();
            drop(lease);
            hub.breathe().await;
            assert!(
                !b.fake
                    .calls()
                    .iter()
                    .any(|c| matches!(c, Call::Stop { instance: i, .. } if *i == instance)),
                "round {round}: the instance an open placed was stopped"
            );
        }
        other => panic!("round {round}: {other:?}"),
    }
}

/// [4.1-C, after its review: C2] A stop and an open of one backend that
/// overlap, in either order and however far apart, end in a state the
/// dispatcher agrees with: the space of an open backend is placed and
/// its new instance keeps running; that of a stopped one is not placed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_and_an_open_that_overlap_leave_the_backend_as_the_last_says() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    let admin = hub.administrator("operator").await;
    let service = hub.space("svc").await;
    hub.deploy(
        service.id,
        &fastapi_files(&naming("svc", Some("b")), MAIN_PY),
    )
    .await;
    for round in 0..12 {
        // The open comes 0 to 11 turns of the scheduler after the stop
        // began: at once (both read the state before either writes), or
        // while the stop removes the spaces and stops what is listed.
        let stop = hub
            .deployer
            .set_backend_state("b", BackendState::Stopped, admin);
        let open = async {
            for _ in 0..round {
                tokio::task::yield_now().await;
            }
            hub.deployer
                .set_backend_state("b", BackendState::Open, admin)
                .await
        };
        let (stopped, opened) = tokio::join!(stop, open);
        stopped.unwrap();
        opened.unwrap();
        b.fake.clear_calls();
        agrees(&hub, &b, service.id, round).await;
        // And the other way round: an open, then a stop.
        let open = hub
            .deployer
            .set_backend_state("b", BackendState::Open, admin);
        let stop = async {
            for _ in 0..round {
                tokio::task::yield_now().await;
            }
            hub.deployer
                .set_backend_state("b", BackendState::Stopped, admin)
                .await
        };
        let (opened, stopped) = tokio::join!(open, stop);
        opened.unwrap();
        stopped.unwrap();
        agrees(&hub, &b, service.id, round).await;
        hub.deployer
            .set_backend_state("b", BackendState::Open, admin)
            .await
            .unwrap();
        hub.until("the space to be placed again", || async {
            hub.dispatcher.status(service.id).is_some()
        })
        .await;
    }
    // Each change wrote its event with the state it found, in order.
    let changes: Vec<(String, String)> = hub
        .events
        .all()
        .iter()
        .filter(|e| e.kind == "backend.state_changed")
        .map(|e| {
            (
                e.detail["from"].as_str().unwrap().to_owned(),
                e.detail["to"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    for pair in changes.windows(2) {
        assert_eq!(pair[0].1, pair[1].0, "{changes:?}");
    }
}

/// [4.1-B] C3 of the review of its fixes: `admin backends stop` during a
/// build on that backend returns without waiting for the build. The
/// deployment fails with `backend.stopped` in its Restore phase, its
/// environment is not recorded as ready, and nothing is started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_a_build_does_not_wait_for_it_and_records_nothing_ready() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    let admin = hub.administrator("operator").await;
    let space = hub.space("sales").await;
    b.hold_prepare(true);
    let begun = hub
        .begin(
            space.id,
            &fastapi_files(&naming("sales", Some("b")), MAIN_PY),
        )
        .await;
    hub.until("the build to begin", || async { b.prepares_begun() == 1 })
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        hub.deployer
            .set_backend_state("b", BackendState::Stopped, admin),
    )
    .await
    .expect("the stop does not wait for the build")
    .unwrap();
    let ended = hub.finish(begun.id).await;
    hub.assert_failed(&ended, ErrorCode::BackendStopped, Phase::Restore)
        .await;
    assert!(
        hub.store
            .list_environments_in_state(EnvironmentState::Ready)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !b.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Start { .. }))
    );
    b.hold_prepare(false);
}
