//! The callers of C41 (stage 5, piece 5.1-C2): a write that commits and
//! whose answer is lost (`Unavailable`) is found again by reading, and
//! treated as this process's own. The test store commits each armed write
//! and then answers `Unavailable`, as a database does whose answer to
//! `COMMIT` is lost.

mod common;

use common::*;
use openseat_exec::fake::RunBehaviour;
use openseat_store::model::{DeploymentState, Space};
use openseat_store::repo::{DeploymentRepo, RunRepo, SpaceRepo, UserRepo};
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

/// [G2, stage 5 C57(4)] The housekeeping ends a deployment that nothing
/// drives by what is active: one whose version is active, left unfinished
/// because its last write did not get through, is recorded as succeeded
/// with a note; one that activated nothing is failed as interrupted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_housekeeping_ends_an_undriven_deployment_by_what_is_active() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    let first = hub
        .deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let second = hub
        .deploy(space.id, &fastapi_files(&project, "# second version\n"))
        .await;
    assert_eq!(second.state, DeploymentState::Succeeded);
    // Both as their driver left them when the database went away right
    // after the activation: unfinished. The second's version is active.
    for done in [&first, &second] {
        let mut row = hub.store.deployment(done.id).await.unwrap().unwrap();
        let expected = row.state;
        row.state = DeploymentState::Activating;
        row.finished_at = None;
        hub.store.update_deployment(&row, expected).await.unwrap();
    }
    let ended = hub.deployer.release_undriven_locks().await.unwrap();
    assert_eq!(ended, 2);
    let first = hub.store.deployment(first.id).await.unwrap().unwrap();
    assert_eq!(first.state, DeploymentState::Failed, "{first:?}");
    assert_eq!(
        first.error_code,
        Some(openseat_types::error::ErrorCode::DeployInterrupted)
    );
    let second = hub.store.deployment(second.id).await.unwrap().unwrap();
    assert_eq!(second.state, DeploymentState::Succeeded, "{second:?}");
    assert_eq!(second.error_code, None);
    assert!(second.finished_at.is_some());
    // Nothing is left unfinished, and the space takes the next one.
    assert!(
        hub.store
            .list_unfinished_deployments()
            .await
            .unwrap()
            .is_empty()
    );
    let next = hub
        .deploy(space.id, &fastapi_files(&project, "# third version\n"))
        .await;
    assert_eq!(next.state, DeploymentState::Succeeded);
}

/// A deployment whose version is active, left unfinished by its driver
/// and with a log that has no result: what the driver left when the
/// Hub was cut right after the activation.
async fn active_and_unended(hub: &Hub) -> openseat_types::id::DeploymentId {
    let space = hub.space("sales").await;
    let project = project("sales", "");
    let done = hub
        .deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    let mut row = hub.store.deployment(done.id).await.unwrap().unwrap();
    row.state = DeploymentState::Activating;
    row.finished_at = None;
    hub.store
        .update_deployment(&row, DeploymentState::Succeeded)
        .await
        .unwrap();
    let path = hub.deployer.logs().path(done.id);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    assert!(lines.pop().unwrap().contains("\"event\":\"result\""));
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    done.id
}

/// The events `deployment.succeeded` of the deployment `id` that the
/// database holds.
async fn stored_successes_of(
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
            event.kind == "deployment.succeeded" && event.detail["deployment"] == id.to_string()
        })
        .collect()
}

fn ends_with_result(hub: &Hub, id: openseat_types::id::DeploymentId) -> bool {
    std::fs::read_to_string(hub.deployer.logs().path(id))
        .unwrap()
        .lines()
        .last()
        .is_some_and(|line| line.contains("\"event\":\"result\""))
}

/// [C130(6), C127] A late success whose log does not take the mark: no
/// event is written, and the end stays owed. The next start writes the
/// whole end: the note, the mark, the event, which says `written_late`,
/// and the result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_success_whose_mark_the_log_does_not_take_writes_no_event() {
    use openseat_deploy::deploy_log::END_BEGUN;
    let hub = Hub::new().await;
    let id = active_and_unended(&hub).await;
    // The note, and then no more.
    hub.deployer.logs().open(id).await.unwrap().refuse_after(1);
    assert_eq!(hub.deployer.release_undriven_locks().await.unwrap(), 1);
    let row = hub.store.deployment(id).await.unwrap().unwrap();
    assert_eq!(row.state, DeploymentState::Succeeded);
    assert_eq!(stored_successes_of(&hub, id).await, vec![], "an event");
    assert!(!ends_with_result(&hub, id));
    // Not again in this start.
    assert_eq!(hub.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(stored_successes_of(&hub, id).await, vec![]);

    let next = Hub::on(hub.host.clone(), config());
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![id]);
    let events = stored_successes_of(&next, id).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].detail["written_late"], true);
    assert!(ends_with_result(&next, id));
    let text = std::fs::read_to_string(next.deployer.logs().path(id)).unwrap();
    assert_eq!(text.matches(END_BEGUN).count(), 1, "{text}");
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(stored_successes_of(&next, id).await.len(), 1);
}

/// [C130(6), C125(2)] A late success whose log takes the note and the
/// mark and not the result: the event is stored, the end stays owed.
/// The next start finds the log on its mark and the event stored, and
/// writes the result only: no second event, no second note.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_success_whose_result_the_log_does_not_take_gets_it_at_the_next_start() {
    let hub = Hub::new().await;
    let id = active_and_unended(&hub).await;
    hub.deployer.logs().open(id).await.unwrap().refuse_after(2);
    assert_eq!(hub.deployer.release_undriven_locks().await.unwrap(), 1);
    let events = stored_successes_of(&hub, id).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(!ends_with_result(&hub, id));
    assert_eq!(hub.deployer.recover().await.unwrap().ends, vec![]);
    let lines = std::fs::read_to_string(hub.deployer.logs().path(id))
        .unwrap()
        .lines()
        .count();

    let next = Hub::on(hub.host.clone(), config());
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![id]);
    assert_eq!(stored_successes_of(&next, id).await, events);
    assert!(ends_with_result(&next, id));
    let now = std::fs::read_to_string(next.deployer.logs().path(id))
        .unwrap()
        .lines()
        .count();
    assert_eq!(now, lines + 1, "only the result is added");
    let result = next.deployer.logs().result(id).unwrap();
    assert!(result.error.is_none(), "{result:?}");
}

/// [C130(6), C134(3)] A late success whose mark lands in the log and whose
/// event insert answers an error: the end stays owed. The next start finds
/// the log on its mark, writes the one event that the database holds once,
/// and the result, and no second event.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_success_whose_mark_lands_and_whose_event_insert_fails_ends_with_one_event_and_one_result()
 {
    use openseat_deploy::deploy_log::END_BEGUN;
    let hub = Hub::new().await;
    let id = active_and_unended(&hub).await;
    hub.store.arm("insert_end_event", 1);
    assert_eq!(hub.deployer.release_undriven_locks().await.unwrap(), 1);
    assert_eq!(
        hub.store.fired("insert_end_event"),
        1,
        "the insert did not fail"
    );
    assert!(
        !ends_with_result(&hub, id),
        "the result waits for the event"
    );
    let text = std::fs::read_to_string(hub.deployer.logs().path(id)).unwrap();
    assert_eq!(
        text.matches(END_BEGUN).count(),
        1,
        "the mark landed: {text}"
    );
    assert_eq!(hub.deployer.recover().await.unwrap().ends, vec![]);

    let next = Hub::on(hub.host.clone(), config());
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![id]);
    let events = stored_successes_of(&next, id).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(ends_with_result(&next, id));
    let text = std::fs::read_to_string(next.deployer.logs().path(id)).unwrap();
    assert_eq!(text.matches(END_BEGUN).count(), 1, "{text}");
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
    assert_eq!(stored_successes_of(&next, id).await.len(), 1);
}

/// [C134(2)] A log that goes away between the look at it and the lock on
/// it is not written to without a lock: the look is made again, and the
/// file that receives the end is the one that is locked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_log_removed_before_its_lock_is_not_appended_to_without_the_lock() {
    let hub = Hub::new().await;
    let id = active_and_unended(&hub).await;
    hub.deployer.logs().remove_before_lock(id);
    assert_eq!(hub.deployer.release_undriven_locks().await.unwrap(), 1);
    assert!(ends_with_result(&hub, id), "the end is written");
    assert_eq!(
        hub.deployer.logs().locks_taken(id),
        1,
        "the end was written to a file that no lock held"
    );
    assert_eq!(stored_successes_of(&hub, id).await.len(), 1);
    assert_eq!(hub.deployer.recover().await.unwrap().ends, vec![]);
}

/// [C137(2)] A start that makes the log file, and finds it gone again at
/// the lock, does not append without the lock either: the look is made
/// again, and the file that receives the end is the one that is locked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_log_made_by_a_start_and_removed_before_its_lock_is_not_appended_to_without_it() {
    let hub = Hub::new().await;
    let id = active_and_unended(&hub).await;
    // No log is here: the start makes it.
    std::fs::remove_file(hub.deployer.logs().path(id)).unwrap();
    hub.deployer.logs().remove_before_lock(id);
    assert_eq!(hub.deployer.release_undriven_locks().await.unwrap(), 1);
    assert!(ends_with_result(&hub, id), "the end is written");
    assert_eq!(
        hub.deployer.logs().locks_taken(id),
        1,
        "the end was written to a file that no lock held"
    );
    assert_eq!(stored_successes_of(&hub, id).await.len(), 1);
    assert_eq!(hub.deployer.recover().await.unwrap().ends, vec![]);
}

/// [C135(2)] A note of a result that cannot be read as a note does not stop
/// the end of its deployment at every start: it is removed, and the end is
/// written as for a deployment that has no note.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_that_cannot_be_read_is_removed_and_the_end_is_written_without_it() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    let done = hub
        .deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    let id = done.id;
    // The result is not in the log, and a note that is a part of one is.
    let path = hub.deployer.logs().path(id);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    assert!(lines.pop().unwrap().contains("\"event\":\"result\""));
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    let note = hub.deployer.logs().note_path(id);
    std::fs::create_dir_all(note.parent().unwrap()).unwrap();
    std::fs::write(&note, b"{\"state\":\"succ").unwrap();
    assert!(!ends_with_result(&hub, id));

    let next = Hub::on(hub.host.clone(), config());
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![id]);
    assert!(ends_with_result(&next, id));
    assert!(!note.exists(), "the note that is none is removed");
    assert_eq!(next.deployer.recover().await.unwrap().ends, vec![]);
}

/// [G6, stage 5 C57(4)] An activation that landed although its answer
/// said otherwise is found by the next attempt's read, and is not sent a
/// second time: no job's refresh runs are made twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_activation_that_landed_is_found_before_another_is_tried() {
    let hub = Hub::new().await;
    let space = document(&hub, "report").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    deploy_document(&hub, &space, "# One\n").await;
    let calls = hub.store.calls("activate_job_version_with");
    hub.store.arm_conflict("activate_job_version_with", 1);
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    let files = document_files(space.name.as_str(), "# Two\n");
    let files: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
    let second = tokio::time::timeout(WITHIN, hub.deploy(space.id, &files))
        .await
        .expect("the deployment ends");
    assert_eq!(second.state, DeploymentState::Succeeded, "{second:?}");
    assert_eq!(hub.store.fired("activate_job_version_with"), 1);
    assert_eq!(
        hub.store.calls("activate_job_version_with") - calls,
        1,
        "the activation was sent again"
    );
    let stored = hub.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(stored.active_version_id, second.version_id);
}

async fn operator(hub: &Hub) -> openseat_types::id::UserId {
    let user = openseat_store::model::User {
        id: openseat_types::id::UserId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        name: "operator".into(),
        email: None,
        role: openseat_store::model::ServerRole::Admin,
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

/// [M-4, stage 5 C57(7)] A script's move to another backend whose
/// activation committed with its answer lost: it is recognised by the
/// space's active version alone, since a job's backend record follows its
/// activation, and is not activated a second time; the space ends on its
/// new backend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moving_script_whose_activation_answers_unavailable_moves_once() {
    use openseat_types::api::rebuilds::{RebuildRequest, RebuildSpaceState, RebuildState};
    let (hub, b) = Hub::with_backends_a_and_b().await;
    hub.fake.share_moving_with(&b.fake);
    let admin = operator(&hub).await;
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(
            &"nightly".parse().unwrap(),
            "script-bash",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    let project = "schema_version = 1\n\n[space]\nname = \"nightly\"\ntype = \"script-bash\"\n";
    hub.deploy(
        space.id,
        &[("openseat.toml", project), ("main.sh", "echo hello\n")],
    )
    .await;
    assert_eq!(hub.reload(space.id).await.backend.as_deref(), Some("a"));
    let calls = hub.store.calls("activate_job_version_with");
    hub.store.arm("activate_job_version_with", 1);
    let rebuild = hub
        .deployer
        .start_rebuild(
            admin,
            RebuildRequest {
                spaces: vec!["nightly".parse().unwrap()],
                to_backend: Some("b".into()),
                ..RebuildRequest::default()
            },
            &|_| true,
            &|_| true,
            &|_| true,
        )
        .await
        .unwrap();
    let mut done = None;
    for _ in 0..4000 {
        let now = hub.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
        if now.state != RebuildState::Running
            && now.spaces.iter().all(|s| {
                !matches!(
                    s.state,
                    RebuildSpaceState::Waiting | RebuildSpaceState::Deploying
                )
            })
        {
            done = Some(now);
            break;
        }
        hub.breathe().await;
    }
    let done = done.expect("the move ends");
    assert_eq!(
        done.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{done:?}"
    );
    assert_eq!(hub.store.fired("activate_job_version_with"), 1);
    assert_eq!(
        hub.store.calls("activate_job_version_with") - calls,
        1,
        "the activation was sent again"
    );
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.backend.as_deref(), Some("b"));
}

/// [G5, stage 5 C57(3)] While the Hub may not work, no waiting run starts;
/// once it may, the run starts and ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_run_starts_while_the_hub_may_not_work() {
    let hub = Hub::new().await;
    let space = document(&hub, "report").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    deploy_document(&hub, &space, "# One\n").await;
    let open = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gate = std::sync::Arc::clone(&open);
    hub.deployer.gate_starts(std::sync::Arc::new(move || {
        gate.load(std::sync::atomic::Ordering::SeqCst)
    }));
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    for _ in 0..20 {
        hub.breathe().await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        hub.deployer.run(run.id).await.unwrap().state,
        RunState::Queued,
        "a run started while the Hub may not work"
    );
    open.store(true, std::sync::atomic::Ordering::SeqCst);
    // The runner looks again within a second of its clock.
    hub.until("the run to end", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.deployer.run(run.id).await.unwrap().state.is_terminal()
    })
    .await;
    let ended = hub.deployer.run(run.id).await.unwrap();
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
}
