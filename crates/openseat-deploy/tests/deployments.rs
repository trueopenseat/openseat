//! Deployments from upload to activation, and what is left when one fails:
//! the previous version active and its instances serving.

mod common;

use common::*;
use openseat_deploy::Counters;
use openseat_dispatch::InstanceState;
use openseat_exec::fake::{Behaviour, Call};
use openseat_exec::{Capabilities, Established};
use openseat_store::model::{DeploymentState, EnvironmentState, Owner};
use openseat_store::repo::{DeploymentRepo, EnvironmentRepo, SpaceRepo};
use openseat_types::api::Phase;
use openseat_types::api::deployments::{DeploymentLogEvent, PhaseStatus};
use openseat_types::error::{Error, ErrorCode, Fault};
use openseat_types::project::Visibility;
use std::time::Duration;

const MAIN_V2: &str = "# second version\n";

/// A backend that cannot build the environment, such as a `systemd` one with
/// a helper of an earlier release, says so in the plan: nothing is restored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_that_cannot_build_the_environment_refuses_at_plan() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let why = "this server's openseat-helper is of an earlier release";
    hub.fake
        .set_unable_to_build(Error::new(ErrorCode::PlanToolUnavailable, why));
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert_eq!(error.code, ErrorCode::PlanToolUnavailable);
    assert_eq!(error.phase, Some(Phase::Plan));
    assert!(error.message.contains(why), "{}", error.message);
    assert!(hub.fake.prepared().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_deployment_goes_through_every_state_and_serves() {
    let hub = Hub::new().await;
    let name = "sales".parse().unwrap();
    let (space, created) = hub
        .deployer
        .ensure_space(&name, "fastapi", None, None, hub.user)
        .await
        .unwrap();
    assert!(created);
    assert_eq!(space.owner, Owner::User(hub.user));
    assert_eq!(space.visibility, Visibility::Private);
    // Asking again finds the same space and creates nothing.
    let (again, created) = hub
        .deployer
        .ensure_space(&name, "fastapi", None, None, hub.user)
        .await
        .unwrap();
    assert!(!created);
    assert_eq!(again.id, space.id);

    let project = project(
        "sales",
        "title = \"Sales\"\n\n[capacity]\nmax_instances = 2\n\n[launch]\nenv = { GREETING = \"hi\" }\n\n\
         [access]\nvisibility = \"all_users\"\n",
    )
    // `title` belongs to `[space]`, which is the table it follows.
    .replace("type = \"fastapi\"\n\ntitle", "type = \"fastapi\"\ntitle");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    assert_eq!(begun.state, DeploymentState::Queued);
    assert_eq!(begun.user_id, hub.user);
    assert_eq!(begun.node_id, "node-1");
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Succeeded);
    assert_eq!(ended.error_code, None);
    assert!(ended.finished_at.is_some());

    // Every transition is in the event log, in order.
    assert_eq!(
        hub.events.kinds("deployment."),
        vec![
            "deployment.queued",
            "deployment.planning",
            "deployment.restoring",
            "deployment.starting",
            "deployment.activating",
            "deployment.succeeded",
        ]
    );
    assert_eq!(hub.events.kinds("space."), vec!["space.created"]);

    // The version holds the plan, the settings, the environment and the
    // interpreter it was activated with.
    let version = hub.active_version(space.id).await;
    assert_eq!(ended.version_id, Some(version.id));
    assert_eq!(version.number, 1);
    assert_eq!(version.bundle_id, begun.bundle_id.unwrap());
    assert_eq!(
        version.plan.service().unwrap().launch.command[0],
        "{env}/bin/uvicorn"
    );
    assert_eq!(version.settings.capacity.max_instances, Some(2));
    assert_eq!(version.interpreter_version, Some(python_version()));
    assert_eq!(version.interpreter_path.as_deref(), Some(PYTHON));
    assert!(!version.definition_version.is_empty());
    let environment = hub
        .store
        .environment(version.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(environment.state, EnvironmentState::Ready);
    assert_eq!(environment.private_space_id, None);
    // The tree is named by the claim that built it (C97).
    assert_eq!(hub.fake.prepared()[0].key, format!("{}.1", environment.key));

    // The space took its settings and title from the project file, and
    // its access too, because it had never served.
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.settings, version.settings);
    assert_eq!(stored.title.as_deref(), Some("Sales"));
    assert_eq!(stored.visibility, Visibility::AllUsers);

    // One instance of the new version is ready and answers.
    hub.assert_serving(space.id, &version).await;
    let ready = hub.instances(space.id, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    let spec = hub.spec_of(&ready[0]);
    assert_eq!(spec.env["OPENSEAT_VERSION"], "1");
    assert_eq!(spec.env["OPENSEAT_SPACE"], "sales");
    assert_eq!(spec.env["OPENSEAT_URL"], "https://sales.apps.example.com/");
    assert_eq!(spec.env["GREETING"], "hi");
    assert_eq!(spec.version_id, version.id);
    assert_eq!(
        spec.bundle_path,
        hub.layout.bundle(space.id, version.bundle_id)
    );
    assert_eq!(spec.workdir, spec.bundle_path);
    assert_eq!(spec.interpreter_path, std::path::Path::new(PYTHON));
    assert!(hub.fake.spaces().contains(&space.id));

    // The log tells the phases and ends with the result.
    let log = hub.deployer.logs().read(begun.id, 0);
    let phases: Vec<(Phase, PhaseStatus)> = log
        .iter()
        .filter_map(|record| match &record.event {
            DeploymentLogEvent::Phase(phase) => Some((phase.name, phase.status)),
            _ => None,
        })
        .collect();
    let expected: Vec<(Phase, PhaseStatus)> =
        [Phase::Plan, Phase::Restore, Phase::Start, Phase::Activate]
            .into_iter()
            .flat_map(|phase| {
                [
                    (phase, PhaseStatus::Started),
                    (phase, PhaseStatus::Succeeded),
                ]
            })
            .collect();
    assert_eq!(phases, expected);
    let DeploymentLogEvent::Result(result) = &log.last().unwrap().event else {
        panic!("the log ends with the result");
    };
    assert_eq!(
        result.state,
        openseat_types::api::deployments::DeploymentState::Succeeded
    );
    assert!(
        hub.log_lines(begun.id)
            .contains(&"fake build finished".to_owned())
    );
    assert_eq!(hub.deployer.deployment_error(&ended), None);
    assert_eq!(
        Counters::get(&hub.deployer.counters().deployments_succeeded),
        1
    );
}

/// A space with version 1 deployed and serving.
async fn deployed(
    hub: &Hub,
    name: &str,
) -> (openseat_store::model::Space, openseat_store::model::Version) {
    let space = hub.space(name).await;
    let project = project(name, "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let version = hub.active_version(space.id).await;
    hub.assert_serving(space.id, &version).await;
    (space, version)
}

/// A space with this visibility that was never deployed.
async fn open_as(hub: &Hub, name: &str, visibility: Visibility) -> openseat_store::model::Space {
    let mut space = hub.space(name).await;
    space.visibility = visibility;
    hub.store.update_space(&space).await.unwrap()
}

const NOT_APPLIED: &str = "`[access] visibility` in the project file was not applied";

/// The check is asked again where the visibility is applied: an account
/// that may no longer set it by then does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_visibility_refused_at_the_activation_is_not_applied() {
    let (hub, check) = Hub::with_visibility_answers(&[true, false]).await;
    let space = hub.space("sales").await;
    let project = project("sales", "[access]\nvisibility = \"all_users\"\n");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Succeeded);
    assert_eq!(check.asked(), 2);
    assert_eq!(hub.reload(space.id).await.visibility, Visibility::Private);
    let said = hub.log_lines(begun.id);
    assert_eq!(
        said.iter()
            .filter(|line| line.contains(NOT_APPLIED))
            .count(),
        1,
        "{said:?}"
    );
}

/// The row is changed between the activation's read and its write: the
/// next try asks against the row it reads then, so a space made private
/// meanwhile is not opened again unchecked, though the plan had nothing
/// to ask.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_closed_during_the_activation_is_not_opened_again_unchecked() {
    let (hub, check) = Hub::with_visibility_answers(&[]).await;
    let space = open_as(&hub, "sales", Visibility::AllUsers).await;
    let project = project("sales", "[access]\nvisibility = \"all_users\"\n");
    hub.backend.hold_prepare(true);
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    hub.until_state(begun.id, DeploymentState::Restoring).await;
    hub.store.hold("update_space", 1);
    hub.backend.hold_prepare(false);
    hub.until("the activation's write", || async {
        hub.store.held("update_space") == 1
    })
    .await;
    assert_eq!(check.asked(), 0);
    // The owner's write, past the gate.
    let mut row = hub.reload(space.id).await;
    assert_eq!(row.active_version_id, None);
    row.visibility = Visibility::Private;
    hub.store.inner.update_space(&row).await.unwrap();
    hub.store.let_go("update_space");
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Succeeded);
    assert_eq!(check.asked(), 1);
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.visibility, Visibility::Private);
    assert!(stored.active_version_id.is_some());
}

/// The visibility a refusal keeps has to suit the settings as the plan's
/// does: one instance per user is not activated on a public space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_at_the_activation_that_keeps_a_space_public_fails_it_for_one_instance_per_user()
{
    let (hub, _) = Hub::with_visibility_answers(&[true, false]).await;
    let space = open_as(&hub, "sales", Visibility::Public).await;
    let project = project(
        "sales",
        "[access]\nvisibility = \"all_users\"\n\n[session]\nidentity = \"start\"\n",
    );
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::PlanInvalidProjectFile));
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert!(
        error
            .message
            .contains("`identity = \"start\"` cannot be used on a space with"),
        "{}",
        error.message
    );
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.visibility, Visibility::Public);
    assert_eq!(stored.active_version_id, None);
    assert!(hub.store.list_versions(space.id).await.unwrap().is_empty());
}

/// The activation asks about the settings the version gets: kept settings
/// are read when the instance starts, and may not be those of the plan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_activation_checks_the_settings_it_writes() {
    let hub = Hub::new().await;
    let (space, first) = deployed(&hub, "sales").await;
    let project = project("sales", "");
    let bundle = hub
        .upload(space.id, &fastapi_files(&project, MAIN_V2))
        .await;
    // Stopped between the plan and the start, which reads the settings.
    let (at_start, mut reached) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (go_on, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    hub.events.on_event(Some(Box::new(move |event| {
        if event.kind == "deployment.starting" {
            let _ = at_start.send(());
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(30));
        }
    })));
    let begun = hub
        .deployer
        .create_deployment_of(
            space.id,
            openseat_deploy::deployment::DeployFrom::Bundle(bundle),
            hub.user,
            false,
            // The space keeps its settings.
            true,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    reached.recv().await.unwrap();
    // Past every check of the API, to stand for any writer of the row.
    let mut row = hub.reload(space.id).await;
    row.visibility = Visibility::Public;
    row.settings.session.identity = Some(openseat_types::settings::Identity::Start);
    hub.store.inner.update_space(&row).await.unwrap();
    go_on.send(()).unwrap();
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::PlanInvalidProjectFile));
    assert_eq!(hub.reload(space.id).await.active_version_id, Some(first.id));
}

/// A version deleted after it is stored and before it becomes active, as
/// a writer between the two would delete it: the deployment ends
/// interrupted and asks to deploy again, and the version before stays
/// active and serving.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_deleted_before_it_becomes_active_ends_the_deployment() {
    let hub = Hub::new().await;
    if hub.sqlite_only("a_version_deleted_before_it_becomes_active_ends_the_deployment") {
        return;
    }
    let (space, first) = deployed(&hub, "sales").await;
    hub.on_the_database(
        "CREATE TRIGGER gone_at_once AFTER INSERT ON versions WHEN NEW.number = 2
         BEGIN DELETE FROM versions WHERE id = NEW.id; END",
    )
    .await;
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::DeployInterrupted));
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert!(
        error
            .message
            .contains("version 2 was deleted before it became active; deploy again"),
        "{}",
        error.message
    );
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.active_version_id, Some(first.id));
    assert_eq!(hub.store.list_versions(space.id).await.unwrap().len(), 1);
    hub.assert_serving(space.id, &first).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_deployment_with_an_unchanged_lockfile_builds_nothing() {
    let hub = Hub::new().await;
    let (space, first) = deployed(&hub, "sales").await;
    let counters = hub.deployer.counters();
    assert_eq!(Counters::get(&counters.environments_built), 1);
    assert_eq!(Counters::get(&counters.environments_reused), 0);
    let old_instance = hub.instances(space.id, InstanceState::Ready)[0].clone();

    // New code, the same lockfile; and an `[access]` table, which a
    // later deployment ignores.
    let project = project("sales", "[access]\nvisibility = \"public\"\n");
    let ended = hub
        .deploy(space.id, &fastapi_files(&project, MAIN_V2))
        .await;

    assert_eq!(Counters::get(&counters.environments_built), 1);
    assert_eq!(Counters::get(&counters.environments_reused), 1);
    let second = hub.active_version(space.id).await;
    assert_eq!(second.number, 2);
    assert_eq!(second.environment_id, first.environment_id);
    assert_ne!(second.bundle_id, first.bundle_id);
    let prepared = hub.fake.prepared();
    assert_eq!(prepared.len(), 2);
    assert_eq!(prepared[0].key, prepared[1].key);
    assert!(
        hub.log_lines(ended.id)
            .iter()
            .any(|line| line.contains("nothing is built"))
    );

    // Access is not a deploy-time setting.
    assert_eq!(hub.reload(space.id).await.visibility, Visibility::Private);
    assert!(
        hub.log_lines(ended.id)
            .iter()
            .any(|line| line.starts_with("notice: `[access]`"))
    );

    // The new version serves; the instance of the first one drains and,
    // having no sessions, is stopped.
    hub.assert_serving(space.id, &second).await;
    hub.until("the old instance to stop", || async {
        hub.stops().contains(&old_instance)
    })
    .await;
    let ready = hub.instances(space.id, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    assert_eq!(hub.spec_of(&ready[0]).env["OPENSEAT_VERSION"], "2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_build_fails_the_restore_and_the_previous_version_keeps_serving() {
    let hub = Hub::new().await;
    let (space, first) = deployed(&hub, "sales").await;
    let starts = hub.starts();

    hub.fake.set_prepare_error(Some(Error::new(
        ErrorCode::RestorePackageBuildFailed,
        "Building package 'xyz' failed.",
    )));
    let lock = format!("{UV_LOCK}\n# another lockfile\n");
    let project = project("sales", "");
    let begun = hub
        .begin(
            space.id,
            &[
                ("openseat.toml", &project),
                ("main.py", MAIN_V2),
                ("uv.lock", &lock),
            ],
        )
        .await;
    let ended = hub.finish(begun.id).await;

    let error = hub
        .assert_failed(&ended, ErrorCode::RestorePackageBuildFailed, Phase::Restore)
        .await;
    assert_eq!(error.fault, Fault::Bundle);
    assert_eq!(error.message, "Building package 'xyz' failed.");
    // The last lines of the build are part of the error and of the log.
    assert!(
        error
            .log_tail
            .iter()
            .any(|line| line.contains("fake build failed")),
        "{:?}",
        error.log_tail
    );
    let log = hub.deployer.logs().read(begun.id, 0);
    assert!(log.iter().any(|record| matches!(
        &record.event,
        DeploymentLogEvent::Phase(phase)
            if phase.name == Phase::Restore && phase.status == PhaseStatus::Failed
    )));
    let DeploymentLogEvent::Result(result) = &log.last().unwrap().event else {
        panic!("the log ends with the result");
    };
    assert_eq!(
        result.error.as_ref().unwrap().code,
        ErrorCode::RestorePackageBuildFailed
    );

    // Nothing was started, no version was made, and the environment
    // that failed is marked so.
    assert_eq!(hub.starts(), starts);
    assert_eq!(hub.store.list_versions(space.id).await.unwrap().len(), 1);
    let failed_tree = hub.fake.prepared().last().unwrap().key.clone();
    let failed_key = openseat_types::paths::parse_tree_name(&failed_tree)
        .map_or(failed_tree.as_str(), |(key, _)| key);
    let environment = hub
        .store
        .environment_by_key(failed_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(environment.state, EnvironmentState::Failed);
    hub.assert_serving(space.id, &first).await;
    assert_eq!(
        Counters::get(&hub.deployer.counters().deployments_failed),
        1
    );

    // The space is free again: the next deployment succeeds.
    hub.fake.set_prepare_error(None);
    hub.deploy(space.id, &fastapi_files(&project, MAIN_V2))
        .await;
    assert_eq!(hub.active_version(space.id).await.number, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_application_that_exits_at_start_fails_the_start_and_the_previous_version_keeps_serving()
{
    let hub = Hub::new().await;
    let (space, first) = deployed(&hub, "sales").await;
    let first_instance = hub.instances(space.id, InstanceState::Ready)[0].clone();

    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 3 });
    hub.backend
        .set_start_output(&["Traceback (most recent call last):", "KeyError: 'DB_URL'"]);
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    let ended = hub.finish(begun.id).await;

    let error = hub
        .assert_failed(&ended, ErrorCode::InstanceExitedAtStart, Phase::Start)
        .await;
    assert_eq!(error.fault, Fault::Bundle);
    // The instance's last output is in the error and in the log.
    assert_eq!(
        error.log_tail,
        vec!["Traceback (most recent call last):", "KeyError: 'DB_URL'"]
    );
    assert!(
        hub.log_lines(begun.id)
            .contains(&"KeyError: 'DB_URL'".to_owned())
    );

    assert_eq!(hub.store.list_versions(space.id).await.unwrap().len(), 1);
    hub.assert_serving(space.id, &first).await;
    assert_eq!(
        hub.instances(space.id, InstanceState::Ready),
        vec![first_instance.clone()]
    );
    assert!(!hub.stops().contains(&first_instance));
    // The dispatcher still wants what the database names.
    let wanted = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
    assert_eq!(
        hub.dispatcher.status(space.id).unwrap().spec_hash,
        Some(wanted.spec_hash)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_start_fails_with_a_readiness_timeout_and_the_previous_version_keeps_serving() {
    let hub = Hub::new().await;
    let (space, first) = deployed(&hub, "sales").await;

    hub.fake.push_behaviour(Behaviour::NeverReady);
    let project = project("sales", "[capacity]\nstartup_timeout = \"3s\"\n");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    hub.until_state(begun.id, DeploymentState::Starting).await;
    // Nothing happens while no time passes.
    for _ in 0..20 {
        hub.breathe().await;
    }
    assert_eq!(
        hub.deployment(begun.id).await.state,
        DeploymentState::Starting
    );
    let ended = hub.finish_as_time_passes(begun.id).await;

    hub.assert_failed(&ended, ErrorCode::InstanceReadinessTimeout, Phase::Start)
        .await;
    // The instance that never became ready was stopped; the old one was not.
    let candidate = hub
        .fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Start { instance } => Some(instance),
            _ => None,
        })
        .next_back()
        .unwrap();
    hub.until("the slow instance to be stopped", || async {
        hub.stops().contains(&candidate)
    })
    .await;
    assert_eq!(hub.stops(), vec![candidate]);
    hub.assert_serving(space.id, &first).await;
    // The space's settings are still those of the version that serves.
    assert_eq!(hub.reload(space.id).await.settings, first.settings);
}

/// The join of a start of the node `node-1` as the member `id`, which
/// succeeds the member `earlier`: what it answers that it ended.
async fn join_succeeding(
    hub: &Hub,
    id: &str,
    earlier: &str,
) -> Vec<openseat_store::model::EndedDeployment> {
    use openseat_store::model::{HostMark, JoinRule, Joined, NewMember, NodeId, Release};
    use openseat_store::repo::MemberRepo;
    let (joined, ended) = hub
        .store
        .inner
        .join_member_ending(
            &NewMember {
                id: NodeId(id.to_owned()),
                name: "node-1".to_owned(),
                release: Release {
                    text: "test".to_owned(),
                    serial: openseat_types::release::SERIAL,
                },
                platform: "test".to_owned(),
                fingerprints: Default::default(),
                host: HostMark {
                    boot_id: "test".to_owned(),
                    lock_dev: 0,
                    lock_ino: 0,
                    pid: std::process::id(),
                    process_started: 0,
                },
                proof: "test".to_owned(),
            },
            &JoinRule {
                node_timeout: Duration::from_secs(30),
                succeeds: Some(NodeId(earlier.to_owned())),
            },
        )
        .await
        .unwrap();
    assert!(matches!(joined, Joined::Member(_)), "{joined:?}");
    ended
}

/// How many events `deployment.failed` name the deployment `id`.
fn failures_of(hub: &Hub, id: openseat_types::id::DeploymentId) -> usize {
    hub.events
        .all()
        .iter()
        .filter(|event| {
            event.kind == "deployment.failed" && event.detail["deployment"] == id.to_string()
        })
        .count()
}

/// How many events `deployment.failed` that name the deployment `id`
/// the database holds: what every node reads.
async fn stored_failures_of(hub: &Hub, id: openseat_types::id::DeploymentId) -> usize {
    stored_kind_of(hub, "deployment.failed", id).await
}

/// How many events of `kind` that name the deployment `id` the database holds.
async fn stored_kind_of(hub: &Hub, kind: &str, id: openseat_types::id::DeploymentId) -> usize {
    use openseat_store::repo::EventRepo;
    hub.store
        .list_events(None, None, 1000)
        .await
        .unwrap()
        .iter()
        .filter(|event| event.kind == kind && event.detail["deployment"] == id.to_string())
        .count()
}

/// Whether the log of the deployment `id` ends with its result.
fn log_ends_with_result(hub: &Hub, id: openseat_types::id::DeploymentId) -> bool {
    matches!(
        hub.deployer
            .logs()
            .read(id, 0)
            .last()
            .map(|record| &record.event),
        Some(DeploymentLogEvent::Result(_))
    )
}

/// [C120(3)] The restart of a Hub: the next process joins as a new member
/// that succeeds the earlier one, and that join ends the earlier member's
/// deployment in the database. Nothing else of the end is written by the
/// join. `write_ends`, given what the join answered, writes what the
/// recovery wrote in 5.1: the failed phase and the result in the
/// deployment's log, and the event `deployment.failed`. [C121(1)] The
/// recovery after it, and the same list given again, write nothing more:
/// the result in the log is what is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_the_next_start_s_join_ended_gets_its_log_s_end_and_its_event() {
    use openseat_store::model::EndedDeployment;
    let hub = Hub::new().await;
    let (space, _first) = deployed(&hub, "sales").await;
    hub.backend.hold_prepare(true);
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    hub.until_state(begun.id, DeploymentState::Restoring).await;
    let failures_before = hub.events.kinds("deployment.failed").len();

    // The next Hub process: a new member that succeeds the earlier one.
    let mut config = config();
    let earlier = config.node_id.clone();
    config.node_id = "node-1-again".into();
    let ended = join_succeeding(&hub, &config.node_id, &earlier).await;
    assert_eq!(
        ended,
        vec![EndedDeployment {
            id: begun.id,
            was: DeploymentState::Restoring,
        }]
    );
    let next = Hub::on(hub.host.clone(), config);
    // The join ended the row, and nothing else of the end is written yet.
    let row = next.deployment(begun.id).await;
    assert_eq!(row.state, DeploymentState::Failed);
    assert_eq!(row.error_code, Some(ErrorCode::DeployInterrupted));
    assert!(next.events.last("deployment.failed").is_none());
    assert_eq!(hub.events.kinds("deployment.failed").len(), failures_before);
    assert!(
        !log_ends_with_result(&next, begun.id),
        "the log has a result already"
    );

    assert_eq!(next.deployer.write_ends(&ended).await, vec![begun.id]);
    let error = next
        .assert_failed(&row, ErrorCode::DeployInterrupted, Phase::Restore)
        .await;
    assert_eq!(error.fault, Fault::Hub);
    let log = next.deployer.logs().read(begun.id, 0);
    assert!(
        matches!(
            log.last().map(|record| &record.event),
            Some(DeploymentLogEvent::Result(_))
        ),
        "the log does not end with the result"
    );
    assert!(
        log.iter().any(|record| matches!(
            &record.event,
            DeploymentLogEvent::Phase(phase)
                if phase.name == Phase::Restore && phase.status == PhaseStatus::Failed
        )),
        "the log has no failed phase"
    );
    // The recovery finds the row finished and the end written.
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.deployments, vec![]);
    assert_eq!(report.ends, vec![]);
    assert_eq!(next.deployer.write_ends(&ended).await, vec![]);
    assert_eq!(failures_of(&next, begun.id), 1);
    assert_eq!(next.deployer.logs().read(begun.id, 0), log);
}

/// The end that the next start's join wrote in the database tells the
/// space's notification once: the join wrote no row, and the writer of
/// the owed end does, whichever of the writers of ends gets there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_the_next_start_s_join_ended_tells_the_notification_once() {
    use openseat_store::repo::NotifyRepo;
    let hub = Hub::new().await;
    hub.notifications_on();
    let (space, _first) = deployed(&hub, "sales").await;
    hub.notify_always(space.id).await;
    hub.backend.hold_prepare(true);
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    hub.until_state(begun.id, DeploymentState::Restoring).await;
    let rows_before = hub.store.notify_rows(space.id).await.unwrap().len();

    let mut config = config();
    let earlier = config.node_id.clone();
    config.node_id = "node-1-again".into();
    let ended = join_succeeding(&hub, &config.node_id, &earlier).await;
    let next = Hub::on(hub.host.clone(), config);
    next.notifications_on();
    assert_eq!(next.deployer.write_ends(&ended).await, vec![begun.id]);
    let rows = hub.store.notify_rows(space.id).await.unwrap();
    assert_eq!(rows.len(), rows_before + 1, "{rows:?}");
    assert_eq!(rows.last().unwrap().event, "deployment.ended");
    // Asking again, as a recovery or another writer does, adds none.
    assert_eq!(next.deployer.write_ends(&ended).await, vec![]);
    next.deployer.recover().await.unwrap();
    assert_eq!(
        hub.store.notify_rows(space.id).await.unwrap().len(),
        rows_before + 1
    );
}

/// A cancel of a deployment that no task of this process drives ends it as
/// interrupted, and that end tells the space's notification too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cancel_of_a_deployment_no_task_drives_writes_a_notification_row() {
    use openseat_store::repo::NotifyRepo;
    let hub = Hub::new().await;
    hub.notifications_on();
    let (space, _first) = deployed(&hub, "sales").await;
    hub.notify_always(space.id).await;
    hub.backend.hold_prepare(true);
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    hub.until_state(begun.id, DeploymentState::Restoring).await;
    let before = hub.store.notify_rows(space.id).await.unwrap().len();
    // Another process: it has no task for the deployment.
    let mut config = config();
    config.node_id = "node-1-other".into();
    let other = Hub::on(hub.host.clone(), config);
    other.notifications_on();
    let row = other.deployer.cancel_deployment(begun.id).await.unwrap();
    assert_eq!(row.state, DeploymentState::Failed);
    let rows = hub.store.notify_rows(space.id).await.unwrap();
    assert_eq!(rows.len(), before + 1, "{rows:?}");
    assert_eq!(rows.last().unwrap().event, "deployment.ended");
    hub.backend.hold_prepare(false);
    hub.deployer.wait_deployment(begun.id).await.unwrap();
}

/// [C121(1)] The end of a cut deployment does not depend on one start's
/// memory. A start joins, which ends the deployment in the database, and
/// is then refused or killed before its recovery: what its join answered
/// is lost. The join of the second start answers nothing. Its recovery
/// asks the logs, finds the deployment failed as interrupted with no
/// result, and writes the end: the failed phase and the result in the
/// log, and the event `deployment.failed`. A third start writes nothing
/// more: the end is there exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_ends_after_its_join_loses_no_end_the_next_start_writes_it_once() {
    let hub = Hub::new().await;
    let (space, _first) = deployed(&hub, "sales").await;
    hub.backend.hold_prepare(true);
    let builds = hub.backend.prepares_begun();
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    hub.until_state(begun.id, DeploymentState::Restoring).await;
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() > builds
    })
    .await;

    // The first start after the kill: it joins, and ends before its
    // recovery. What its join answered goes with the process.
    let mut config = config();
    let killed = config.node_id.clone();
    let lost = join_succeeding(&hub, "node-1-refused", &killed).await;
    assert_eq!(lost.len(), 1, "{lost:?}");
    drop(lost);
    // The second start: its join finds the row finished.
    config.node_id = "node-1-second".into();
    let answered = join_succeeding(&hub, &config.node_id, "node-1-refused").await;
    assert_eq!(answered, vec![]);
    let next = Hub::on(hub.host.clone(), config.clone());
    let row = next.deployment(begun.id).await;
    assert_eq!(row.state, DeploymentState::Failed);
    assert_eq!(row.error_code, Some(ErrorCode::DeployInterrupted));
    assert!(!log_ends_with_result(&next, begun.id));
    assert_eq!(next.deployer.write_ends(&answered).await, vec![]);
    assert_eq!(failures_of(&next, begun.id), 0);

    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.deployments, vec![], "the row was finished");
    assert_eq!(report.ends, vec![begun.id]);
    let error = next
        .assert_failed(&row, ErrorCode::DeployInterrupted, Phase::Restore)
        .await;
    assert_eq!(error.fault, Fault::Hub);
    let log = next.deployer.logs().read(begun.id, 0);
    assert!(log_ends_with_result(&next, begun.id));
    assert!(
        log.iter().any(|record| matches!(
            &record.event,
            DeploymentLogEvent::Phase(phase)
                if phase.name == Phase::Restore && phase.status == PhaseStatus::Failed
        )),
        "the log has no failed phase"
    );
    assert_eq!(failures_of(&next, begun.id), 1);

    // The same recovery again, and a third start: nothing more.
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
    config.node_id = "node-1-third".into();
    assert_eq!(
        join_succeeding(&hub, &config.node_id, "node-1-second").await,
        vec![]
    );
    let third = Hub::on(hub.host.clone(), config);
    let report = third.deployer.recover().await.unwrap();
    assert_eq!(report.deployments, vec![]);
    assert_eq!(report.ends, vec![]);
    assert_eq!(failures_of(&third, begun.id), 0);
    assert_eq!(third.deployer.logs().read(begun.id, 0), log);
}

/// [C121(1)] An end that cannot be written does not stop the others,
/// and does not fail the recovery. Two deployments were cut. The log of
/// one cannot be opened: its end is not written, no event either, and
/// the other gets its whole end, from the list of the join and from the
/// recovery alike. Once its log can be opened, the next recovery writes
/// the end that was left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_that_cannot_be_written_does_not_stop_the_next_one() {
    let hub = Hub::new().await;
    let (sales, _) = deployed(&hub, "sales").await;
    let (stock, _) = deployed(&hub, "stock").await;
    hub.backend.hold_prepare(true);
    let builds = hub.backend.prepares_begun();
    let mut begun = Vec::new();
    for (space, name) in [(&sales, "sales"), (&stock, "stock")] {
        let project = project(name, "");
        let row = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
        hub.until_state(row.id, DeploymentState::Restoring).await;
        begun.push(row.id);
    }
    hub.until("both builds to begin", || async {
        hub.backend.prepares_begun() >= builds + 2
    })
    .await;

    let mut config = config();
    let killed = config.node_id.clone();
    config.node_id = "node-1-again".into();
    let ended = join_succeeding(&hub, &config.node_id, &killed).await;
    assert_eq!(ended.len(), 2, "{ended:?}");
    let next = Hub::on(hub.host.clone(), config);
    // The log of the first in the list cannot be opened: a directory is
    // in its place.
    let (broken, whole) = (ended[0].id, ended[1].id);
    let path = next.deployer.logs().path(broken);
    let aside = path.with_extension("aside");
    std::fs::rename(&path, &aside).unwrap();
    std::fs::create_dir(&path).unwrap();

    // From the list: the first fails, the second is written.
    assert_eq!(next.deployer.write_ends(&ended).await, vec![whole]);
    assert!(log_ends_with_result(&next, whole));
    assert_eq!(failures_of(&next, whole), 1);
    assert_eq!(failures_of(&next, broken), 0, "no event without the log");
    // From the logs: the recovery is not failed by it, and writes
    // nothing twice.
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.ends, vec![]);
    assert_eq!(failures_of(&next, whole), 1);
    assert_eq!(failures_of(&next, broken), 0);

    // The log can be opened again: the end that was left is written.
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&aside, &path).unwrap();
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.ends, vec![broken]);
    assert!(log_ends_with_result(&next, broken));
    assert_eq!(failures_of(&next, broken), 1);
    assert_eq!(failures_of(&next, whole), 1);
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
}

/// [C121(1)] The recovery writes the ends in the order the logs give,
/// whatever was cut: with no list at all, a failure at the first does
/// not stop the second.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_recovery_writes_the_ends_after_one_that_fails_without_any_list() {
    let hub = Hub::new().await;
    let (sales, _) = deployed(&hub, "sales").await;
    let (stock, _) = deployed(&hub, "stock").await;
    hub.backend.hold_prepare(true);
    let builds = hub.backend.prepares_begun();
    let mut begun = Vec::new();
    for (space, name) in [(&sales, "sales"), (&stock, "stock")] {
        let project = project(name, "");
        let row = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
        hub.until_state(row.id, DeploymentState::Restoring).await;
        begun.push(row.id);
    }
    hub.until("both builds to begin", || async {
        hub.backend.prepares_begun() >= builds + 2
    })
    .await;
    let mut config = config();
    let killed = config.node_id.clone();
    config.node_id = "node-1-again".into();
    assert_eq!(
        join_succeeding(&hub, &config.node_id, &killed).await.len(),
        2
    );
    let next = Hub::on(hub.host.clone(), config);
    // The recovery goes over the logs in the order of the ids: the log
    // of the first cannot be opened.
    begun.sort();
    let (broken, whole) = (begun[0], begun[1]);
    let path = next.deployer.logs().path(broken);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.ends, vec![whole]);
    assert!(log_ends_with_result(&next, whole));
    assert_eq!(failures_of(&next, whole), 1);
    assert_eq!(failures_of(&next, broken), 0);
}

/// A deployment of the space `sales` that was cut while it restored, and
/// the next start of the Hub, joined: the join ended the row, and what
/// it answered is not used, so the recovery finds the end by the log.
async fn cut_and_joined(hub: &Hub) -> (Hub, openseat_types::id::DeploymentId) {
    let (space, _first) = deployed(hub, "sales").await;
    hub.backend.hold_prepare(true);
    let builds = hub.backend.prepares_begun();
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    hub.until_state(begun.id, DeploymentState::Restoring).await;
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() > builds
    })
    .await;
    let mut config = config();
    let killed = config.node_id.clone();
    config.node_id = "node-1-again".into();
    let ended = join_succeeding(hub, &config.node_id, &killed).await;
    assert_eq!(ended.len(), 1, "{ended:?}");
    let next = Hub::on(hub.host.clone(), config);
    assert!(!log_ends_with_result(&next, begun.id));
    (next, begun.id)
}

/// A later start of the Hub of [`cut_and_joined`], joined as `id` after
/// the member `earlier`.
async fn started_after(hub: &Hub, id: &str, earlier: &str) -> Hub {
    let mut config = config();
    config.node_id = id.into();
    assert_eq!(join_succeeding(hub, id, earlier).await, vec![]);
    Hub::on(hub.host.clone(), config)
}

/// The lines of a deployment's log file.
fn log_lines(hub: &Hub, id: openseat_types::id::DeploymentId) -> Vec<String> {
    std::fs::read_to_string(hub.deployer.logs().path(id))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// [C122(1)] The log's result is written last. When the event
/// `deployment.failed` of a cut deployment is recorded, the log has the
/// line that begins the end and no result yet. A start that is cut
/// between the two leaves a log that ends with that line. [C125(2)] The
/// next start asks the database, finds the event stored, and writes
/// only the log's result: no second event. Where the event is not in
/// the database, because the first start was cut before it was stored,
/// the next start writes it, and its detail says `written_late`. The
/// first event does not say so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_event_of_an_end_is_written_before_the_log_s_result_and_a_repeat_writes_no_second() {
    use openseat_deploy::deploy_log::END_BEGUN;
    use openseat_store::repo::EventRepo;
    use std::sync::{Arc, Mutex};
    let hub = Hub::new().await;
    let (next, id) = cut_and_joined(&hub).await;
    let path = next.deployer.logs().path(id);
    // What the log's last line is as the event is recorded.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hook: OnEvent = {
        let (seen, path) = (Arc::clone(&seen), path.clone());
        Box::new(move |event| {
            if event.kind == "deployment.failed" {
                let text = std::fs::read_to_string(&path).unwrap();
                seen.lock()
                    .unwrap()
                    .push(text.lines().last().unwrap_or_default().to_owned());
            }
        })
    };
    next.events.on_event(Some(hook));
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![id]);
    next.events.on_event(None);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].contains(END_BEGUN), "{seen:?}");
    assert!(!seen[0].contains("\"result\""), "{seen:?}");
    assert!(log_ends_with_result(&next, id));
    let first = next.events.last("deployment.failed").unwrap();
    assert_eq!(first.detail["deployment"], id.to_string());
    assert!(first.detail.get("written_late").is_none(), "{first:?}");

    // The same start, cut before the result: the log ends with the line
    // that begins the end.
    let lines = log_lines(&next, id);
    let begun = lines
        .iter()
        .position(|line| line.contains(END_BEGUN))
        .unwrap();
    assert!(begun + 1 < lines.len());
    std::fs::write(&path, lines[..=begun].join("\n") + "\n").unwrap();
    let cut = lines[..=begun].join("\n") + "\n";
    let third = started_after(&hub, "node-1-third", "node-1-again").await;
    assert_eq!(third.deployer.recover().await.unwrap().ends, vec![id]);
    assert_eq!(failures_of(&third, id), 0, "a second event");
    assert_eq!(stored_failures_of(&third, id).await, 1);
    assert!(log_ends_with_result(&third, id));
    assert_eq!(log_lines(&third, id), lines, "only the result is added");
    assert_eq!(third.deployer.recover().await.unwrap().ends, vec![]);

    // Cut before the event was stored: the log ends with the mark and
    // the database has no event of this end.
    std::fs::write(&path, cut).unwrap();
    third.store.delete_events_before(i64::MAX).await.unwrap();
    assert_eq!(stored_failures_of(&third, id).await, 0);
    let fourth = started_after(&hub, "node-1-fourth", "node-1-third").await;
    assert_eq!(fourth.deployer.recover().await.unwrap().ends, vec![id]);
    assert_eq!(failures_of(&fourth, id), 1);
    assert_eq!(stored_failures_of(&fourth, id).await, 1);
    let second = fourth.events.last("deployment.failed").unwrap();
    assert_eq!(second.detail["written_late"], true, "{second:?}");
    assert!(log_ends_with_result(&fourth, id));
    let lines = log_lines(&fourth, id);
    assert_eq!(
        lines.iter().filter(|line| line.contains(END_BEGUN)).count(),
        1,
        "{lines:?}"
    );
    assert_eq!(fourth.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(failures_of(&fourth, id), 1);
    assert_eq!(stored_failures_of(&fourth, id).await, 1);
}

/// [C122(3)] A last record written by half is no result. The Hub was
/// cut in the middle of a write: the log ends with the first half of a
/// result's record and no line break. The recovery reads it as a log
/// without a result and writes the end; each record of the end stands on
/// a line of its own after the half, and the result is the last.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_log_whose_last_record_is_half_written_gets_its_end_on_lines_of_its_own() {
    use openseat_deploy::deploy_log::END_BEGUN;
    use std::io::Write;
    let hub = Hub::new().await;
    let (next, id) = cut_and_joined(&hub).await;
    let path = next.deployer.logs().path(id);
    let whole = log_lines(&next, id).len();
    let half = r#"{"id":900,"event":"result","data":{"state":"fai"#;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(half.as_bytes())
        .unwrap();
    assert!(!log_ends_with_result(&next, id));

    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![id]);
    assert_eq!(failures_of(&next, id), 1);
    let lines = log_lines(&next, id);
    assert_eq!(lines[whole], half, "the half record is left as it was");
    // The failed phase, then the mark (C127(3)), then the result.
    assert!(lines[whole + 1].contains("\"failed\""), "{lines:?}");
    assert!(lines[whole + 2].contains(END_BEGUN), "{lines:?}");
    assert_eq!(lines.len(), whole + 4, "{lines:?}");
    for line in &lines[whole + 1..] {
        assert!(
            serde_json::from_str::<serde_json::Value>(line).is_ok(),
            "{line}"
        );
    }
    assert!(lines.last().unwrap().contains("\"result\""), "{lines:?}");
    assert!(log_ends_with_result(&next, id));
    next.assert_failed(
        &next.deployment(id).await,
        ErrorCode::DeployInterrupted,
        Phase::Restore,
    )
    .await;
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(failures_of(&next, id), 1);
}

/// [C128(3)] A log whose end could not be read is not a log without a
/// result: it may hold one. Nothing is written on that answer, no line,
/// no event and no result, and this start may ask again; once the end
/// is read, the end is written once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_is_not_written_while_the_end_of_the_log_cannot_be_read() {
    let hub = Hub::new().await;
    let (next, id) = cut_and_joined(&hub).await;
    let before = log_lines(&next, id);
    next.deployer.logs().fail_reads_of_end(id, true);
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(failures_of(&next, id), 0, "no event of an end");
    assert_eq!(log_lines(&next, id), before, "nothing in the log");

    next.deployer.logs().fail_reads_of_end(id, false);
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![id]);
    assert_eq!(failures_of(&next, id), 1);
    assert!(log_ends_with_result(&next, id));
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(failures_of(&next, id), 1);
}

/// [C122(2), C127(3)] The log opens and its write fails, as on a full
/// file system. The mark is not written, so no event is written either
/// and the end is not counted as written; the same start does not try
/// it again, neither by the recovery after the join's list nor by a
/// second recovery. The next start, whose log takes the write, writes
/// the end, and its event does not say that it is late: it is the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_whose_mark_the_log_does_not_take_writes_no_event_and_is_tried_once_a_start() {
    use openseat_store::model::EndedDeployment;
    let hub = Hub::new().await;
    let (next, id) = cut_and_joined(&hub).await;
    // The open log of the deployment is a file that takes no write.
    let full = std::fs::OpenOptions::new()
        .append(true)
        .open("/dev/full")
        .unwrap();
    next.deployer.logs().open_on(id, full);
    let ended = vec![EndedDeployment {
        id,
        was: DeploymentState::Restoring,
    }];
    assert_eq!(next.deployer.write_ends(&ended).await, vec![]);
    assert_eq!(failures_of(&next, id), 0, "no event without the mark");
    assert!(!log_ends_with_result(&next, id));
    // The log's own file would take the write now; this start has
    // tried the end and does not try it again.
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.ends, vec![]);
    assert_eq!(next.deployer.write_ends(&ended).await, vec![]);
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(failures_of(&next, id), 0);
    assert!(!log_ends_with_result(&next, id));

    // The next start writes the end.
    let third = started_after(&hub, "node-1-third", "node-1-again").await;
    assert_eq!(third.deployer.recover().await.unwrap().ends, vec![id]);
    assert_eq!(failures_of(&third, id), 1);
    let event = third.events.last("deployment.failed").unwrap();
    assert!(event.detail.get("written_late").is_none(), "{event:?}");
    assert!(log_ends_with_result(&third, id));
}

/// [C122(2)] The log takes the failed phase and the mark, and then no
/// write, as a file system that fills up. The event is written, the end
/// is not counted as written, and the same start writes no second
/// event. The next start finds the log on its mark and the event in the
/// database (C125(2)): it writes the result and no second event, and
/// the log has one failed phase and one mark.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_whose_result_the_log_does_not_take_is_not_written_and_is_tried_once_a_start() {
    use openseat_deploy::deploy_log::END_BEGUN;
    use openseat_store::model::EndedDeployment;
    let hub = Hub::new().await;
    let (next, id) = cut_and_joined(&hub).await;
    next.deployer.logs().open(id).await.unwrap().refuse_after(2);
    let ended = vec![EndedDeployment {
        id,
        was: DeploymentState::Restoring,
    }];
    assert_eq!(next.deployer.write_ends(&ended).await, vec![]);
    assert_eq!(failures_of(&next, id), 1, "the event is written first");
    assert!(!log_ends_with_result(&next, id));
    let lines = log_lines(&next, id);
    assert!(lines.last().unwrap().contains(END_BEGUN), "{lines:?}");
    assert!(
        lines[lines.len() - 2].contains("\"failed\""),
        "the failed phase is not before the mark: {lines:?}"
    );
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.ends, vec![]);
    assert_eq!(next.deployer.write_ends(&ended).await, vec![]);
    assert_eq!(failures_of(&next, id), 1);

    let third = started_after(&hub, "node-1-third", "node-1-again").await;
    assert_eq!(third.deployer.recover().await.unwrap().ends, vec![id]);
    assert_eq!(failures_of(&third, id), 0, "a second event");
    assert_eq!(stored_failures_of(&third, id).await, 1);
    assert!(log_ends_with_result(&third, id));
    // The repeat names the phase that the first try wrote.
    let error = third.deployer.logs().result(id).unwrap().error.unwrap();
    assert_eq!(error.code, ErrorCode::DeployInterrupted);
    assert_eq!(error.phase, Some(Phase::Restore));
    let now = log_lines(&third, id);
    assert_eq!(now.len(), lines.len() + 1, "only the result is added");
    assert_eq!(
        now.iter().filter(|line| line.contains(END_BEGUN)).count(),
        1
    );
}

/// A deployment of the space `sales` cut while it restores, with its
/// row left unfinished, and the next Hub process on the same host: its
/// recovery ends the row itself.
async fn cut_and_started(hub: &Hub) -> (Hub, openseat_types::id::DeploymentId) {
    let (space, _first) = deployed(hub, "sales").await;
    hub.backend.hold_prepare(true);
    let builds = hub.backend.prepares_begun();
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    hub.until_state(begun.id, DeploymentState::Restoring).await;
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() > builds
    })
    .await;
    (Hub::on(hub.host.clone(), config()), begun.id)
}

/// [C127(1)] The recovery ends a row itself, and the log takes the mark
/// and not the result. That end is remembered as tried: the search for
/// owed ends, later in the same recovery, finds the log on its mark and
/// does not try the end a second time. One start writes one event,
/// whatever the disk. The next start writes the result, and no event:
/// the database has it (C125(2)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_the_recovery_wrote_itself_without_its_result_gets_one_event_in_that_start() {
    let hub = Hub::new().await;
    let (next, id) = cut_and_started(&hub).await;
    // The failed phase, the mark, and then no more.
    next.deployer.logs().open(id).await.unwrap().refuse_after(2);
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.deployments, vec![id]);
    assert_eq!(report.ends, vec![], "the end was tried twice in one start");
    assert_eq!(failures_of(&next, id), 1);
    assert!(!log_ends_with_result(&next, id));
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(failures_of(&next, id), 1);

    let third = Hub::on(hub.host.clone(), config());
    assert_eq!(third.deployer.recover().await.unwrap().ends, vec![id]);
    assert_eq!(failures_of(&third, id), 0, "a second event");
    assert_eq!(stored_failures_of(&third, id).await, 1);
    assert!(log_ends_with_result(&third, id));
}

/// [C127(2), C130(4)] An event that was dropped and is not the end's
/// does not hold the end back. The flush says that an event was
/// dropped; the event of the end is in the store all the same, so the
/// result is written, in the same start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_dropped_that_is_not_the_end_s_does_not_hold_the_end_back() {
    let hub = Hub::new().await;
    let (next, id) = cut_and_joined(&hub).await;
    next.events.drop_at_next_flush();
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![id]);
    assert!(log_ends_with_result(&next, id), "the end was held back");
    assert_eq!(stored_ends_of(&next, id).await.len(), 1);
    let event = next.events.last("deployment.failed").unwrap();
    assert!(event.detail.get("written_late").is_none(), "{event:?}");
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
}

/// The events of an end of the deployment `id` that the database holds.
async fn stored_ends_of(
    hub: &Hub,
    id: openseat_types::id::DeploymentId,
) -> Vec<openseat_types::event::Event> {
    use openseat_store::repo::EventRepo;
    hub.store
        .list_events(None, None, 1000)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| {
            [
                "deployment.failed",
                "deployment.succeeded",
                "deployment.cancelled",
            ]
            .contains(&event.kind.as_str())
                && event.detail["deployment"] == id.to_string()
        })
        .collect()
}

/// [C130(2)] The event of an end sorts where it is written. The end of
/// a deployment that was cut is written at the next start, after other
/// events of its space were stored. Its event has an id after theirs,
/// so whoever follows the list of events from the last one read gets
/// it. The deployment is the key that keeps it single: a second writer
/// is answered that the event is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_event_of_an_end_written_late_comes_after_the_events_stored_before_it() {
    use openseat_store::repo::EventRepo;
    use openseat_types::event::Event;
    let hub = Hub::new().await;
    let (next, id) = cut_and_joined(&hub).await;
    let row = next.deployment(id).await;
    // The row ended a while ago; another event of the space is stored
    // since.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let since = Event::new("space.updated", row.updated_at + 5).space(row.space_id);
    next.store
        .insert_events(std::slice::from_ref(&since))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![id]);
    let ends = stored_ends_of(&next, id).await;
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert!(
        ends[0].id > since.id,
        "the event of the end sorts before an event that was stored before it"
    );
    // It is the newest event of the space: a follower of the list,
    // which asks for the events after the last one it read, gets it.
    let newest = next
        .store
        .list_events(Some(row.space_id), None, 1)
        .await
        .unwrap();
    assert_eq!(newest, ends, "a follower of the list does not get it");
    // A second writer stores nothing.
    let again = Event::new("deployment.failed", row.updated_at)
        .space(row.space_id)
        .detail(serde_json::json!({ "deployment": id.to_string() }));
    assert!(!next.store.insert_end_event(id, &again).await.unwrap());
    assert_eq!(stored_ends_of(&next, id).await, ends);
}

/// [C130(3)] The end of a log is read and written under a lock on its
/// file. Another writer holds the lock, as the janitor of another node
/// does with a shared data directory: this start waits and writes
/// nothing. The other writes the whole end and gives the lock up; this
/// start reads the end again, finds the result, and writes nothing: one
/// event, one mark, one result. A writer that cannot get the lock
/// writes nothing and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_writers_of_one_log_s_end_write_one_end() {
    use openseat_deploy::deploy_log::END_BEGUN;
    use openseat_store::model::EndedDeployment;
    use openseat_store::repo::EventRepo;
    use openseat_types::event::Event;
    let hub = Hub::new().await;
    let (next, id) = cut_and_joined(&hub).await;
    let row = next.deployment(id).await;
    let before = log_lines(&next, id).len();
    let ended = vec![EndedDeployment {
        id,
        was: DeploymentState::Restoring,
    }];
    // The other writer: its own open of the same file.
    let other = openseat_deploy::deploy_log::DeployLogs::new(&next.layout);
    let lock = other.lock_end(id).await.unwrap().expect("the log is there");
    let writing = {
        let (deployer, ended) = (next.deployer.clone(), ended.clone());
        tokio::spawn(async move { deployer.write_ends(&ended).await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        log_lines(&next, id).len(),
        before,
        "written without the lock"
    );
    assert_eq!(failures_of(&next, id), 0, "written without the lock");
    let log = other.open(id).await.unwrap();
    log.phase(Phase::Restore, PhaseStatus::Failed, None);
    assert!(log.end_begun().await);
    let event = Event::new("deployment.failed", row.updated_at)
        .space(row.space_id)
        .detail(serde_json::json!({ "deployment": id.to_string() }));
    assert!(next.store.insert_end_event(id, &event).await.unwrap());
    assert!(
        log.result(
            openseat_types::api::deployments::DeploymentState::Failed,
            None
        )
        .await
    );
    lock.release().await;
    assert_eq!(writing.await.unwrap(), vec![], "a second end was written");
    assert_eq!(failures_of(&next, id), 0, "a second event");
    assert_eq!(stored_ends_of(&next, id).await.len(), 1);
    let lines = log_lines(&next, id);
    assert_eq!(lines.len(), before + 3, "{lines:?}");
    assert_eq!(
        lines.iter().filter(|line| line.contains(END_BEGUN)).count(),
        1
    );
    assert!(log_ends_with_result(&next, id));

    // A lock that is not given up: the writer gives up and writes
    // nothing.
    let (third, held) = {
        let hub = Hub::new().await;
        let (third, id) = cut_and_joined(&hub).await;
        (third, id)
    };
    let other = openseat_deploy::deploy_log::DeployLogs::new(&third.layout);
    let lock = other
        .lock_end(held)
        .await
        .unwrap()
        .expect("the log is there");
    let before = log_lines(&third, held);
    assert_eq!(third.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(log_lines(&third, held), before);
    assert_eq!(failures_of(&third, held), 0);
    lock.release().await;
}

/// [C130(3)] A member that was declared gone while it drove a
/// deployment finds, when its task ends, that another ended the
/// deployment. It writes no event of its own: the row's end has one
/// event, the one of whoever ended it. The log gets the result of that
/// end, by the one writer of such ends. [C130(5)] The task wrote that
/// the phase failed; the writer of the end does not write it a second
/// time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_another_ended_gets_no_event_from_the_task_that_drove_it() {
    use openseat_store::repo::EventRepo;
    use openseat_types::event::Event;
    let hub = Hub::new().await;
    let (space, _first) = deployed(&hub, "sales").await;
    hub.backend.hold_prepare(true);
    let builds = hub.backend.prepares_begun();
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    let id = begun.id;
    hub.until_state(id, DeploymentState::Restoring).await;
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() > builds
    })
    .await;
    // The cleaning of this member, by the janitor of another node: the
    // row is failed as interrupted, and the janitor, which has no log
    // of the deployment, stores the event.
    let mut row = hub.deployment(id).await;
    row.state = DeploymentState::Failed;
    row.error_code = Some(ErrorCode::DeployInterrupted);
    row.fault = Some(Fault::Hub);
    row.finished_at = Some(row.updated_at + 1);
    hub.store
        .update_deployment(&row, DeploymentState::Restoring)
        .await
        .unwrap();
    let event = Event::new("deployment.failed", row.updated_at)
        .space(row.space_id)
        .detail(serde_json::json!({ "deployment": id.to_string() }));
    assert!(hub.store.insert_end_event(id, &event).await.unwrap());

    // The member lives: its task goes on and ends.
    hub.backend.hold_prepare(false);
    hub.deployer.wait_deployment(id).await.unwrap();
    let own: Vec<_> = hub
        .events
        .all()
        .into_iter()
        .filter(|event| {
            [
                "deployment.failed",
                "deployment.succeeded",
                "deployment.cancelled",
            ]
            .contains(&event.kind.as_str())
                && event.detail["deployment"] == id.to_string()
        })
        .collect();
    assert_eq!(own, vec![], "the task wrote an event of its own");
    assert_eq!(stored_ends_of(&hub, id).await, vec![event]);
    let stored = hub.deployment(id).await;
    assert_eq!(stored.error_code, Some(ErrorCode::DeployInterrupted));
    // One result, of the end that the row has.
    let lines = log_lines(&hub, id);
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("\"event\":\"result\""))
            .count(),
        1,
        "{lines:?}"
    );
    assert!(log_ends_with_result(&hub, id));
    let error = hub.deployer.logs().result(id).unwrap().error.unwrap();
    assert_eq!(error.code, ErrorCode::DeployInterrupted);
    let failed_phases = lines
        .iter()
        .filter(|line| line.contains("\"event\":\"phase\"") && line.contains("\"failed\""))
        .count();
    assert!(failed_phases <= 1, "a failed phase twice: {lines:?}");
}

/// [C130(5)] A failed phase is not written a second time. What drove
/// the deployment wrote that its phase failed and was cut before the
/// row; the writer of the end finds the phase failed in the log and
/// writes the mark and the result only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phase_that_the_log_says_failed_is_not_written_a_second_time() {
    use openseat_deploy::deploy_log::END_BEGUN;
    let hub = Hub::new().await;
    let (next, id) = cut_and_joined(&hub).await;
    next.deployer.logs().open(id).await.unwrap().phase(
        Phase::Restore,
        PhaseStatus::Failed,
        Some(7),
    );
    // Read once: the line is in the file then.
    assert!(!next.deployer.logs().read(id, 0).is_empty());
    next.deployer.logs().close(id);
    let before = log_lines(&next, id);
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![id]);
    let lines = log_lines(&next, id);
    assert_eq!(lines.len(), before.len() + 2, "{lines:?}");
    assert!(lines[before.len()].contains(END_BEGUN), "{lines:?}");
    assert!(log_ends_with_result(&next, id));
    let error = next.deployer.logs().result(id).unwrap().error.unwrap();
    assert_eq!(error.phase, Some(Phase::Restore));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_cut_off_by_a_hub_stop_is_marked_interrupted_at_the_next_start() {
    let hub = Hub::new().await;
    let (space, first) = deployed(&hub, "sales").await;
    let instance = hub.instances(space.id, InstanceState::Ready)[0].clone();

    // The Hub "dies" while the environment is built: the build never
    // returns to the process that started it.
    hub.backend.hold_prepare(true);
    let builds = hub.backend.prepares_begun();
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    hub.until_state(begun.id, DeploymentState::Restoring).await;
    // The process that "died" still runs here, and writes to the same
    // log: it is at its build, where it writes nothing more.
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() > builds
    })
    .await;
    // What a crash leaves in the data directory.
    let stray_upload = hub
        .layout
        .bundle(space.id, begun.bundle_id.unwrap())
        .with_file_name(".tmp-0193-stray");
    std::fs::create_dir_all(stray_upload.join("half")).unwrap();
    let stray_build = hub.layout.data_dir().join("builds").join("0193-stray");
    std::fs::create_dir_all(stray_build.join("cache")).unwrap();
    let stray_crates = hub.layout.cargo_all_crates().join("0193-stray");
    std::fs::create_dir_all(stray_crates.join("registry")).unwrap();

    // The next Hub process, on the same host.
    let next = Hub::on(hub.host.clone(), config());
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.deployments, vec![begun.id]);
    assert_eq!(report.temp_dirs, 3);
    assert!(!stray_upload.exists());
    assert!(!stray_crates.exists());
    assert!(!stray_build.exists());

    let ended = next.deployment(begun.id).await;
    let error = next
        .assert_failed(&ended, ErrorCode::DeployInterrupted, Phase::Restore)
        .await;
    assert_eq!(error.fault, Fault::Hub);
    // Recovering twice changes nothing.
    assert_eq!(next.deployer.recover().await.unwrap().deployments, vec![]);

    // Nothing is active that was not active before, and the instance
    // that kept running is adopted and serves.
    assert_eq!(
        next.reload(space.id).await.active_version_id,
        Some(first.id)
    );
    let specs = next.deployer.wanted_specs().await.unwrap();
    assert!(specs.failed.is_empty(), "{:?}", specs.failed);
    assert!(specs.platform_changed.is_empty());
    assert_eq!(specs.wanted.len(), 1);
    let adopted = next.dispatcher.adopt(specs.wanted).await.unwrap();
    assert_eq!(adopted.ready, vec![instance]);
    assert!(adopted.stopped.is_empty());
    next.assert_serving(space.id, &first).await;

    // If the old process were still there and its build ended now, it
    // could not continue the deployment.
    hub.backend.hold_prepare(false);
    hub.deployer.wait_deployment(begun.id).await.unwrap();
    assert_eq!(
        next.deployment(begun.id).await.state,
        DeploymentState::Failed
    );
    assert_eq!(
        next.reload(space.id).await.active_version_id,
        Some(first.id)
    );

    // The space's lock was given up: it can be deployed again.
    next.deploy(space.id, &fastapi_files(&project, MAIN_V2))
        .await;
    assert_eq!(next.active_version(space.id).await.number, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_deployment_is_refused_while_one_is_in_progress_unless_it_waits() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    hub.backend.hold_prepare(true);
    let first = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let bundle = hub
        .upload(space.id, &fastapi_files(&project, MAIN_V2))
        .await;

    let refused = hub
        .deployer
        .create_deployment(space.id, bundle, hub.user, false)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::DeployInProgress);
    assert_eq!(refused.code.http_status(), Some(409));
    // Another space is not held up.
    let other = hub.space("other").await;
    let other_project = common::project("other", "");
    let other_begun = hub
        .begin(other.id, &fastapi_files(&other_project, MAIN_PY))
        .await;

    // With `wait` the request queues behind the one in progress.
    let waiting = {
        let deployer = hub.deployer.clone();
        let user = hub.user;
        tokio::spawn(async move {
            deployer
                .create_deployment(space.id, bundle, user, true)
                .await
        })
    };
    for _ in 0..20 {
        hub.breathe().await;
    }
    assert!(!waiting.is_finished());
    assert_eq!(
        hub.store
            .list_deployments(space.id, None, 10)
            .await
            .unwrap()
            .len(),
        1
    );

    hub.backend.hold_prepare(false);
    let second = waiting.await.unwrap().unwrap();
    assert_eq!(hub.finish(first.id).await.state, DeploymentState::Succeeded);
    assert_eq!(
        hub.finish(second.id).await.state,
        DeploymentState::Succeeded
    );
    assert_eq!(
        hub.finish(other_begun.id).await.state,
        DeploymentState::Succeeded
    );
    assert!(second.created_at >= first.created_at);
    assert_eq!(hub.active_version(space.id).await.number, 2);
    assert_eq!(hub.active_version(space.id).await.bundle_id, bundle);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_keeps_its_content_type() {
    let hub = Hub::new().await;
    let (space, first) = deployed(&hub, "sales").await;

    // The name is not given to another type.
    let error = hub
        .deployer
        .ensure_space(&"sales".parse().unwrap(), "streamlit", None, None, hub.user)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::DeployTypeMismatch);
    assert_eq!(error.code.http_status(), Some(409));
    assert!(error.message.contains("fastapi") && error.message.contains("streamlit"));

    // A bundle of another type is refused before a deployment exists.
    let streamlit = "schema_version = 1\n[space]\nname = \"sales\"\ntype = \"streamlit\"\n";
    let bundle = hub
        .upload(
            space.id,
            &[
                ("openseat.toml", streamlit),
                ("app.py", ""),
                ("uv.lock", UV_LOCK),
            ],
        )
        .await;
    let error = hub
        .deployer
        .create_deployment(space.id, bundle, hub.user, false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::DeployTypeMismatch);
    // So is a bundle made for another space.
    let elsewhere = project("elsewhere", "");
    let bundle = hub
        .upload(space.id, &fastapi_files(&elsewhere, MAIN_PY))
        .await;
    let error = hub
        .deployer
        .create_deployment(space.id, bundle, hub.user, false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestInvalid);
    assert_eq!(
        hub.store
            .list_deployments(space.id, None, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    hub.assert_serving(space.id, &first).await;

    // A type the server does not have creates no space.
    let error = hub
        .deployer
        .ensure_space(&"fresh".parse().unwrap(), "cobol", None, None, hub.user)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PlanUnknownType);
    assert!(hub.store.space_by_name("fresh").await.unwrap().is_none());

    // A bundle of another space, or one that does not exist.
    let other = hub.space("other").await;
    let error = hub
        .deployer
        .create_deployment(other.id, first.bundle_id, hub.user, false)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestNotFound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn faults_of_the_bundle_fail_the_plan_phase_with_their_code() {
    let hub = Hub::new().await;
    let (space, first) = deployed(&hub, "sales").await;
    let fine = project("sales", "");
    let too_many = project("sales", "[capacity]\nmax_instances = 500\n");
    let zero = project("sales", "[capacity]\nmax_instances = 0\n");
    let reserved = project("sales", "[launch]\nenv = { OPENSEAT_URL = \"x\" }\n");
    let unknown_key = project("sales", "[capacity]\nmax_instance = 2\n");
    let bad_command = project("sales", "[launch]\ncommand = [\"run\", \"{port}\"]\n");
    let no_uvicorn = "version = 1\nrequires-python = \">=3.11\"\n\n[[package]]\nname = \"fastapi\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    let cases: Vec<(Vec<(&str, &str)>, ErrorCode)> = vec![
        (
            vec![("openseat.toml", &fine), ("main.py", MAIN_PY)],
            ErrorCode::PlanLockfileMissing,
        ),
        (
            vec![
                ("openseat.toml", &fine),
                ("main.py", MAIN_PY),
                ("uv.lock", no_uvicorn),
            ],
            ErrorCode::PlanMissingPackage,
        ),
        (
            vec![
                ("openseat.toml", "schema_version = 1\n[space"),
                ("uv.lock", UV_LOCK),
            ],
            ErrorCode::PlanInvalidProjectFile,
        ),
        (
            fastapi_files(&unknown_key, MAIN_PY),
            ErrorCode::PlanInvalidProjectFile,
        ),
        (
            fastapi_files(&zero, MAIN_PY),
            ErrorCode::PlanInvalidProjectFile,
        ),
        (
            fastapi_files(&bad_command, MAIN_PY),
            ErrorCode::PlanInvalidProjectFile,
        ),
        (
            fastapi_files(&too_many, MAIN_PY),
            ErrorCode::PlanLimitExceeded,
        ),
        (
            fastapi_files(&reserved, MAIN_PY),
            ErrorCode::SettingsReservedName,
        ),
    ];
    for (files, code) in cases {
        let begun = hub.begin(space.id, &files).await;
        let ended = hub.finish(begun.id).await;
        let error = hub.assert_failed(&ended, code, Phase::Plan).await;
        assert!(!error.message.is_empty());
    }
    // None of them built or started anything.
    assert_eq!(hub.fake.prepared().len(), 1);
    assert_eq!(hub.starts(), 1);
    hub.assert_serving(space.id, &first).await;
    assert_eq!(hub.reload(space.id).await.settings, first.settings);
}

/// [C135(5)] A project file that is longer than the limit fails the plan with
/// the code of an invalid project file, and the error names the file and the
/// limit, not a path of the node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_file_over_the_limit_fails_the_plan_without_naming_a_path() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let long = project("sales", &format!("# {}\n", "x".repeat(1024 * 1024 + 10)));
    let begun = hub.begin(space.id, &fastapi_files(&long, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::PlanInvalidProjectFile, Phase::Plan)
        .await;
    assert!(error.message.contains("openseat.toml"), "{}", error.message);
    assert!(error.message.contains("1048576"), "{}", error.message);
    let data = hub.layout.data_dir().to_string_lossy().into_owned();
    assert!(!error.message.contains(&data), "{}", error.message);
    assert!(!error.message.contains('/'), "{}", error.message);
}

/// [C135, L2] A note that an earlier version left beside its log is read
/// at the next start, and removed with the end it gave. A failed
/// deployment: the noted message and phase are in the result, and the row
/// alone would give neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_left_beside_its_log_by_an_earlier_version_gives_its_message_and_phase() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    hub.backend.hold_prepare(true);
    let project = project("sales", "[access]\nvisibility = \"public\"\n");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    hub.until("the build to be held", || async {
        hub.backend.prepares_begun() > 0
    })
    .await;
    hub.deployer
        .logs()
        .open(begun.id)
        .await
        .unwrap()
        .refuse_after(0);
    hub.backend.hold_prepare(false);
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed, "{ended:?}");
    let note = hub.deployer.logs().note_path(begun.id);
    assert!(note.is_file(), "the task noted the end");
    // The note as the earlier version would have left it: another message
    // and another phase than the row has.
    let mut text: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&note).unwrap()).unwrap();
    let phase = if text["error"]["phase"] == "plan" {
        "restore"
    } else {
        "plan"
    };
    text["error"]["phase"] = phase.into();
    text["error"]["message"] = "the message that the task noted".into();
    let old = hub.deployer.logs().old_note_path(begun.id);
    assert_eq!(old.parent(), hub.deployer.logs().path(begun.id).parent());
    std::fs::write(&old, serde_json::to_vec(&text).unwrap()).unwrap();
    std::fs::remove_file(&note).unwrap();

    let next = Hub::on(hub.host.clone(), config());
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![begun.id]);
    let records = next.deployer.logs().read(begun.id, 0);
    let Some(DeploymentLogEvent::Result(result)) = records.last().map(|record| &record.event)
    else {
        panic!("the log has no result: {records:?}");
    };
    let error = result.error.as_ref().expect("a failed result has an error");
    assert_eq!(error.message, "the message that the task noted");
    assert_eq!(
        serde_json::to_value(error.phase).unwrap(),
        serde_json::Value::from(phase)
    );
    let log = std::fs::read_to_string(next.deployer.logs().path(begun.id)).unwrap();
    assert!(
        log.lines().any(|line| line.contains("\"event\":\"phase\"")
            && line.contains("\"failed\"")
            && line.contains(phase)),
        "the noted phase is written as failed: {log}"
    );
    assert!(!old.exists(), "the old note is removed");
    assert!(!note.exists());
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
}

/// [C132(1)] The task stored the end and the log did not take the result.
/// The next start writes the result and no second event. A failure and a
/// success are both that case; a deployment cut off before its task stored
/// the end is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_the_task_s_log_did_not_take_is_written_at_the_next_start_without_a_second_event()
{
    async fn one(exit_at_start: bool, kind: &str) {
        let hub = Hub::new().await;
        let space = hub.space("sales").await;
        if exit_at_start {
            hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
        }
        hub.backend.hold_prepare(true);
        let project = project("sales", "[access]\nvisibility = \"public\"\n");
        let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
        hub.until("the build to be held", || async {
            hub.backend.prepares_begun() > 0
        })
        .await;
        hub.deployer
            .logs()
            .open(begun.id)
            .await
            .unwrap()
            .refuse_after(0);
        hub.backend.hold_prepare(false);
        let ended = hub.finish(begun.id).await;
        let want = if exit_at_start {
            DeploymentState::Failed
        } else {
            DeploymentState::Succeeded
        };
        assert_eq!(ended.state, want, "{ended:?}");
        assert!(
            !log_ends_with_result(&hub, begun.id),
            "the result was refused"
        );
        let note = hub.deployer.logs().note_path(begun.id);
        assert!(note.is_file(), "the task noted the end");
        // C135(1): the note is not in the directory of the logs, which may be
        // the directory that refused the result.
        assert_ne!(
            note.parent(),
            hub.deployer.logs().path(begun.id).parent(),
            "the note is beside the log"
        );
        assert!(note.starts_with(hub.layout.run_dir()), "{note:?}");
        let before = hub
            .events
            .all()
            .iter()
            .filter(|event| {
                event.kind == kind && event.detail["deployment"] == begun.id.to_string()
            })
            .count();
        assert_eq!(before, 1, "the task stored the one event");

        let next = Hub::on(hub.host.clone(), config());
        assert_eq!(next.deployer.recover().await.unwrap().ends, vec![begun.id]);
        assert!(log_ends_with_result(&next, begun.id));
        // C135(3): the failed phase and the mark are written before the
        // result, as the task's own end would have written them.
        let text = std::fs::read_to_string(next.deployer.logs().path(begun.id)).unwrap();
        assert_eq!(
            text.matches(openseat_deploy::deploy_log::END_BEGUN).count(),
            1,
            "{text}"
        );
        let failed_phases = text
            .lines()
            .filter(|line| line.contains("\"event\":\"phase\"") && line.contains("\"failed\""))
            .count();
        assert_eq!(failed_phases, usize::from(exit_at_start), "{text}");
        let mark = text.find(openseat_deploy::deploy_log::END_BEGUN).unwrap();
        assert!(mark < text.rfind("\"event\":\"result\"").unwrap(), "{text}");
        assert!(
            !note.is_file(),
            "the note is removed once the result is written"
        );
        // The test sink keeps the task's event in memory, not in the
        // database. A second event would be recorded by this process and
        // stored. Neither happens.
        let again = next
            .events
            .all()
            .iter()
            .filter(|event| {
                event.kind == kind && event.detail["deployment"] == begun.id.to_string()
            })
            .count();
        assert_eq!(again, 0, "no second event");
        assert_eq!(stored_kind_of(&next, kind, begun.id).await, 0);
        assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
    }
    one(true, "deployment.failed").await;
    one(false, "deployment.succeeded").await;

    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    hub.backend.hold_prepare(true);
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    hub.until("the build to be held", || async {
        hub.backend.prepares_begun() > 0
    })
    .await;
    hub.deployer
        .logs()
        .open(begun.id)
        .await
        .unwrap()
        .refuse_after(0);
    hub.deployer.cancel_deployment(begun.id).await.unwrap();
    hub.backend.hold_prepare(false);
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Cancelled);
    assert!(!log_ends_with_result(&hub, begun.id));
    let noted = hub
        .events
        .all()
        .iter()
        .filter(|event| {
            event.kind == "deployment.cancelled"
                && event.detail["deployment"] == begun.id.to_string()
        })
        .count();
    assert_eq!(noted, 1, "the task stored the one event");
    let next = Hub::on(hub.host.clone(), config());
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![begun.id]);
    assert!(log_ends_with_result(&next, begun.id));
    let again = next
        .events
        .all()
        .iter()
        .filter(|event| {
            event.kind == "deployment.cancelled"
                && event.detail["deployment"] == begun.id.to_string()
        })
        .count();
    assert_eq!(again, 0, "no second event");
    assert_eq!(
        stored_kind_of(&next, "deployment.cancelled", begun.id).await,
        0
    );
}

/// An end that the task stored, with its notification row, is not told a
/// second time by the writer that adds the result its log refused, even
/// when the first row was delivered and is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_the_task_stored_is_not_told_again_when_its_log_result_is_written_later() {
    use openseat_store::repo::NotifyRepo;
    let hub = Hub::new().await;
    hub.notifications_on();
    let space = hub.space("sales").await;
    hub.notify_always(space.id).await;
    hub.backend.hold_prepare(true);
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    hub.until("the build to be held", || async {
        hub.backend.prepares_begun() > 0
    })
    .await;
    hub.deployer
        .logs()
        .open(begun.id)
        .await
        .unwrap()
        .refuse_after(0);
    hub.backend.hold_prepare(false);
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Succeeded);
    let rows = hub.store.notify_rows(space.id).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    // Delivered: the row is gone.
    let revision = hub.store.notify(space.id).await.unwrap().unwrap().revision;
    assert!(
        hub.store
            .notify_delivered(space.id, revision, rows[0].id, "200", 1)
            .await
            .unwrap()
    );
    let next = Hub::on(hub.host.clone(), config());
    next.notifications_on();
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![begun.id]);
    assert!(log_ends_with_result(&next, begun.id));
    assert!(hub.store.notify_rows(space.id).await.unwrap().is_empty());
}

/// [C135(4)] The note of a result the log did not take is removed with its
/// log, and a write of a note that fails leaves no temporary file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_goes_with_its_log_and_a_failed_note_write_leaves_no_temporary_file() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    let first = hub
        .deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let logs = hub.deployer.logs();
    let note = logs.note_path(first.id);
    std::fs::create_dir_all(note.parent().unwrap()).unwrap();
    std::fs::write(&note, b"{}").unwrap();
    assert!(logs.path(first.id).is_file());
    hub.deployer.delete_space(space.id, None).await.unwrap();
    assert!(!logs.path(first.id).exists(), "the log is removed");
    assert!(!note.exists(), "the note stays after its log");

    // The name of the note is taken by a directory, so the rename fails.
    let other = openseat_types::id::DeploymentId::new();
    let target = logs.note_path(other);
    std::fs::create_dir_all(&target).unwrap();
    let result = openseat_types::api::deployments::ResultEvent {
        state: openseat_types::api::deployments::DeploymentState::Failed,
        error: None,
    };
    assert!(!logs.note_owed_result(other, &result).await);
    assert!(
        !target.with_extension("tmp").exists(),
        "a temporary file is left"
    );
}

/// [C132(2)] The looks a request and a plan make at the bundle go through
/// guarded calls.
#[test]
fn the_request_and_the_plan_look_at_the_bundle_through_guarded_calls() {
    let source = include_str!("../src/deployment.rs");
    let full = source
        .split("async fn create_deployment_full(")
        .nth(1)
        .unwrap();
    let full = &full[..full.find("\n    async fn ").unwrap()];
    assert!(!full.contains(".is_dir()"), "{full}");
    assert!(!full.contains("std::fs::read_to_string"), "{full}");
    assert!(full.contains("shared_files::is_dir"));
    assert!(full.contains("shared_files::read"));
    let plan = source.split("async fn plan(").nth(1).unwrap();
    let plan = &plan[..plan.find("\n    async fn ").unwrap()];
    assert!(!plan.contains("std::fs::read_to_string"));
    assert!(!plan.contains("std::fs::symlink_metadata"));
    assert!(plan.contains("shared_files::read"));
    assert!(plan.contains("shared_files::symlink_metadata"));
}

/// [C134(1)] A worker whose end lost a conflict, and whose read of the
/// row then fails, publishes no end of its own: an unreadable row is an
/// unknown outcome. The read is made again; it finds that another member
/// ended the deployment, so the worker writes nothing, and the one event
/// and the one result are those of the row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_read_after_a_conflict_does_not_let_the_losing_worker_publish_its_end() {
    use openseat_store::repo::EventRepo;
    use openseat_types::event::Event;
    let hub = Hub::new().await;
    let (space, _first) = deployed(&hub, "sales").await;
    hub.backend.hold_prepare(true);
    let builds = hub.backend.prepares_begun();
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    let id = begun.id;
    hub.until_state(id, DeploymentState::Restoring).await;
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() > builds
    })
    .await;
    // Another member ends the row as interrupted and stores the event.
    let mut row = hub.deployment(id).await;
    row.state = DeploymentState::Failed;
    row.error_code = Some(ErrorCode::DeployInterrupted);
    row.fault = Some(Fault::Hub);
    row.finished_at = Some(row.updated_at + 1);
    hub.store
        .update_deployment(&row, DeploymentState::Restoring)
        .await
        .unwrap();
    let event = Event::new("deployment.failed", row.updated_at)
        .space(row.space_id)
        .detail(serde_json::json!({ "deployment": id.to_string() }));
    assert!(hub.store.insert_end_event(id, &event).await.unwrap());

    // The worker's own write conflicts, and the next read of the row
    // answers `Unavailable`.
    let fired = hub.store.fired("deployment");
    hub.store.arm("deployment", 1);
    hub.backend.hold_prepare(false);
    hub.deployer.wait_deployment(id).await.unwrap();
    assert_eq!(
        hub.store.fired("deployment"),
        fired + 1,
        "the read did not fail"
    );
    let own: Vec<_> = hub
        .events
        .all()
        .into_iter()
        .filter(|event| {
            event.kind.starts_with("deployment.")
                && ["failed", "succeeded", "cancelled"]
                    .contains(&event.kind.trim_start_matches("deployment."))
                && event.detail["deployment"] == id.to_string()
        })
        .collect();
    assert_eq!(own, vec![], "the worker published an end of its own");
    assert_eq!(stored_ends_of(&hub, id).await, vec![event]);
    // The log and the row agree: one result, that of the row.
    let lines = log_lines(&hub, id);
    let results = lines
        .iter()
        .filter(|line| line.contains("\"event\":\"result\""))
        .count();
    assert_eq!(results, 1, "{lines:?}");
    let error = hub.deployer.logs().result(id).unwrap().error.unwrap();
    assert_eq!(error.code, ErrorCode::DeployInterrupted);
    assert_eq!(
        hub.deployment(id).await.error_code,
        Some(ErrorCode::DeployInterrupted)
    );
}

/// Held by a test while it shortens the wait between rereads.
static SHORT_REREAD_WAIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Puts the usual wait between rereads back when it is dropped.
struct UsualRereadWait;

impl Drop for UsualRereadWait {
    fn drop(&mut self) {
        openseat_deploy::set_end_reread_wait(None);
    }
}

/// The worker of a deployment loses a conflict, and the row stays
/// unreadable for every reread: the outcome is unknown, and the worker
/// writes no end of its own. Another member had ended the row in `state`
/// with `code`; the end the process writes is what the row says,
/// late, once (C137(1)).
async fn unknown_outcome_then_a_start(state: DeploymentState, code: ErrorCode, phase_failed: bool) {
    // The short wait is the process's: the tests that set it take turns,
    // and the usual wait is put back also when one of them fails.
    let _turn = SHORT_REREAD_WAIT.lock().await;
    let _usual = UsualRereadWait;
    openseat_deploy::set_end_reread_wait(Some(std::time::Duration::from_millis(1)));
    let hub = Hub::new().await;
    let (space, _first) = deployed(&hub, "sales").await;
    hub.backend.hold_prepare(true);
    let builds = hub.backend.prepares_begun();
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    let id = begun.id;
    hub.until_state(id, DeploymentState::Restoring).await;
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() > builds
    })
    .await;
    let mut row = hub.deployment(id).await;
    row.state = state;
    row.error_code = Some(code);
    row.fault = Some(Fault::Bundle);
    row.finished_at = Some(row.updated_at + 1);
    hub.store
        .update_deployment(&row, DeploymentState::Restoring)
        .await
        .unwrap();
    // The worker's write conflicts, and the thirteen reads that follow
    // fail: the first and twelve rereads.
    let fired = hub.store.fired("deployment");
    hub.store.arm("deployment", 13);
    hub.backend.hold_prepare(false);
    hub.deployer.wait_deployment(id).await.unwrap();
    drop(_usual);
    assert_eq!(hub.store.fired("deployment"), fired + 13);
    // The worker's own end is not published; what its process writes is
    // the end the row has, late, once.
    let ends = stored_ends_of(&hub, id).await;
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0].kind, format!("deployment.{}", state.as_str()));
    assert_eq!(ends[0].reason, Some(code));
    assert_eq!(ends[0].detail["written_late"], true, "{ends:?}");
    let result = hub
        .deployer
        .logs()
        .result(id)
        .expect("the log has no result");
    if phase_failed {
        assert_eq!(result.error.unwrap().code, code);
    } else {
        assert!(result.error.is_none(), "{result:?}");
    }
    // Nothing is left owed at the next start.
    let next = Hub::on(hub.host.clone(), config());
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(stored_ends_of(&next, id).await.len(), 1);
}

/// [C137(1), C137(3)] An unknown outcome, the row `cancelled`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_row_that_is_cancelled_has_its_end_written_from_the_row() {
    unknown_outcome_then_a_start(
        DeploymentState::Cancelled,
        ErrorCode::DeployCancelled,
        false,
    )
    .await;
}

/// [C137(1), C137(3)] An unknown outcome, the row `failed` with an error
/// of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_row_that_is_failed_has_its_end_written_from_the_row() {
    unknown_outcome_then_a_start(
        DeploymentState::Failed,
        ErrorCode::DeployBundleRejected,
        true,
    )
    .await;
}

/// A deployment read the moment it is stored as failed, before its log
/// has the result, already says why it failed: the failed state is not
/// readable before the error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_read_as_failed_says_why_before_its_log_has_the_result() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    // The deployment's task stops at its `deployment.failed` event, which
    // comes after the failed state is stored and before the log's result.
    let (at_event, mut reached) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (go_on, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    hub.events.on_event(Some(Box::new(move |event| {
        if event.kind == "deployment.failed" {
            let _ = at_event.send(());
            // The wait holds a thread; the runtime is told, so that it
            // gives this thread's other tasks to another one.
            tokio::task::block_in_place(|| {
                let _ = wait
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(30));
            });
        }
    })));
    let begun = hub
        .begin(
            space.id,
            &[
                ("openseat.toml", "schema_version = 1\n[space"),
                ("uv.lock", UV_LOCK),
            ],
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(30), reached.recv())
        .await
        .expect("the deployment fails")
        .unwrap();
    let failed = hub.deployment(begun.id).await;
    assert_eq!(failed.state, DeploymentState::Failed);
    let error = hub.deployer.deployment_error(&failed).unwrap();
    go_on.send(()).unwrap();
    assert_eq!(error.code, ErrorCode::PlanInvalidProjectFile);
    assert_eq!(error.phase, Some(Phase::Plan));
    assert!(
        !error.message.contains("no longer kept"),
        "{}",
        error.message
    );

    // Once the task has ended, the log has the same error.
    let ended = hub.finish(begun.id).await;
    hub.events.on_event(None);
    assert_eq!(hub.deployer.deployment_error(&ended), Some(error));
}

/// A test's hook that waits at an event holds one thread of the runtime.
/// Another event recorded meanwhile must not wait behind it: with both
/// threads of the runtime held, no database connection is read, and the
/// test's next read of the store ends with "no database connection became
/// free or could be made in time". Seen once on a slow server, in the test
/// above, when the Hub recorded a second event while the hook waited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_that_waits_at_an_event_does_not_hold_other_events_or_the_store() {
    use openseat_types::event::{Event, EventSink};
    let hub = Hub::new().await;
    let event = |kind: &str| Event {
        id: openseat_types::id::EventId::new(),
        created_at: 0,
        space_id: None,
        actor_id: None,
        kind: kind.to_owned(),
        reason: None,
        detail: serde_json::Value::Null,
        source_addr: None,
    };
    let (at_event, mut reached) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (go_on, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    hub.events.on_event(Some(Box::new(move |event| {
        if event.kind == "test.held" {
            let _ = at_event.send(());
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(30));
        }
    })));
    let held = {
        let (events, event) = (hub.events.clone(), event("test.held"));
        tokio::spawn(async move { events.record(event) })
    };
    reached.recv().await.unwrap();
    let other = {
        let (events, event) = (hub.events.clone(), event("test.other"));
        tokio::spawn(async move { events.record(event) })
    };
    let started = std::time::Instant::now();
    other.await.unwrap();
    hub.user("someone").await;
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the second event and the store waited for the hook: {:?}",
        started.elapsed()
    );
    go_on.send(()).unwrap();
    held.await.unwrap();
    hub.events.on_event(None);
    assert_eq!(hub.events.kinds("test."), ["test.other", "test.held"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_deployment_stops_and_the_previous_version_keeps_serving() {
    let hub = Hub::new().await;
    let (space, first) = deployed(&hub, "sales").await;
    let project = project("sales", "");

    // Cancelled while the environment is built.
    hub.backend.hold_prepare(true);
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    hub.until_state(begun.id, DeploymentState::Restoring).await;
    hub.deployer.cancel_deployment(begun.id).await.unwrap();
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Cancelled);
    assert_eq!(ended.error_code, Some(ErrorCode::DeployCancelled));
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert_eq!(error.phase, Some(Phase::Restore));
    assert_eq!(
        hub.events.last("deployment.cancelled").unwrap().reason,
        Some(ErrorCode::DeployCancelled)
    );
    hub.backend.hold_prepare(false);
    hub.assert_serving(space.id, &first).await;

    // Cancelled while its instance starts: the instance is stopped.
    hub.fake.push_behaviour(Behaviour::NeverReady);
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    hub.until_state(begun.id, DeploymentState::Starting).await;
    hub.until("the new instance to be started", || async {
        hub.starts() == 2
    })
    .await;
    hub.deployer.cancel_deployment(begun.id).await.unwrap();
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Cancelled);
    assert_eq!(
        hub.deployer.deployment_error(&ended).unwrap().phase,
        Some(Phase::Start)
    );
    hub.until("the cancelled instance to be stopped", || async {
        hub.stops().len() == 1
    })
    .await;
    hub.assert_serving(space.id, &first).await;
    assert_eq!(hub.instances(space.id, InstanceState::Ready).len(), 1);
    assert_eq!(hub.store.list_versions(space.id).await.unwrap().len(), 1);
    assert_eq!(
        Counters::get(&hub.deployer.counters().deployments_cancelled),
        2
    );

    // Cancelling what has ended changes nothing.
    let again = hub.deployer.cancel_deployment(begun.id).await.unwrap();
    assert_eq!(again.state, DeploymentState::Cancelled);
    // And the space deploys again afterwards.
    hub.deploy(space.id, &fastapi_files(&project, MAIN_V2))
        .await;
    assert_eq!(hub.active_version(space.id).await.number, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_deployment_that_fails_leaves_the_space_not_deployed() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let project = project("sales", "[access]\nvisibility = \"public\"\n");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    hub.assert_failed(&ended, ErrorCode::InstanceExitedAtStart, Phase::Start)
        .await;
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.active_version_id, None);
    assert_eq!(stored.visibility, Visibility::Private);
    assert!(hub.deployer.wanted_spec(space.id).await.unwrap().is_none());
    assert!(hub.instances(space.id, InstanceState::Ready).is_empty());
    // The next attempt is version 1 and applies `[access]`.
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    assert_eq!(hub.active_version(space.id).await.number, 1);
    assert_eq!(hub.reload(space.id).await.visibility, Visibility::Public);
}

/// The refusal a Hub gives where no space may be public (C50).
fn no_public_here() -> openseat_deploy::PublicCheck {
    std::sync::Arc::new(|| {
        Err(Error::new(
            ErrorCode::IsolationProtectionMissing,
            "public spaces are not available here",
        ))
    })
}

/// A first deployment whose project file asks for `public` asks the Hub
/// first: where the Hub refuses, the deployment fails in its plan phase,
/// before anything is built, and the space stays private. A later
/// deployment, which applies no `[access]`, is not asked about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_deployment_makes_its_space_public_only_where_the_hub_allows_it() {
    let hub = Hub::new().await;
    hub.deployer.set_public_check(no_public_here());
    let space = hub.space("sales").await;
    let public = project("sales", "[access]\nvisibility = \"public\"\n");
    let begun = hub.begin(space.id, &fastapi_files(&public, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::IsolationProtectionMissing, Phase::Plan)
        .await;
    assert!(error.message.contains("openseat.toml"), "{}", error.message);
    assert!(
        error
            .message
            .contains("public spaces are not available here"),
        "{}",
        error.message
    );
    assert_eq!(hub.backend.prepares_begun(), 0);
    assert_eq!(hub.starts(), 0);
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.visibility, Visibility::Private);
    assert_eq!(stored.active_version_id, None);
    // `all_users` is not public: it deploys.
    let all_users = project("sales", "[access]\nvisibility = \"all_users\"\n");
    hub.deploy(space.id, &fastapi_files(&all_users, MAIN_PY))
        .await;
    assert_eq!(hub.reload(space.id).await.visibility, Visibility::AllUsers);
    // Not the first deployment: `[access]` is ignored, nothing is asked.
    hub.deploy(space.id, &fastapi_files(&public, MAIN_V2)).await;
    assert_eq!(hub.reload(space.id).await.visibility, Visibility::AllUsers);
}

/// The check of `public` spaces is asked again when the deployment
/// becomes active (C50): a protection found missing while it was built
/// keeps the space from becoming public. The deployment still succeeds,
/// and its log says why the visibility was not applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protection_found_missing_during_the_build_keeps_the_space_from_becoming_public() {
    let hub = Hub::new().await;
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = asked.clone();
    // The plan asks first and is let through; the activation is refused.
    hub.deployer.set_public_check(std::sync::Arc::new(move || {
        if counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::IsolationProtectionMissing,
                "public spaces are not available here",
            ))
        }
    }));
    let space = hub.space("sales").await;
    let public = project("sales", "[access]\nvisibility = \"public\"\n");
    let begun = hub.begin(space.id, &fastapi_files(&public, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Succeeded, "{ended:?}");
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.visibility, Visibility::Private);
    assert!(stored.active_version_id.is_some());
    let lines = hub.log_lines(begun.id);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("was not applied")
                && l.contains("public spaces are not available here")),
        "{lines:?}"
    );
}

/// A deployer that was given no check of `public` spaces makes none
/// public (C50): the Hub always gives its deployer one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployer_without_a_check_of_public_spaces_makes_none_public() {
    let hub = Hub::without_public_check().await;
    assert!(!hub.deployer.has_public_check());
    let space = hub.space("sales").await;
    let public = project("sales", "[access]\nvisibility = \"public\"\n");
    let begun = hub.begin(space.id, &fastapi_files(&public, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::IsolationProtectionMissing, Phase::Plan)
        .await;
    assert!(
        error.message.contains("no check of public spaces"),
        "{}",
        error.message
    );
    assert_eq!(hub.reload(space.id).await.visibility, Visibility::Private);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_without_a_required_protection_fails_before_anything_is_built_on_it() {
    let first = Hub::new().await;
    first
        .backend
        .require(&[openseat_exec::Protection::FsIsolation]);
    let hub = Hub::on(first.host.clone(), config());
    let space = hub.space("sales").await;
    hub.fake.set_capabilities(Capabilities::uniform(
        "fake",
        &Established::missing("the helper is not running"),
    ));
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(
            &ended,
            ErrorCode::IsolationProtectionMissing,
            Phase::Restore,
        )
        .await;
    assert!(error.message.contains("fs_isolation"), "{}", error.message);
    assert!(error.message.contains("`default`"), "{}", error.message);
    // Nothing is built on such a backend either.
    assert_eq!(hub.backend.prepares_begun(), 0);
    assert_eq!(hub.starts(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_that_takes_too_long_is_given_up() {
    let mut config = config();
    config.timeouts.restore = Duration::from_secs(30);
    let hub = Hub::with(config).await;
    let (space, first) = deployed(&hub, "sales").await;
    hub.backend.hold_prepare(true);
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    // The time limit runs from the moment the build is asked for.
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() == 2
    })
    .await;
    hub.clock.advance(Duration::from_secs(29));
    for _ in 0..20 {
        hub.breathe().await;
    }
    assert_eq!(
        hub.deployment(begun.id).await.state,
        DeploymentState::Restoring
    );
    hub.clock.advance(Duration::from_secs(2));
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::RestoreTimeout, Phase::Restore)
        .await;
    // The wait for a build's turn is part of that time, and is said.
    for part in [
        "longer than 30s",
        "the wait for a build's turn",
        "`builds.concurrent`",
        "`builds.timeout`",
    ] {
        assert!(
            error.message.to_lowercase().contains(part),
            "{}",
            error.message
        );
    }
    hub.assert_serving(space.id, &first).await;
}

/// A secret whose key is lost, as in a database that was copied without its
/// keys, ends the deployment before the build, and the old version serves on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_that_does_not_open_is_said_before_the_build() {
    use openseat_store::repo::{AccessRepo, IntegrationRepo};
    let hub = Hub::new().await;
    let (space, _) = deployed(&hub, "sales").await;
    let set = hub
        .deployer
        .set_secret(space.id, hub.user, "API_KEY", "never shown", false)
        .await
        .unwrap();
    hub.succeeded(&set).await;
    let version = hub.active_version(space.id).await;
    let secret = hub.store.list_secrets(space.id).await.unwrap().remove(0);
    assert!(
        hub.store
            .reseal_secret(
                space.id,
                "API_KEY",
                &secret.key_id,
                "77",
                &secret.ciphertext
            )
            .await
            .unwrap()
    );
    let built = hub.backend.prepares_begun();
    let project = project("sales", "");
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_V2)).await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(&ended, ErrorCode::StorageDatabaseUnavailable, Phase::Plan)
        .await;
    for part in ["`API_KEY`", "id `77`", "set the secret again"] {
        assert!(error.message.contains(part), "{part}: {}", error.message);
    }
    assert!(!error.message.contains("never shown"));
    assert_eq!(hub.backend.prepares_begun(), built, "nothing is built");
    hub.assert_serving(space.id, &version).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_streamlit_deployment_finds_its_launch_script_in_the_environment() {
    let hub = Hub::new().await;
    let (space, _) = hub
        .deployer
        .ensure_space(&"board".parse().unwrap(), "streamlit", None, None, hub.user)
        .await
        .unwrap();
    let project = "schema_version = 1\n[space]\nname = \"board\"\ntype = \"streamlit\"\n";
    let lock = "version = 1\nrequires-python = \">=3.11\"\n\n[[package]]\nname = \"streamlit\"\nversion = \"1.67.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    hub.deploy(
        space.id,
        &[
            ("openseat.toml", project),
            ("app.py", "import streamlit\n"),
            ("uv.lock", lock),
        ],
    )
    .await;
    let ready = hub.instances(space.id, InstanceState::Ready);
    let spec = hub.spec_of(&ready[0]);
    // The command is `<env>/bin/python <env>/openseat/run-streamlit.py
    // app.py <socket>`, and the script it names exists.
    assert_eq!(spec.command[2], "app.py");
    assert_eq!(
        spec.command[3],
        hub.layout.instance_socket(&ready[0]).to_string_lossy()
    );
    let script = std::path::Path::new(&spec.command[1]);
    assert!(script.starts_with(&spec.env_path), "{script:?}");
    assert_eq!(
        std::fs::read_to_string(script).unwrap(),
        openseat_content::RUN_STREAMLIT.text
    );
}

/// [C139(1)] A deployment reads the placement row of a space and makes
/// one only when there is none: it never writes a minimum. A space with
/// a minimum of 3, deployed twice, still has it (the number is raised by the
/// activation, from 5.2c2 on, and the minimum is left as it was), and
/// `below_minimum` still reports it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deploying_a_space_twice_leaves_its_minimum_as_it_was() {
    use openseat_store::repo::PlacementRepo;
    let hub = Hub::new().await;
    if hub.postgres_only("deploying_a_space_twice_leaves_its_minimum_as_it_was") {
        return;
    }
    hub.deployer.number_specs();
    let (space, first) = deployed(&hub, "sales").await;
    let _ = first;
    // The row exists since the first spec, with the number it has; the
    // minimum is written as 5.2c2 will write it.
    let wanted = hub.store.wanted_of(&[space.id]).await.unwrap()[0].1;
    assert_eq!(
        hub.store.declare_place(space.id, wanted, 3).await.unwrap(),
        wanted
    );
    let row = hub.store.placement_of(space.id).await.unwrap().unwrap();
    assert_eq!(row.minimum, 3);

    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_V2))
        .await;
    hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
    let again = hub.store.placement_of(space.id).await.unwrap().unwrap();
    assert_eq!(again.minimum, 3, "a deployment wrote the minimum");
    // The activation of the new version raised the number, in its own
    // transaction (5.2c2): the nodes converge to it. The minimum stays.
    assert!(
        again.wanted > row.wanted,
        "the activation of a version raises the number"
    );
    let below = hub.store.below_minimum().await.unwrap();
    assert!(below.iter().any(|b| b.space == space.id), "{below:?}");
}

/// [C126(1), C144(2)] The deployer reads the `wanted` number before the
/// settings. A write between the two reads leaves the spec with the old
/// number and the new settings, never the new number with the old
/// settings, which nothing would move. The test lets the first read go,
/// writes a change of settings while the second is held, and checks that
/// a spec with the stored number has the settings the store holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_between_the_number_and_the_settings_never_leaves_old_settings_with_the_new_number()
{
    use openseat_store::repo::{IntegrationRepo, PlacementRepo};
    let hub = Hub::new().await;
    hub.deployer.number_specs();
    let (space, _first) = deployed(&hub, "sales").await;
    let before = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
    hub.store.hold("make_place", 1);
    hub.store.hold("space", 1);
    let reader = {
        let deployer = hub.deployer.clone();
        let id = space.id;
        tokio::spawn(async move { deployer.wanted_spec(id).await })
    };
    // Whichever read comes first is let go; the other is held after it.
    let (first, second) = loop {
        if hub.store.held("make_place") > 0 {
            break ("make_place", "space");
        }
        if hub.store.held("space") > 0 {
            break ("space", "make_place");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    hub.store.let_go(first);
    while hub.store.held(second) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The write that another node makes in between.
    let mut next = hub.store.space(space.id).await.unwrap().unwrap();
    // A key that enters the hash of the spec (the launch environment).
    next.settings
        .launch
        .env
        .insert("BETWEEN".to_string(), "1".to_string());
    hub.store
        .update_title_settings_and_self_access(&next, None)
        .await
        .unwrap();
    hub.store.let_go(second);
    let spec = reader.await.unwrap().unwrap().unwrap();
    let stored = hub.store.wanted_of(&[space.id]).await.unwrap()[0].1;
    assert!(stored > before.wanted, "the write raised the number");
    let current = hub.deployer.wanted_spec(space.id).await.unwrap().unwrap();
    assert_ne!(
        spec.spec_hash, before.spec_hash,
        "the key written between the reads enters the hash"
    );
    if spec.wanted == stored {
        assert_eq!(
            spec.spec_hash, current.spec_hash,
            "a spec with the stored number has the stored settings"
        );
    }
    assert_eq!(first, "make_place", "the number is read first");
}
