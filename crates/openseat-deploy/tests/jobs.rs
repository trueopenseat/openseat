//! Jobs: runs of scripts, renders of documents, which output a space
//! serves, and what a failure leaves as it was.

mod common;

use common::*;
use openseat_deploy::{DeployConfig, RunLimits};
use openseat_dispatch::DispatchOptions;
use openseat_exec::fake::{Call, FakeOutput, RunBehaviour};
use openseat_store::model::{ChangeState, DeploymentState, Output, Run, Space, SpaceKind};
use openseat_store::repo::{BackendRepo, DeploymentRepo, RunRepo};
use openseat_types::api::backends::BackendState;
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::api::spaces::SpaceState;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{RunId, SpaceId};
use openseat_types::ports::{OutputLocator, StaticContent};
use openseat_types::spec::{RunEnd, RunStatus};
use std::time::Duration;

fn with_runs(runs: RunLimits) -> DeployConfig {
    DeployConfig { runs, ..config() }
}

fn job_project(name: &str, content_type: &str, more: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"{content_type}\"\n\n{more}")
}

async fn job_space(hub: &Hub, name: &str, content_type: &str) -> Space {
    hub.deployer.start_runner();
    hub.deployer
        .ensure_space(&name.parse().unwrap(), content_type, None, None, hub.user)
        .await
        .unwrap()
        .0
}

/// A deployed `script-bash` space.
async fn script(hub: &Hub, name: &str, more: &str) -> Space {
    let space = job_space(hub, name, "script-bash").await;
    let project = job_project(name, "script-bash", more);
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    hub.reload(space.id).await
}

fn document_files<'a>(project: &'a str, text: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![("openseat.toml", project), ("report.qmd", text)]
}

/// Moves the clock by one look of the runner and lets the Hub work.
async fn tick(hub: &Hub) {
    hub.clock.advance(Duration::from_millis(500));
    hub.breathe().await;
}

/// Waits, while time passes, until the run is over.
async fn ended(hub: &Hub, id: RunId) -> Run {
    hub.run_ended(id).await
}

async fn until_running(hub: &Hub, id: RunId) -> Run {
    for _ in 0..4000 {
        let run = hub.deployer.run(id).await.unwrap();
        // The Hub that started the run asks how it is doing only once its
        // start is over, the second look at the backend's state included.
        // A test that stops that Hub now does not leave its start going on
        // beside the next Hub.
        if run.state == RunState::Running
            && hub.fake.running_runs().contains(&id)
            && hub.backend.looked_at(id)
        {
            return run;
        }
        assert!(!run.state.is_terminal(), "{run:?}");
        hub.breathe().await;
    }
    panic!("run {id} did not start");
}

/// The runs of a space, newest first, once there are `count` of them: a
/// retry is stored a moment after the run it follows has ended.
async fn runs_of(hub: &Hub, space: SpaceId, count: usize) -> Vec<Run> {
    hub.until("the runs to be stored", || async {
        hub.store.list_runs(space, None, 50).await.unwrap().len() >= count
    })
    .await;
    let runs = hub.store.list_runs(space, None, 50).await.unwrap();
    assert_eq!(runs.len(), count, "{runs:?}");
    runs
}

async fn request(hub: &Hub, space: SpaceId) -> Run {
    hub.deployer
        .request_run(space, Some(hub.user))
        .await
        .unwrap()
}

async fn refused(hub: &Hub, space: SpaceId) -> Error {
    hub.deployer
        .request_run(space, Some(hub.user))
        .await
        .unwrap_err()
}

fn served(hub: &Hub, space: SpaceId) -> StaticContent {
    hub.deployer.outputs().current(space, "")
}

/// The text of a file of the output the space serves.
fn page(hub: &Hub, space: SpaceId, name: &str) -> String {
    match served(hub, space) {
        StaticContent::Output(dir) => std::fs::read_to_string(dir.path.join(name)).unwrap(),
        other => panic!("the space serves no output: {other:?}"),
    }
}

async fn current(hub: &Hub, space: SpaceId) -> Option<Output> {
    hub.store.current_output(space, "").await.unwrap()
}

async fn state(hub: &Hub, space: SpaceId) -> SpaceState {
    let space = hub.reload(space).await;
    hub.deployer
        .job_status(&space)
        .await
        .unwrap()
        .unwrap()
        .state
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_is_deployed_without_a_run_and_runs_when_asked() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "nightly", "script-bash").await;
    assert_eq!(space.kind, SpaceKind::Job);
    assert_eq!(state(&hub, space.id).await, SpaceState::NotDeployed);
    assert_eq!(
        refused(&hub, space.id).await.code,
        ErrorCode::SpaceNotDeployed
    );

    let space = script(&hub, "nightly", "").await;
    let version = hub.active_version(space.id).await;
    assert!(version.plan.job().is_some());
    assert_eq!(version.environment_id, None);
    // Deploying a script runs nothing and starts no instance.
    assert!(hub.fake.run_specs().is_empty());
    assert_eq!(hub.starts(), 0);
    assert_eq!(state(&hub, space.id).await, SpaceState::NoOutput);
    assert_eq!(served(&hub, space.id), StaticContent::NoOutput);

    let run = request(&hub, space.id).await;
    assert_eq!(run.state, RunState::Queued);
    assert_eq!(run.trigger, RunTrigger::Api);
    assert_eq!(run.requested_by, Some(hub.user));
    assert_eq!(run.version_id, version.id);
    assert_eq!(run.version_number, version.number);
    let run = ended(&hub, run.id).await;
    assert_eq!(run.state, RunState::Succeeded, "{run:?}");
    assert_eq!(run.exit_code, Some(0));
    assert!(run.started_at.is_some() && run.finished_at.is_some());

    let specs = hub.fake.run_specs();
    assert_eq!(specs.len(), 1);
    let spec = &specs[0];
    assert_eq!(spec.run_id, run.id);
    assert_eq!(spec.command, ["/bin/bash", "./main.sh"]);
    assert_eq!(spec.env["HOME"], "/tmp/home");
    assert_eq!(spec.env["OPENSEAT_RUN"], run.id.to_string());
    assert_eq!(spec.env["OPENSEAT_SPACE"], "nightly");
    assert_eq!(spec.env_path, None);
    assert_eq!(spec.work_path, None);
    assert_eq!(spec.output_path, None);
    assert_eq!(
        spec.bundle_path,
        hub.layout.bundle(space.id, version.bundle_id)
    );
    assert_eq!(spec.workdir, spec.bundle_path);
    // A script has no output: the space serves none.
    assert_eq!(state(&hub, space.id).await, SpaceState::NoOutput);
    assert!(hub.store.list_outputs(space.id).await.unwrap().is_empty());
    // The run is gone from the backend: removed once its end is stored
    // (C128(5)), so a moment after the end can be read.
    hub.until("the run's removal", || async {
        !hub.fake.removed_runs().is_empty()
    })
    .await;
    assert_eq!(hub.fake.removed_runs(), vec![run.id]);
    assert!(hub.fake.running_runs().is_empty());

    let kinds = hub.events.kinds("run.");
    assert_eq!(kinds, ["run.queued", "run.started", "run.succeeded"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_has_no_runs() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    let space = hub.space("sales").await;
    assert_eq!(
        refused(&hub, space.id).await.code,
        ErrorCode::RequestInvalid
    );
    assert_eq!(served(&hub, space.id), StaticContent::NotAJob);
    assert_eq!(hub.deployer.job_status(&space).await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_run_says_how_it_failed() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;

    hub.fake.push_run_behaviour(RunBehaviour::fails(3));
    let run = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.reason, Some(ErrorCode::RunFailed));
    assert_eq!(run.exit_code, Some(3));
    assert!(run.message.unwrap().contains("code 3"));

    hub.fake.push_run_behaviour(RunBehaviour::Ends {
        end: RunEnd::TimedOut,
        exit_code: None,
        output: FakeOutput::Files(Vec::new()),
    });
    let run = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(run.state, RunState::TimedOut);
    assert_eq!(run.reason, Some(ErrorCode::RunTimedOut));
    assert!(run.message.unwrap().contains("run_timeout"));

    hub.fake.push_run_behaviour(RunBehaviour::Ends {
        end: RunEnd::OomKilled,
        exit_code: None,
        output: FakeOutput::Files(Vec::new()),
    });
    let run = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.reason, Some(ErrorCode::RunOomKilled));

    hub.fake.push_run_behaviour(RunBehaviour::Lost);
    let run = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(run.state, RunState::Lost);
    assert_eq!(run.reason, Some(ErrorCode::RunLost));

    hub.fake
        .push_run_behaviour(RunBehaviour::SetupFails("no such directory".into()));
    let run = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(run.state, RunState::Lost);
    assert!(run.message.unwrap().contains("no such directory"));

    hub.fake
        .push_run_behaviour(RunBehaviour::StartFails(Error::new(
            ErrorCode::StorageDatabaseUnavailable,
            "the helper does not answer",
        )));
    let run = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(run.state, RunState::Lost);
    assert!(run.message.unwrap().contains("the helper does not answer"));

    // Each of them is gone from the backend, and nothing is left going.
    assert!(hub.fake.running_runs().is_empty());
    assert_eq!(state(&hub, space.id).await, SpaceState::NoOutput);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_run_time_limit_and_the_limits_reach_the_backend() {
    let hub = Hub::new().await;
    let space = script(
        &hub,
        "nightly",
        "[job]\nrun_timeout = \"90s\"\n\n[resources]\nmemory = \"256MiB\"\n\n[launch.env]\nMODE = \"full\"\n",
    )
    .await;
    // The secret is stored by a change that works in the background; a
    // run asked for before that change has ended may start without it.
    let change = hub
        .deployer
        .set_secret(space.id, hub.user, "TOKEN", "s3cret", false)
        .await
        .unwrap();
    hub.succeeded(&change).await;
    ended(&hub, request(&hub, space.id).await.id).await;
    let spec = hub.fake.run_specs().pop().unwrap();
    assert_eq!(spec.timeout, openseat_types::units::Duration::from_secs(90));
    assert_eq!(spec.limits.memory.as_bytes(), 256 << 20);
    assert_eq!(spec.env["MODE"], "full");
    assert_eq!(spec.env["TOKEN"], "s3cret");
    assert!(!spec.loopback);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skip_refuses_a_second_run_while_one_is_active() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let first = request(&hub, space.id).await;
    // Refused while the first waits, and while it runs.
    let error = refused(&hub, space.id).await;
    assert_eq!(error.code, ErrorCode::RunAlreadyActive);
    assert_eq!(error.detail.unwrap()["run"], first.id.to_string());
    until_running(&hub, first.id).await;
    assert_eq!(state(&hub, space.id).await, SpaceState::Running);
    assert_eq!(
        refused(&hub, space.id).await.code,
        ErrorCode::RunAlreadyActive
    );

    assert!(hub.fake.end_run(first.id, RunEnd::Success, Some(0)));
    assert_eq!(ended(&hub, first.id).await.state, RunState::Succeeded);
    let second = request(&hub, space.id).await;
    until_running(&hub, second.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_runs_one_after_the_other_and_the_queue_has_an_end() {
    let hub = Hub::with(with_runs(RunLimits {
        queue: 2,
        ..RunLimits::default()
    }))
    .await;
    let space = script(&hub, "nightly", "[job]\nconcurrency = \"queue\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let first = request(&hub, space.id).await;
    until_running(&hub, first.id).await;
    let second = request(&hub, space.id).await;
    let third = request(&hub, space.id).await;
    let error = refused(&hub, space.id).await;
    assert_eq!(error.code, ErrorCode::RunQueueFull);
    assert!(error.message.contains("limits.run_queue"));
    for _ in 0..5 {
        tick(&hub).await;
    }
    // One at a time, though the server would allow four.
    assert_eq!(hub.fake.running_runs(), vec![first.id]);
    assert_eq!(
        hub.deployer.run(second.id).await.unwrap().state,
        RunState::Queued
    );

    hub.fake.end_run(first.id, RunEnd::Success, Some(0));
    ended(&hub, first.id).await;
    // In the order they were asked for.
    until_running(&hub, second.id).await;
    assert_eq!(
        hub.deployer.run(third.id).await.unwrap().state,
        RunState::Queued
    );
    hub.fake.end_run(second.id, RunEnd::Failed, Some(1));
    ended(&hub, second.id).await;
    until_running(&hub, third.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allow_runs_side_by_side_up_to_the_limit_of_a_space() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nconcurrency = \"allow\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let first = request(&hub, space.id).await;
    let second = request(&hub, space.id).await;
    let third = request(&hub, space.id).await;
    until_running(&hub, first.id).await;
    until_running(&hub, second.id).await;
    for _ in 0..5 {
        tick(&hub).await;
    }
    // `limits.runs_per_space` is 2.
    assert_eq!(hub.fake.running_runs().len(), 2);
    assert_eq!(
        hub.deployer.run(third.id).await.unwrap().state,
        RunState::Queued
    );
    hub.fake.end_run(second.id, RunEnd::Success, Some(0));
    ended(&hub, second.id).await;
    until_running(&hub, third.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spaces_take_turns_when_the_server_is_at_its_limit() {
    let hub = Hub::with(with_runs(RunLimits {
        concurrent: 1,
        ..RunLimits::default()
    }))
    .await;
    let busy = script(&hub, "busy", "[job]\nconcurrency = \"queue\"\n").await;
    let quiet = script(&hub, "quiet", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let first = request(&hub, busy.id).await;
    until_running(&hub, first.id).await;
    let more: Vec<Run> = vec![request(&hub, busy.id).await, request(&hub, busy.id).await];
    // Asked for last, and still not last to run.
    let other = request(&hub, quiet.id).await;
    for _ in 0..3 {
        tick(&hub).await;
    }
    assert_eq!(hub.fake.running_runs(), vec![first.id]);

    hub.fake.end_run(first.id, RunEnd::Success, Some(0));
    ended(&hub, first.id).await;
    until_running(&hub, other.id).await;
    assert_eq!(hub.fake.running_runs(), vec![other.id]);
    hub.fake.end_run(other.id, RunEnd::Success, Some(0));
    ended(&hub, other.id).await;
    until_running(&hub, more[0].id).await;
    hub.fake.end_run(more[0].id, RunEnd::Success, Some(0));
    ended(&hub, more[0].id).await;
    until_running(&hub, more[1].id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_counts_as_one_instance_against_the_host_budget_and_waits_for_room() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    // Every place of the host's budget is taken, as instances take them.
    let mut held = Vec::new();
    while let Some(reservation) = hub.dispatcher.reserve_run(common::DEFAULT, 0) {
        held.push(reservation);
        assert!(held.len() < 100_000, "the budget has no end");
    }
    let waiting = request(&hub, space.id).await;
    for _ in 0..20 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.deployer.run(waiting.id).await.unwrap().state,
        RunState::Queued
    );
    assert!(hub.fake.running_runs().is_empty());

    // One place is freed: the run takes it and starts.
    drop(held.pop());
    for _ in 0..4000 {
        if hub.fake.running_runs().contains(&waiting.id) {
            break;
        }
        tick(&hub).await;
    }
    until_running(&hub, waiting.id).await;
    // While it runs, it holds that place.
    assert!(hub.dispatcher.reserve_run(common::DEFAULT, 0).is_none());
    hub.fake.end_run(waiting.id, RunEnd::Success, Some(0));
    assert_eq!(ended(&hub, waiting.id).await.state, RunState::Succeeded);
    // And gives it back when it is over.
    hub.until("the run's place to be given back", || async {
        hub.dispatcher.reserve_run(common::DEFAULT, 0).is_some()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_run_is_retried_after_a_wait_that_doubles() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 2\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::fails(1));
    let first = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(first.state, RunState::Failed);
    // The retry is stored with the end, and waits from it.
    let failed_at = first.finished_at.unwrap();

    let runs = runs_of(&hub, space.id, 2).await;
    let retry = runs[0].clone();
    assert_eq!(retry.trigger, RunTrigger::Retry);
    assert_eq!(retry.retry_of, Some(first.id));
    assert_eq!(retry.attempt, 2);
    assert_eq!(retry.state, RunState::Queued);
    assert_eq!(retry.version_id, first.version_id);
    assert_eq!(retry.not_before, Some(failed_at + 30_000));
    // A run that waits to be retried counts as active.
    assert_eq!(
        refused(&hub, space.id).await.code,
        ErrorCode::RunAlreadyActive
    );

    // Not before its time: two seconds before it. The clock is moved to
    // that moment, not by 28 seconds: while the test waited for the end
    // of the first run it went on, half a second for each look, and on a
    // slow machine by more than the two seconds left over.
    let passed = hub.now() - failed_at;
    assert!(passed < 28_000, "the clock went on by {passed} ms");
    hub.clock.advance(Duration::from_millis(
        u64::try_from(28_000 - passed).unwrap(),
    ));
    for _ in 0..5 {
        hub.breathe().await;
    }
    assert_eq!(
        hub.deployer.run(retry.id).await.unwrap().state,
        RunState::Queued
    );
    let second = ended(&hub, retry.id).await;
    assert_eq!(second.state, RunState::Failed);
    let failed_at = second.finished_at.unwrap();

    let runs = runs_of(&hub, space.id, 3).await;
    let last = runs[0].clone();
    assert_eq!(last.attempt, 3);
    assert_eq!(last.retry_of, Some(second.id));
    assert_eq!(last.not_before, Some(failed_at + 60_000));
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    hub.clock.advance(Duration::from_secs(60));
    let last = ended(&hub, last.id).await;
    assert_eq!(last.state, RunState::Succeeded);
    // It succeeded: no further attempt.
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        3
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_end_and_some_ends_are_never_retried() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 1\n").await;
    // Out of attempts: the first and one retry.
    hub.fake.set_run_behaviour(RunBehaviour::fails(1));
    let first = ended(&hub, request(&hub, space.id).await.id).await;
    let retry = runs_of(&hub, space.id, 2).await[0].clone();
    assert_eq!(retry.retry_of, Some(first.id));
    hub.clock.advance(Duration::from_secs(30));
    ended(&hub, retry.id).await;
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        2
    );

    // A run that took too long is not tried again.
    hub.fake.set_run_behaviour(RunBehaviour::Ends {
        end: RunEnd::TimedOut,
        exit_code: None,
        output: FakeOutput::Files(Vec::new()),
    });
    ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        3
    );

    // Nor one that was cancelled.
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let run = request(&hub, space.id).await;
    until_running(&hub, run.id).await;
    hub.deployer
        .cancel_run(run.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(ended(&hub, run.id).await.state, RunState::Cancelled);
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        4
    );

    // A lost run is.
    hub.fake.set_run_behaviour(RunBehaviour::Lost);
    let lost = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(lost.state, RunState::Lost);
    let retry = runs_of(&hub, space.id, 6).await[0].clone();
    assert_eq!(retry.retry_of, Some(lost.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_is_cancelled_while_it_waits_and_while_it_runs() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nconcurrency = \"queue\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    let waiting = request(&hub, space.id).await;

    let cancelled = hub
        .deployer
        .cancel_run(waiting.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert_eq!(cancelled.reason, Some(ErrorCode::RunCancelled));
    assert_eq!(cancelled.started_at, None);
    // It never reached the backend.
    assert_eq!(hub.fake.run_specs().len(), 1);

    let marked = hub
        .deployer
        .cancel_run(going.id, Some(hub.user))
        .await
        .unwrap();
    // Still going until its processes are gone.
    assert_eq!(marked.state, RunState::Running);
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Cancelled);
    assert_eq!(run.reason, Some(ErrorCode::RunCancelled));
    assert!(
        hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::StopRun { run } if *run == going.id))
    );
    assert!(hub.fake.running_runs().is_empty());
    // Cancelling again changes nothing.
    let again = hub.deployer.cancel_run(going.id, None).await.unwrap();
    assert_eq!(again.state, RunState::Cancelled);
    assert_eq!(
        hub.deployer
            .cancel_run(RunId::new(), None)
            .await
            .unwrap_err()
            .code,
        ErrorCode::RequestNotFound
    );
}

/// M3 of the second review: a run is recorded as running, with its unit's
/// id, before the backend is asked to start it. A cancellation in between
/// finds no unit to stop; the run is stopped once its unit exists, whether
/// it was started through the API or by the space itself (`self`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_cancelled_before_its_unit_exists_is_stopped_once_it_does() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    for trigger in [RunTrigger::Api, RunTrigger::SelfAccess] {
        hub.fake.hold_run_starts(true);
        let run = hub
            .deployer
            .request_run_by(space.id, Some(hub.user), trigger)
            .await
            .unwrap();
        hub.until("the run to be recorded as running", || async {
            let row = hub.deployer.run(run.id).await.unwrap();
            row.state == RunState::Running && row.instance_id.is_some()
        })
        .await;
        // The run's task is in the held start: a cancel that came before
        // its look at the row would end the run with no start asked.
        hub.until("the held start to be reached", || async {
            hub.fake.run_starts_held() == 1
        })
        .await;
        assert!(hub.fake.running_runs().is_empty());
        let marked = hub
            .deployer
            .cancel_run(run.id, Some(hub.user))
            .await
            .unwrap();
        assert_eq!(marked.state, RunState::Running, "{marked:?}");
        // The stop asked for now finds nothing.
        hub.until("the stop to be asked for", || async {
            hub.fake
                .calls()
                .iter()
                .any(|call| matches!(call, Call::StopRun { run: id } if *id == run.id))
        })
        .await;
        hub.fake.hold_run_starts(false);
        let ended = ended(&hub, run.id).await;
        assert_eq!(ended.trigger, trigger);
        assert_eq!(ended.state, RunState::Cancelled, "{ended:?}");
        assert!(hub.fake.running_runs().is_empty());
    }
}

/// A run cancelled while its start is under way, whose start then fails,
/// ends cancelled and is not tried again, whatever `retries` says.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_run_whose_start_fails_is_cancelled_and_not_retried() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 2\n").await;
    hub.fake.hold_run_starts(true);
    let run = request(&hub, space.id).await;
    hub.until("the run to be recorded as running", || async {
        let row = hub.deployer.run(run.id).await.unwrap();
        row.state == RunState::Running && row.instance_id.is_some()
    })
    .await;
    hub.deployer
        .cancel_run(run.id, Some(hub.user))
        .await
        .unwrap();
    hub.fake
        .set_run_behaviour(RunBehaviour::StartFails(Error::new(
            ErrorCode::RunLost,
            "the helper did not answer",
        )));
    hub.fake.hold_run_starts(false);
    let ended = ended(&hub, run.id).await;
    assert_eq!(ended.state, RunState::Cancelled, "{ended:?}");
    assert_eq!(ended.reason, Some(ErrorCode::RunCancelled));
    for _ in 0..20 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1,
        "a cancelled run is not tried again"
    );
}

/// A run cancelled after the Hub saw it end, but before its end was
/// stored, ends cancelled and publishes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_cancelled_while_its_end_is_recorded_ends_cancelled_and_publishes_nothing() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "[job]\nretries = 2\n");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let first = current(&hub, space.id).await.unwrap();

    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    hub.fake.hold_run_finishes(true);
    let run = request(&hub, space.id).await;
    hub.until("the run's end to be read", || async {
        hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::FinishRun { run: id, .. } if *id == run.id))
    })
    .await;
    let marked = hub
        .deployer
        .cancel_run(run.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(marked.state, RunState::Running);
    hub.fake.hold_run_finishes(false);
    let ended = ended(&hub, run.id).await;
    assert_eq!(ended.state, RunState::Cancelled, "{ended:?}");
    assert_eq!(ended.reason, Some(ErrorCode::RunCancelled));
    assert_eq!(current(&hub, space.id).await.unwrap().id, first.id);
    assert_eq!(page(&hub, space.id, "index.html"), "one");
    for _ in 0..20 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        2,
        "a cancelled run is not tried again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_writes_more_than_the_limit_to_its_log_is_stopped_and_its_log_is_cut() {
    let hub = Hub::with(with_runs(RunLimits {
        log_limit: 1000,
        ..RunLimits::default()
    }))
    .await;
    let space = script(&hub, "noisy", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    let log = openseat_exec::runs::run_log(&hub.layout, going.id);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, "a line of the run\n".repeat(500)).unwrap();

    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.reason, Some(ErrorCode::RunFailed));
    let message = run.message.unwrap();
    assert!(message.contains("to its log and was stopped"), "{message}");
    assert!(
        hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::StopRun { run } if *run == going.id))
    );
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.len() < 1200, "{}", text.len());
    assert!(text.starts_with("a line of the run\n"));
    let last = text.lines().last().unwrap();
    assert!(last.starts_with("[openseat] the log ends here"), "{last}");
}

fn removals_of(hub: &Hub, id: RunId) -> usize {
    hub.fake
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::RemoveRun { run } if *run == id))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_removal_of_a_run_that_fails_is_tried_again_later() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    // As the helper answers while another request still works on the run.
    hub.fake.fail_run_removals(3);
    let run = request(&hub, space.id).await;
    let run = ended(&hub, run.id).await;
    assert_eq!(run.state, RunState::Succeeded);
    // The end of the run did not wait for the removal.
    assert!(removals_of(&hub, run.id) < 4);
    for _ in 0..4000 {
        if removals_of(&hub, run.id) == 4 {
            break;
        }
        tick(&hub).await;
    }
    assert_eq!(
        removals_of(&hub, run.id),
        4,
        "three failed, the fourth did not"
    );
    assert_eq!(hub.fake.removed_runs(), [run.id]);
    // It is not tried without end.
    hub.fake.fail_run_removals(100);
    let run = request(&hub, space.id).await;
    let run = ended(&hub, run.id).await;
    for _ in 0..600 {
        tick(&hub).await;
    }
    assert_eq!(removals_of(&hub, run.id), 7, "once, and six more times");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_removes_the_directories_of_runs_that_are_over_or_unknown() {
    let hub = Hub::with(with_runs(RunLimits {
        sweep_batch: 2,
        ..RunLimits::default()
    }))
    .await;
    let space = script(&hub, "nightly", "[job]\nconcurrency = \"allow\"\n").await;
    let over = request(&hub, space.id).await;
    let over = ended(&hub, over.id).await;
    // The run's own removal comes after its end is stored: it must not
    // take what the test leaves behind below.
    hub.until("the run's own removal", || async {
        hub.fake.removed_runs().contains(&over.id)
    })
    .await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    // What was left behind: of a run that is over, of two runs the
    // database does not know, and of the run that is going. And something
    // that is no run's.
    let (unknown, other) = (RunId::new(), RunId::new());
    let dir = |id: RunId| hub.layout.run_scratch(id);
    for id in [over.id, unknown, other, going.id] {
        std::fs::create_dir_all(dir(id).join("output")).unwrap();
        std::fs::write(dir(id).join("output/index.html"), "left").unwrap();
    }
    let stray = dir(over.id).with_file_name("not-a-run");
    std::fs::create_dir_all(&stray).unwrap();
    hub.fake.clear_calls();

    // One sweep removes no more than it is allowed.
    let first = hub.deployer.sweep_runs().await.unwrap();
    assert_eq!(first.removed.len(), 2, "{first:?}");
    assert_eq!(first.postponed, 1, "{first:?}");
    assert_eq!(first.unknown, 1);
    assert!(first.failed.is_empty(), "{first:?}");
    // A removal that fails is reported and tried by the next sweep.
    hub.fake.fail_run_removals(1);
    let second = hub.deployer.sweep_runs().await.unwrap();
    assert!(second.removed.is_empty(), "{second:?}");
    assert_eq!(second.failed.len(), 1, "{second:?}");
    let third = hub.deployer.sweep_runs().await.unwrap();
    assert_eq!(third.removed.len(), 1, "{third:?}");

    let mut removed: Vec<RunId> = first
        .removed
        .iter()
        .chain(&third.removed)
        .copied()
        .collect();
    removed.sort();
    let mut expected = vec![over.id, unknown, other];
    expected.sort();
    assert_eq!(removed, expected);
    for id in [over.id, unknown, other] {
        assert!(!dir(id).exists(), "{id}");
        // Through the backend, which on systemd is the helper.
        assert!(removals_of(&hub, id) >= 1, "{id}");
    }
    // The run that is going keeps its directory, and what is not a run's
    // is not touched.
    assert!(dir(going.id).join("output/index.html").exists());
    assert_eq!(removals_of(&hub, going.id), 0);
    assert!(stray.exists());
    let again = hub.deployer.sweep_runs().await.unwrap();
    assert!(
        again.removed.is_empty() && again.failed.is_empty(),
        "{again:?}"
    );

    hub.deployer.cancel_run(going.id, None).await.unwrap();
    ended(&hub, going.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn directories_that_cannot_be_removed_do_not_keep_a_sweep_from_the_others() {
    let hub = Hub::with(with_runs(RunLimits {
        sweep_batch: 2,
        ..RunLimits::default()
    }))
    .await;
    // Seven directories the database does not know. The four a sweep
    // comes to first cannot be removed, whatever is tried: twice what
    // one sweep removes.
    let mut ids: Vec<RunId> = (0..7).map(|_| RunId::new()).collect();
    ids.sort();
    let (stuck, removable) = ids.split_at(4);
    for id in &ids {
        std::fs::create_dir_all(hub.layout.run_scratch(*id).join("output")).unwrap();
    }
    for id in stuck {
        hub.fake.fail_removals_of(*id);
    }
    let mut removed = Vec::new();
    let mut failed = std::collections::HashSet::new();
    for sweep in 1..=4 {
        let report = hub.deployer.sweep_runs().await.unwrap();
        // One sweep stays within its bounds, for removals and for
        // failures each.
        assert!(report.removed.len() <= 2, "sweep {sweep}: {report:?}");
        assert!(report.failed.len() <= 2, "sweep {sweep}: {report:?}");
        removed.extend(report.removed);
        failed.extend(report.failed.into_iter().map(|(id, _)| id));
    }
    removed.sort();
    assert_eq!(removed, removable, "those that can be removed are");
    for id in removable {
        assert!(!hub.layout.run_scratch(*id).exists(), "{id}");
    }
    // Each of the others was tried, and is still there.
    assert_eq!(failed, stuck.iter().copied().collect());
    for id in stuck {
        assert!(hub.layout.run_scratch(*id).exists(), "{id}");
    }
    // What is left is tried again by every sweep, two at a time.
    let again = hub.deployer.sweep_runs().await.unwrap();
    assert!(again.removed.is_empty(), "{again:?}");
    assert_eq!(again.failed.len(), 2, "{again:?}");
    assert_eq!(again.postponed, 2, "{again:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_the_backend_keeps_refusing_to_report_on_ends_as_lost() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;

    // A backend that cannot be reached says nothing about the run: it is
    // asked for as long as it takes, and the run goes on.
    hub.fake.fail_run_status(Some(Error::new(
        ErrorCode::IsolationProtectionMissing,
        "cannot reach openseat-helper",
    )));
    for _ in 0..200 {
        tick(&hub).await;
    }
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Running);
    // A refusal now and then is not counted against the run either.
    let refusal = Error::new(
        ErrorCode::RunLost,
        "openseat-helper refused (Refused): this instance id was not started for this run",
    );
    for _ in 0..3 {
        hub.fake.fail_run_status(Some(refusal.clone()));
        for _ in 0..20 {
            tick(&hub).await;
        }
        hub.fake.fail_run_status(None);
        for _ in 0..3 {
            tick(&hub).await;
        }
    }
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Running);

    // A backend that is reached and refuses every time: the run would
    // stay running for ever and its space could never run again. After a
    // bounded number of refusals it is lost.
    hub.fake.fail_run_status(Some(refusal));
    hub.fake.fail_removals_of(going.id);
    std::fs::create_dir_all(hub.layout.run_scratch(going.id)).unwrap();
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Lost);
    assert_eq!(run.reason, Some(ErrorCode::RunLost));
    let message = run.message.clone().unwrap_or_default();
    assert!(message.contains("refused 30 times in a row"), "{message}");
    assert!(
        message.contains("was not started for this run"),
        "{message}"
    );
    // The end is stored before the run's traces are removed (C128(5)), and
    // the sweep leaves a run alone while the task that carries it is still
    // there. That task asks for the removal, which the backend refuses,
    // last; the sweep below must come after it.
    hub.until("the lost run's removal to be asked", || async {
        hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::RemoveRun { run } if *run == going.id))
    })
    .await;
    // The space runs again.
    hub.fake.fail_run_status(None);
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    let next = request(&hub, space.id).await;
    assert_eq!(ended(&hub, next.id).await.state, RunState::Succeeded);
    // The lost run's directory, which the backend would not remove, is
    // no longer skipped by the sweep: it is tried, and reported.
    let report = hub.deployer.sweep_runs().await.unwrap();
    assert_eq!(
        report.failed.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        [going.id]
    );
}

/// What the helper answers when its record says the ids are not one
/// run: the only answer that counts toward giving a run up.
fn not_this_run() -> Error {
    Error::new(
        ErrorCode::RunLost,
        "openseat-helper refused (OtherRun): this instance id was not started for this run",
    )
}

/// What the systemd backend makes of every other refusal: the helper
/// could not find out.
fn could_not_find_out() -> Error {
    Error::new(
        ErrorCode::InstanceLost,
        "openseat-helper refused (Failed): systemd did not answer: Too many open files",
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_says_nothing_about_a_run_neither_counts_toward_giving_it_up_nor_clears_the_count()
 {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;

    // The helper is reached and cannot find out, for far longer than 30
    // looks: D-Bus trouble, no file descriptors left. The run goes on.
    hub.fake.fail_run_status(Some(could_not_find_out()));
    for _ in 0..200 {
        tick(&hub).await;
    }
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Running);

    // Answers that the run is not known, between which the helper could
    // not find out: those between do not start the count again, so the
    // answers add up, and the run is given up after 30 of them.
    for _ in 0..4000 {
        hub.fake.fail_run_status(Some(not_this_run()));
        tick(&hub).await;
        hub.fake.fail_run_status(Some(could_not_find_out()));
        tick(&hub).await;
        tick(&hub).await;
        if hub
            .deployer
            .run(going.id)
            .await
            .unwrap()
            .state
            .is_terminal()
        {
            break;
        }
    }
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Lost, "{run:?}");
    let message = run.message.unwrap_or_default();
    assert!(message.contains("refused 30 times in a row"), "{message}");
    assert!(message.contains("does not know the run"), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_nobody_can_report_on_is_given_up_once_its_time_limit_has_surely_ended_it() {
    let hub = Hub::new().await;
    let space = script(
        &hub,
        "nightly",
        "[job]\nrun_timeout = \"1m\"\nretries = 1\n",
    )
    .await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    let started_at = until_running(&hub, going.id).await.started_at.unwrap();
    // The helper is reached and cannot find out, and that does not pass:
    // its unit ends at its time limit all the same, and after that, the
    // grace of a stop (10 seconds) and a minute more, the run is given up
    // rather than keep its space from running for ever.
    hub.fake.fail_run_status(Some(could_not_find_out()));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Lost);
    let given_up_at = run.finished_at.unwrap();
    assert!(
        given_up_at >= started_at + 60_000 + 10_000 + 60_000,
        "given up {} ms after it started",
        given_up_at - started_at
    );
    let message = run.message.unwrap_or_default();
    assert!(
        message.contains("after its time limit had ended it"),
        "{message}"
    );
    assert!(message.contains("is not tried again"), "{message}");
    // Nobody knows how far it got: it is not run a second time.
    for _ in 0..200 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1
    );

    // A helper that cannot be reached at all is asked until it answers,
    // also long after the time limit: the result waits on the disk.
    let next = request(&hub, space.id).await;
    until_running(&hub, next.id).await;
    hub.fake.fail_run_status(Some(Error::new(
        ErrorCode::IsolationProtectionMissing,
        "cannot reach openseat-helper",
    )));
    for _ in 0..600 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.deployer.run(next.id).await.unwrap().state,
        RunState::Running
    );
    hub.fake.fail_run_status(None);
    assert!(hub.fake.end_run(next.id, RunEnd::Success, Some(0)));
    assert_eq!(ended(&hub, next.id).await.state, RunState::Succeeded);
}

/// The run's time limit is fixed when it starts (L3 of the third review):
/// a lower `run_timeout` set while it goes, read again by a Hub that
/// restarted, neither gives it up early nor ends its unit's bound early.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_time_limit_lowered_while_a_run_goes_does_not_move_its_bound_across_a_restart() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nrun_timeout = \"30m\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    let started = until_running(&hub, going.id).await;
    assert_eq!(started.time_limit, Some(30 * 60_000));
    let started_at = started.started_at.unwrap();

    let mut settings = hub.reload(space.id).await.settings;
    settings.job.run_timeout = Some(openseat_types::units::Duration::from_mins(1));
    hub.deployer
        .change_settings(space.id, hub.user, settings, None, false)
        .await
        .unwrap();

    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    hub.deployer.resume_runs().await.unwrap();
    hub.deployer.start_runner();

    // Past the lowered limit, its grace and the margin, the run is not
    // given up: its own limit is half an hour.
    hub.fake.fail_run_status(Some(could_not_find_out()));
    for _ in 0..600 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.deployer.run(going.id).await.unwrap().state,
        RunState::Running
    );

    // Given up while its unit cannot be stopped, the unit counts for its
    // space until its own limit has surely ended it.
    hub.fake.fail_stops_of(going.id);
    hub.fake.fail_run_status(Some(not_this_run()));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Lost);
    assert_eq!(run.time_limit, Some(30 * 60_000));
    let stray = hub.store.stray_units(space.id, hub.now()).await.unwrap();
    assert_eq!(stray.len(), 1, "{stray:?}");
    assert_eq!(stray[0].until, started_at + 30 * 60_000 + 10_000 + 60_000);
}

/// A start that reports an error may have made the unit all the same, as
/// when the helper's answer does not arrive in time: the unit is stopped,
/// and one that cannot be stopped counts for its space and keeps the run
/// from being tried again beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_whose_unit_cannot_be_stopped_counts_and_is_not_retried() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 2\n").await;
    hub.fake.hold_run_starts(true);
    let run = request(&hub, space.id).await;
    hub.until("the run to be recorded as running", || async {
        let row = hub.deployer.run(run.id).await.unwrap();
        row.state == RunState::Running && row.instance_id.is_some()
    })
    .await;
    hub.fake.fail_stops_of(run.id);
    hub.fake
        .set_run_behaviour(RunBehaviour::StartFails(Error::new(
            ErrorCode::RunLost,
            "the helper did not answer in time",
        )));
    hub.fake.hold_run_starts(false);
    let ended = ended(&hub, run.id).await;
    assert_eq!(ended.state, RunState::Lost, "{ended:?}");
    let message = ended.message.clone().unwrap_or_default();
    assert!(message.contains("not tried again"), "{message}");
    assert!(
        hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::StopRun { run: id } if *id == run.id))
    );
    let stray = hub.store.stray_units(space.id, hub.now()).await.unwrap();
    assert_eq!(
        stray.iter().map(|u| u.run_id).collect::<Vec<_>>(),
        [run.id],
        "{stray:?}"
    );
    // Counted from the failure, not from the start, with a minute more
    // for a unit made late.
    assert!(
        stray[0].until >= ended.started_at.unwrap() + 60 * 60_000 + 10_000 + 60_000 + 60_000,
        "{stray:?}"
    );
    for _ in 0..200 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1,
        "the run is not tried again beside a unit that may run"
    );
}

/// A start that failed without showing that no unit was made, such as a
/// helper whose answer did not come in time, counts as a unit of unknown
/// state until its bound although a stop finds nothing, since the unit
/// may appear afterwards, and is not tried again; a start refused before
/// anything was made is tried again (M3 of the fourth review).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_that_may_have_made_its_unit_counts_although_a_stop_finds_nothing() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 2\n").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::StartFails(Error::new(
            ErrorCode::IsolationProtectionMissing,
            "cannot reach openseat-helper: it did not answer in time",
        )));
    let late = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(late.state, RunState::Lost, "{late:?}");
    let message = late.message.clone().unwrap_or_default();
    assert!(message.contains("not tried again"), "{message}");
    assert!(
        hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::StopRun { run: id } if *id == late.id))
    );
    for _ in 0..200 {
        tick(&hub).await;
    }
    let stray = hub.store.stray_units(space.id, hub.now()).await.unwrap();
    assert_eq!(
        stray.iter().map(|u| u.run_id).collect::<Vec<_>>(),
        [late.id],
        "{stray:?}"
    );
    // Counted from the failure, not from the start, with a minute more
    // for a unit made late.
    assert!(
        stray[0].until >= late.started_at.unwrap() + 60 * 60_000 + 10_000 + 60_000 + 60_000,
        "{stray:?}"
    );
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1,
        "the run is not tried again beside a unit that may appear"
    );

    // Refused before anything was made: tried again, nothing counts.
    let other = script(&hub, "other", "[job]\nretries = 2\n").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::StartFails(Error::new(
            ErrorCode::RunFailed,
            "the run command is empty",
        )));
    let refused = ended(&hub, request(&hub, other.id).await.id).await;
    assert_eq!(refused.state, RunState::Failed, "{refused:?}");
    let retry = runs_of(&hub, other.id, 2).await[0].clone();
    assert_eq!(retry.retry_of, Some(refused.id));
    assert!(
        hub.store
            .stray_units(other.id, hub.now())
            .await
            .unwrap()
            .is_empty()
    );
}

/// How often the backend was asked to start the run.
fn starts_of(hub: &Hub, id: RunId) -> usize {
    hub.fake
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::StartRun { run } if *run == id))
        .count()
}

/// Lets a minute pass, a look of the runner at a time, and then lets the
/// Hub finish what it has in hand, in real time: a start is asked before
/// its answer is stored, so a run whose start was just refused is still
/// `running` for a moment, and for a longer one on a slow database. The
/// Hub has in hand what the backend runs, and nothing more, once it is
/// done; a test that holds a start or a removal open waits here for the
/// whole bound and goes on.
async fn a_while(hub: &Hub) {
    hub.clock.advance(Duration::from_secs(120));
    for _ in 0..20 {
        tick(hub).await;
    }
    for _ in 0..SETTLE_BREATHS {
        // A removal the test has paused stays in hand as long as it likes.
        let held = hub.fake.running_runs().len() + hub.backend.removals_paused();
        if hub.deployer.runs_in_hand() <= held {
            return;
        }
        hub.breathe().await;
    }
}

/// How long [`a_while`] waits for the Hub to finish what it has in hand:
/// at least ten seconds of real time.
const SETTLE_BREATHS: usize = 2000;

/// C146(4), C149(1): a run whose unit started before the backend's kind
/// refused its runtime has run. The kind stops it, and the run is recorded
/// with the refusal's own code, not lost, with no unit of unknown state,
/// and is tried again under the job's retries. Its retry is not started
/// while the refusal stands, and runs once a start let through as the test
/// of the refusal is seen: the retry itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_runtime_was_refused_after_its_start_is_tried_again_once_a_start_is_seen() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 2\n").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::StartedThenRefused(
            "no source of liveness sees the containers".to_owned(),
        ));
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    let first = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(first.state, RunState::Failed, "{first:?}");
    assert_eq!(
        first.reason,
        Some(ErrorCode::BackendRuntimeRefused),
        "{first:?}"
    );
    let message = first.message.clone().unwrap_or_default();
    assert!(
        message.contains("had started, and was stopped"),
        "{message}"
    );
    assert!(!message.contains("not tried again"), "{message}");
    assert!(
        hub.store
            .stray_units(space.id, hub.now())
            .await
            .unwrap()
            .is_empty(),
        "a run the kind stopped is no unit of unknown state"
    );
    // Its end stored, what it made is removed.
    hub.until("the stopped run to be removed", || async {
        hub.fake.removed_runs().contains(&first.id)
    })
    .await;

    // Tried again under the job's retries, but not while the refusal
    // stands: its time comes and goes, and it is not started.
    let retry = runs_of(&hub, space.id, 2).await[0].clone();
    assert_eq!(retry.trigger, RunTrigger::Retry);
    assert_eq!(retry.retry_of, Some(first.id));
    assert_eq!(retry.attempt, 2);
    a_while(&hub).await;
    assert_eq!(
        hub.deployer.run(retry.id).await.unwrap().state,
        RunState::Queued
    );
    assert_eq!(
        starts_of(&hub, retry.id),
        0,
        "the retry is not started while the refusal stands"
    );
    // An establishment does not end the refusal: only a start that is
    // seen does.
    openseat_exec::Backend::establish(&hub.fake).await.unwrap();
    a_while(&hub).await;
    assert_eq!(starts_of(&hub, retry.id), 0);

    // The refusal is tried again, and the test start is seen: the retry
    // runs, as the test.
    hub.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    let second = ended(&hub, retry.id).await;
    assert_eq!(second.state, RunState::Succeeded, "{second:?}");
    assert_eq!(starts_of(&hub, retry.id), 1);
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        2
    );
}

/// C148(1), C149(1), C149(7): while a backend's kind refuses its runtime,
/// the first attempts of runs wait for it, over several tries of the
/// refusal with nothing running, in jobs with no retries. Each try lets
/// exactly one run through as the test. A test run that is not seen is
/// stopped and removed, and waits again with its attempt unused: it is
/// neither ended, lost, nor counted as a unit of unknown state. The other
/// runs are not started at all. Once a test start is seen, all of them
/// run, each at its first attempt. A waiting run is shown with the
/// refusal as the reason of its wait. Mutations caught: the try ending the
/// refusal (every held run is then started, stopped and ended at each
/// try); the test run ended with the refusal (a job with no retries has
/// then failed); more than one run let through at a try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_runs_wait_over_several_tries_and_use_no_attempt() {
    let hub = Hub::new().await;
    let refused = script(&hub, "nightly", "").await;
    let one = script(&hub, "weekly", "").await;
    let two = script(&hub, "monthly", "").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::StartedThenRefused(
            "no source of liveness sees the containers".to_owned(),
        ));
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    let first = ended(&hub, request(&hub, refused.id).await.id).await;
    assert_eq!(first.reason, Some(ErrorCode::BackendRuntimeRefused));

    let waiting = [
        request(&hub, one.id).await.id,
        request(&hub, two.id).await.id,
    ];
    let started = |hub: &Hub| starts_of(hub, waiting[0]) + starts_of(hub, waiting[1]);
    a_while(&hub).await;
    assert_eq!(started(&hub), 0, "not started while the refusal stands");
    for id in waiting {
        assert_eq!(
            hub.deployer.held_by_refusal(id).as_deref(),
            Some("no source of liveness sees the containers"),
            "a held run is shown with the refusal"
        );
    }

    // Three tries with nothing running, none seen: one run is let through
    // at each, stopped, removed, and waits again.
    for round in 1..=3 {
        openseat_exec::Backend::retry_runtime(&hub.fake)
            .await
            .unwrap();
        hub.until("the test start", || async {
            tick(&hub).await;
            started(&hub) == round
        })
        .await;
        a_while(&hub).await;
        assert_eq!(started(&hub), round, "one start at each try");
        assert!(
            openseat_exec::Backend::runtime_refusal(&hub.fake).is_some(),
            "the refusal stands"
        );
        for id in waiting {
            let now = hub.deployer.run(id).await.unwrap();
            assert_eq!(now.state, RunState::Queued, "{now:?}");
            assert_eq!(now.attempt, 1, "{now:?}");
            assert_eq!(now.reason, None, "{now:?}");
            assert_eq!(now.instance_id, None, "{now:?}");
            assert!(hub.deployer.held_by_refusal(id).is_some());
        }
    }
    // What the test starts made is removed, and nothing of them counts as
    // a unit of unknown state.
    let tested: Vec<RunId> = waiting
        .into_iter()
        .filter(|id| starts_of(&hub, *id) > 0)
        .collect();
    assert!(!tested.is_empty());
    hub.until("the test runs to be removed", || async {
        tested.iter().all(|id| hub.fake.removed_runs().contains(id))
    })
    .await;
    for space in [one.id, two.id] {
        assert!(
            hub.store
                .stray_units(space, hub.now())
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            hub.store.list_runs(space, None, 10).await.unwrap().len(),
            1,
            "no retry was made: no attempt was used"
        );
    }

    // A test start that is seen ends the refusal: both run, at their
    // first attempt.
    hub.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    for id in waiting {
        let ran = ended(&hub, id).await;
        assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
        assert_eq!(ran.attempt, 1, "{ran:?}");
        assert!(hub.deployer.held_by_refusal(id).is_none());
    }
    assert!(openseat_exec::Backend::runtime_refusal(&hub.fake).is_none());
}

/// C149(2): a first attempt that the kind refuses as not started,
/// although the scheduler chose it before it knew of the refusal, uses no
/// attempt and waits like the others, in a job with no retries. Mutation
/// caught: the run ended with the refusal (it is then failed for good).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_attempt_refused_before_the_scheduler_knew_waits_and_uses_no_attempt() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.push_run_behaviour(RunBehaviour::RefusedNotStarted(
        "no source of liveness sees the containers".to_owned(),
    ));
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    let run = request(&hub, space.id).await;
    hub.until("the refused start", || async {
        tick(&hub).await;
        starts_of(&hub, run.id) == 1
    })
    .await;
    a_while(&hub).await;
    let now = hub.deployer.run(run.id).await.unwrap();
    assert_eq!(now.state, RunState::Queued, "{now:?}");
    assert_eq!(now.attempt, 1, "{now:?}");
    assert_eq!(now.reason, None, "{now:?}");
    assert_eq!(starts_of(&hub, run.id), 1, "held after the refusal");
    assert!(hub.deployer.held_by_refusal(run.id).is_some());
    assert!(
        hub.store
            .stray_units(space.id, hub.now())
            .await
            .unwrap()
            .is_empty()
    );

    hub.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    let ran = ended(&hub, run.id).await;
    assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
    assert_eq!(ran.attempt, 1, "{ran:?}");
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1
    );
}

/// C149(2): a run that waits again after its start was refused is a
/// waiting run like any other: it can be cancelled, and is then over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_waits_again_can_be_cancelled() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.push_run_behaviour(RunBehaviour::RefusedNotStarted(
        "no source of liveness sees the containers".to_owned(),
    ));
    let run = request(&hub, space.id).await;
    hub.until("the run to wait again", || async {
        tick(&hub).await;
        starts_of(&hub, run.id) == 1
            && hub.deployer.run(run.id).await.unwrap().state == RunState::Queued
    })
    .await;
    let cancelled = hub
        .deployer
        .cancel_run(run.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(cancelled.state, RunState::Cancelled, "{cancelled:?}");
    a_while(&hub).await;
    assert_eq!(starts_of(&hub, run.id), 1);
    assert_eq!(
        ended(&hub, run.id).await.reason,
        Some(ErrorCode::RunCancelled)
    );
}

/// C150(1): what a test start that was not seen left does not cost the
/// run when its removal fails. The run waits again; the Hub tries the
/// removal once and not again in the background; the run's next start
/// removes what was left, and the run runs at its first attempt. It is
/// not lost, and no retry is made. Mutations caught: the next start
/// answered that the run was started already (the run is then recorded
/// lost and given up); the removal tried again beside the later start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_an_unseen_test_start_left_does_not_cost_the_run_when_its_removal_fails() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    hub.fake
        .set_runtime_untried("no source of liveness sees the containers");
    hub.fake.fail_run_removals(1);
    let run = request(&hub, space.id).await;
    hub.until("the run to wait again", || async {
        tick(&hub).await;
        starts_of(&hub, run.id) == 1
            && removals_of(&hub, run.id) == 1
            && hub.deployer.run(run.id).await.unwrap().state == RunState::Queued
    })
    .await;
    a_while(&hub).await;
    let now = hub.deployer.run(run.id).await.unwrap();
    assert_eq!(now.state, RunState::Queued, "{now:?}");
    assert_eq!(now.attempt, 1, "{now:?}");
    assert_eq!(now.reason, None, "{now:?}");
    assert_eq!(starts_of(&hub, run.id), 1);
    assert_eq!(
        removals_of(&hub, run.id),
        1,
        "the removal is tried once, and not again beside a later start"
    );
    assert!(
        !hub.fake.removed_runs().contains(&run.id),
        "the removal failed: what the test start made is still there"
    );

    hub.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    let ran = ended(&hub, run.id).await;
    assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
    assert_eq!(ran.attempt, 1, "{ran:?}");
    assert_eq!(starts_of(&hub, run.id), 2);
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1,
        "no retry was made: no attempt was used"
    );
    assert!(
        hub.store
            .stray_units(space.id, hub.now())
            .await
            .unwrap()
            .is_empty()
    );
}

/// C150(1): a Hub that stops after it stored that the run waits again,
/// and before it removed what the run's test start left, costs the run
/// nothing either. The next Hub finds the run waiting, and its start
/// removes what was left. Mutation caught: the start answered that the
/// run was started already (the run is then lost).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_an_unseen_test_start_left_does_not_cost_the_run_when_the_hub_stopped() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    hub.fake
        .set_runtime_untried("no source of liveness sees the containers");
    // The Hub stops in the removal: it never answers.
    hub.backend.hold_removals(true);
    let run = request(&hub, space.id).await;
    hub.until("the removal to be asked for", || async {
        tick(&hub).await;
        hub.backend.removals_held() == 1
    })
    .await;
    let now = hub.deployer.run(run.id).await.unwrap();
    assert_eq!(now.state, RunState::Queued, "stored before the removal");
    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    host.backend.hold_removals(false);

    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert!(report.watched.is_empty(), "{report:?}");
    assert_eq!(report.waiting, 1, "{report:?}");
    hub.deployer.load_outputs().await.unwrap();
    hub.deployer.start_runner();
    // The sweep leaves a run that is not over.
    hub.deployer.sweep_runs().await.unwrap();
    a_while(&hub).await;
    assert_eq!(removals_of(&hub, run.id), 0, "nothing removed it yet");
    assert_eq!(starts_of(&hub, run.id), 1);

    hub.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    let ran = ended(&hub, run.id).await;
    assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
    assert_eq!(ran.attempt, 1, "{ran:?}");
    assert_eq!(starts_of(&hub, run.id), 2);
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1
    );
}

/// C151(2), C152(4): a run whose start waited too long at the kind's
/// gate, beside the test of untried sources, is answered with the marked
/// refusal of a start that made nothing, though no refusal stands. It
/// waits again with its attempt, and is not chosen again at once: its
/// working copy and its container are not made anew in a loop while the
/// other start is tested. After a pause it is asked again, and runs at
/// its first attempt; nothing is stopped for it and no unit of unknown
/// state is counted. Mutations caught: the run failed and tried again
/// under the job's retries (an attempt used, a second row); the run
/// chosen again in the same moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_start_waited_too_long_at_the_gate_waits_again_with_its_attempt() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 2\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    hub.fake.refuse_at_gate(2);
    let run = request(&hub, space.id).await;
    hub.until("the run to wait again", || async {
        hub.breathe().await;
        starts_of(&hub, run.id) == 1
            && hub.deployer.run(run.id).await.unwrap().state == RunState::Queued
    })
    .await;
    // Ten seconds pass: it is not started again yet.
    for _ in 0..20 {
        tick(&hub).await;
    }
    assert_eq!(starts_of(&hub, run.id), 1, "not chosen again at once");
    let now = hub.deployer.run(run.id).await.unwrap();
    assert_eq!(now.state, RunState::Queued, "{now:?}");
    let ran = ended(&hub, run.id).await;
    assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
    assert_eq!(ran.attempt, 1, "{ran:?}");
    assert_eq!(starts_of(&hub, run.id), 3);
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1,
        "no retry was made: no attempt was used"
    );
    assert!(
        !hub.fake.calls().iter().any(|call| matches!(
            call,
            Call::StopRun { run: id } if *id == run.id
        )),
        "nothing is stopped for a start that made nothing"
    );
    assert!(
        hub.store
            .stray_units(space.id, hub.now())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(openseat_exec::Backend::runtime_refusal(&hub.fake).is_none());
}

/// C151(3), C152(1): a run is stored as running before its backend is
/// asked, and a Hub that stops meanwhile leaves a run the store says is
/// going. Two cases, both on a backend whose record of a start lasts,
/// as the `podman` kind's. The Hub stopped before the backend made
/// anything: neither a record nor a unit. The Hub stopped while the
/// start waited at the kind's gate: the record, and a unit that was made
/// and never started, which the fake backend's gate leaves as the kind's
/// does. In both, nothing of the run ran: the next Hub removes what was
/// made, queues the run again with its attempt, and it runs. On a
/// backend without such a record the run is ended as before, lost or
/// with its setup failed. Mutations caught: the run ended on the first
/// backend; the run queued again on the second, where a unit that ran
/// and was cleaned away cannot be told from none; the unit that was made
/// left behind when the run starts again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_was_never_started_when_the_hub_stopped_is_queued_again() {
    for (at_gate, lasts) in [(true, true), (false, true), (true, false)] {
        let hub = Hub::new().await;
        let space = script(&hub, "nightly", "").await;
        hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
        hub.fake.set_start_record_lasts(lasts);
        if at_gate {
            hub.fake.hold_gate(true);
        } else {
            hub.fake.hold_run_starts(true);
        }
        let run = request(&hub, space.id).await;
        hub.until("the run's start to wait", || async {
            let waits = if at_gate {
                hub.fake.gate_waiting()
            } else {
                hub.fake.run_starts_held()
            };
            waits == 1 && hub.deployer.run(run.id).await.unwrap().state == RunState::Running
        })
        .await;
        assert!(hub.fake.running_runs().is_empty());

        // The Hub stops: its start never goes on.
        let host = hub.host.clone();
        hub.deployer.release_runs();
        drop(hub);
        if at_gate {
            host.fake.leave_gate();
        } else {
            host.fake.leave_run_starts();
        }
        let hub = Hub::on(host, config());
        hub.deployer.recover().await.unwrap();
        let report = hub.deployer.resume_runs().await.unwrap();
        assert_eq!(report.watched, vec![run.id], "{report:?}");
        hub.deployer.load_outputs().await.unwrap();
        hub.deployer.start_runner();
        let ran = ended(&hub, run.id).await;
        assert_eq!(ran.attempt, 1, "{ran:?}");
        assert_eq!(
            hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
            1
        );
        if lasts {
            assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
            // What the first start made was removed before the second.
            let calls = hub.fake.calls();
            let removal = calls
                .iter()
                .position(|call| matches!(call, Call::RemoveRun { run: id } if *id == run.id))
                .expect("what was made is removed");
            let started = calls
                .iter()
                .rposition(|call| matches!(call, Call::StartRun { run: id } if *id == run.id))
                .unwrap();
            assert!(removal < started, "{calls:?}");
            assert!(
                hub.store
                    .stray_units(space.id, hub.now())
                    .await
                    .unwrap()
                    .is_empty()
            );
        } else {
            assert!(
                matches!(ran.state, RunState::Lost | RunState::Failed),
                "{ran:?}"
            );
            assert_eq!(ran.reason, Some(ErrorCode::RunLost), "{ran:?}");
            assert_eq!(starts_of(&hub, run.id), 1);
        }
    }
}

/// C151(5), C152(3): a run whose start cannot remove what an earlier
/// start of it left is not lost. It waits, queued, with its attempt, for
/// a time that doubles, and is then asked again. While it waits it is
/// shown with the cause, holds no place (the next run of its variant
/// starts and ends), and `run.started` is written for it once, not at
/// each try. Once the removal works, the run runs at its first attempt.
/// Mutations caught: the run recorded as lost; the run kept `running`
/// between its tries (the second run then waits behind it); the event
/// written at each try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_earlier_try_stays_unremovable_is_queued_again_and_not_lost() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nconcurrency = \"queue\"\n").await;
    let busy = RunBehaviour::StartFails(openseat_exec::error::busy(
        openseat_exec::error::EARLIER_TRY,
        "scripted fault: the container of an earlier start cannot be removed yet",
    ));
    hub.fake.set_run_behaviour(busy.clone());
    let run = request(&hub, space.id).await;
    let waits = |hub: &Hub, starts: usize| {
        let (deployer, fake, id) = (hub.deployer.clone(), hub.fake.clone(), run.id);
        async move {
            let asked = fake
                .calls()
                .iter()
                .filter(|call| matches!(call, Call::StartRun { run } if *run == id))
                .count();
            asked == starts && deployer.run(id).await.unwrap().state == RunState::Queued
        }
    };
    hub.until("the run to wait after its first start", || async {
        hub.breathe().await;
        waits(&hub, 1).await
    })
    .await;
    let why = hub
        .deployer
        .held_by_earlier_try(run.id)
        .expect("shown with the cause");
    assert!(why.contains("cannot be removed yet"), "{why}");
    // Twenty seconds: not asked again yet. Forty: asked again.
    for _ in 0..40 {
        tick(&hub).await;
    }
    assert!(waits(&hub, 1).await, "the first wait is 30 seconds");
    hub.until("the second start", || async {
        tick(&hub).await;
        waits(&hub, 2).await
    })
    .await;
    // The second wait is 60 seconds. Meanwhile another run of the job
    // starts and ends: the first holds no place.
    hub.fake.push_run_behaviour(RunBehaviour::succeeds(&[]));
    let other = request(&hub, space.id).await;
    for _ in 0..4000 {
        tick(&hub).await;
        if hub
            .deployer
            .run(other.id)
            .await
            .unwrap()
            .state
            .is_terminal()
        {
            break;
        }
    }
    let other = hub.deployer.run(other.id).await.unwrap();
    assert_eq!(other.state, RunState::Succeeded, "{other:?}");
    assert!(waits(&hub, 2).await, "the first still waits");
    assert!(hub.deployer.held_by_earlier_try(run.id).is_some());
    let now = hub.deployer.run(run.id).await.unwrap();
    assert_eq!(now.attempt, 1, "{now:?}");

    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    let ran = ended(&hub, run.id).await;
    assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
    assert_eq!(ran.attempt, 1, "{ran:?}");
    assert_eq!(starts_of(&hub, run.id), 3);
    assert_eq!(hub.deployer.held_by_earlier_try(run.id), None);
    let said = hub
        .events
        .all()
        .iter()
        .filter(|event| event.kind == "run.started" && event.detail["run"] == run.id.to_string())
        .count();
    assert_eq!(said, 1, "`run.started` is written once for the run");
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        2
    );
    assert!(
        hub.store
            .stray_units(space.id, hub.now())
            .await
            .unwrap()
            .is_empty()
    );
}

/// C151(6), C152(2): the removal of what a run's test start left is not
/// cut off from outside, however long it takes: the kind's own limits
/// end it. While it goes on, the run is not chosen, and other runs are:
/// a run of another space is the next test, and runs. When the removal
/// has answered, the run starts. Mutations caught: the removal given up
/// after a time of the runner's own (the run is then started beside its
/// removal); the other run held behind the one whose removal goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_removal_is_under_way_is_not_chosen_and_others_are() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    let other = script(&hub, "weekly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    hub.fake
        .set_runtime_untried("no source of liveness sees the containers");
    hub.backend.pause_removals(true);
    let run = request(&hub, space.id).await;
    hub.until("the removal to be asked for", || async {
        tick(&hub).await;
        hub.backend.removals_paused() == 1
    })
    .await;
    assert_eq!(
        hub.deployer.run(run.id).await.unwrap().state,
        RunState::Queued
    );
    // The sources see again. Tries offer the test for ten minutes; the
    // run whose removal goes on is not taken.
    hub.fake.set_runtime_sees(true);
    for _ in 0..5 {
        a_while(&hub).await;
        openseat_exec::Backend::retry_runtime(&hub.fake)
            .await
            .unwrap();
    }
    a_while(&hub).await;
    assert_eq!(starts_of(&hub, run.id), 1, "its removal still goes on");
    assert_eq!(hub.backend.removals_paused(), 1, "and was not cut off");
    // A run of another space is taken as the test, and runs.
    // Its own removal waits in the pause too: only its end is waited for.
    let beside = request(&hub, other.id).await;
    let ran = hub.run_end_stored(beside.id).await;
    assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
    assert_eq!(starts_of(&hub, run.id), 1);

    // The removal answers: the run starts.
    hub.backend.pause_removals(false);
    let ran = ended(&hub, run.id).await;
    assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
    assert_eq!(ran.attempt, 1, "{ran:?}");
    assert_eq!(starts_of(&hub, run.id), 2);
    assert_eq!(removals_of(&hub, run.id), 2);
}

/// C150(2): a run is shown as held by the refusal only while its backend
/// refuses. A second run of a variant that waits behind the first is
/// found held at a try that is not seen; once the first is seen and
/// runs, the second still waits, for the first, and is no longer shown
/// with the refusal. Mutation caught: the reason kept until the run
/// stops waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_is_shown_as_held_only_while_its_backend_refuses() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nconcurrency = \"queue\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.fake
        .set_runtime_refusal(Some("no source of liveness sees the containers"));
    let first = request(&hub, space.id).await;
    let second = request(&hub, space.id).await;
    // A try that is not seen: the first is the test and waits again; the
    // second had no room beside it, and is found held.
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    hub.until("the test start", || async {
        tick(&hub).await;
        starts_of(&hub, first.id) == 1
            && hub.deployer.run(first.id).await.unwrap().state == RunState::Queued
    })
    .await;
    a_while(&hub).await;
    assert!(hub.deployer.held_by_refusal(first.id).is_some());
    assert!(hub.deployer.held_by_refusal(second.id).is_some());
    assert_eq!(starts_of(&hub, second.id), 0);

    // The first is seen, and runs on: the refusal has ended. The runs of
    // a variant keep their order: the first is the test again.
    hub.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    hub.until("the test start that is seen", || async {
        tick(&hub).await;
        starts_of(&hub, first.id) == 2
    })
    .await;
    until_running(&hub, first.id).await;
    a_while(&hub).await;
    assert!(openseat_exec::Backend::runtime_refusal(&hub.fake).is_none());
    let waits = hub.deployer.run(second.id).await.unwrap();
    assert_eq!(waits.state, RunState::Queued, "{waits:?}");
    assert_eq!(starts_of(&hub, second.id), 0);
    assert_eq!(
        hub.deployer.held_by_refusal(second.id),
        None,
        "it waits for the first run now, not for the backend"
    );
    assert_eq!(hub.deployer.held_by_refusal(first.id), None);

    // The second starts as soon as the first is over: how it goes is
    // said before the first ends, not after.
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    assert!(hub.fake.end_run(first.id, RunEnd::Success, Some(0)));
    assert_eq!(ended(&hub, first.id).await.state, RunState::Succeeded);
    assert_eq!(ended(&hub, second.id).await.state, RunState::Succeeded);
}

/// C150(3): two runs started while the sources of liveness are untried,
/// in jobs with no retries. The first start is the test and is not seen;
/// the other is not stopped and charged for it. Both wait, with their
/// attempts unused, and both run once a start is seen. Mutation caught:
/// the start beside the test answered as one that started and was
/// stopped (its job has then failed for good).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_runs_at_untried_sources_wait_and_use_no_attempt() {
    let hub = Hub::new().await;
    let one = script(&hub, "weekly", "").await;
    let two = script(&hub, "monthly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    hub.fake
        .set_runtime_untried("no source of liveness sees the containers");
    let runs = [
        request(&hub, one.id).await.id,
        request(&hub, two.id).await.id,
    ];
    hub.until("the test start", || async {
        tick(&hub).await;
        starts_of(&hub, runs[0]) + starts_of(&hub, runs[1]) >= 1
    })
    .await;
    a_while(&hub).await;
    assert!(openseat_exec::Backend::runtime_refusal(&hub.fake).is_some());
    for (id, space) in runs.into_iter().zip([one.id, two.id]) {
        let now = hub.deployer.run(id).await.unwrap();
        assert_eq!(now.state, RunState::Queued, "{now:?}");
        assert_eq!(now.attempt, 1, "{now:?}");
        assert_eq!(now.reason, None, "{now:?}");
        assert_eq!(
            hub.store.list_runs(space, None, 10).await.unwrap().len(),
            1,
            "no retry was made: no attempt was used"
        );
        assert!(
            hub.store
                .stray_units(space, hub.now())
                .await
                .unwrap()
                .is_empty()
        );
    }
    hub.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    for id in runs {
        let ran = ended(&hub, id).await;
        assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
        assert_eq!(ran.attempt, 1, "{ran:?}");
    }
}

/// C150(4), C150(5): the runner against test starts that decide nothing.
/// A test start that fails before anything ran spends the attempt of its
/// own run, and of no other: the test is offered again only by the next
/// try. A test run that ends before it is tested is recorded as any run,
/// and the test goes to the next waiting run. Mutations caught: the test
/// handed on after a start that failed before it ran (each held run then
/// fails in turn, one per pass); the test lost after a run that ended at
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_starts_that_decide_nothing_spend_at_most_their_own_attempt() {
    let hub = Hub::new().await;
    let spaces = [
        script(&hub, "daily", "").await,
        script(&hub, "weekly", "").await,
        script(&hub, "monthly", "").await,
    ];
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    hub.fake
        .set_runtime_refusal(Some("no source of liveness sees the containers"));
    hub.fake.set_runtime_undecided(2);
    let mut runs = Vec::new();
    for space in &spaces {
        runs.push(request(&hub, space.id).await.id);
    }
    let states = |hub: &Hub| {
        let (deployer, runs) = (hub.deployer.clone(), runs.clone());
        async move {
            let mut states = Vec::new();
            for id in runs {
                states.push(deployer.run(id).await.unwrap().state);
            }
            states
        }
    };
    let count =
        |states: &[RunState], state: RunState| states.iter().filter(|s| **s == state).count();
    a_while(&hub).await;
    assert_eq!(runs.iter().map(|id| starts_of(&hub, *id)).sum::<usize>(), 0);

    // The first test start fails before anything ran: its run has
    // failed, and the two others were not started.
    hub.fake
        .push_run_behaviour(RunBehaviour::StartFails(Error::new(
            ErrorCode::RunFailed,
            "the run cannot be started",
        )));
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    hub.until("the failed test start", || async {
        tick(&hub).await;
        count(&states(&hub).await, RunState::Failed) == 1
    })
    .await;
    a_while(&hub).await;
    let now = states(&hub).await;
    assert_eq!(count(&now, RunState::Failed), 1, "{now:?}");
    assert_eq!(count(&now, RunState::Queued), 2, "{now:?}");
    assert_eq!(
        runs.iter().map(|id| starts_of(&hub, *id)).sum::<usize>(),
        1,
        "the test is not handed on after a start that failed before it ran"
    );
    assert!(!openseat_exec::Backend::runtime_test(&hub.fake));

    // The next test run ends at once and decides nothing: it has run,
    // and the last run is the test after it, which is not seen.
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    hub.until("the run that ended at once", || async {
        tick(&hub).await;
        count(&states(&hub).await, RunState::Succeeded) == 1
    })
    .await;
    // The test goes to the last run at a later look of the runner: that
    // start is waited for, and whether more follow is seen after it.
    hub.until("the test start of the last run", || async {
        tick(&hub).await;
        runs.iter().map(|id| starts_of(&hub, *id)).sum::<usize>() >= 3
    })
    .await;
    a_while(&hub).await;
    let now = states(&hub).await;
    assert_eq!(count(&now, RunState::Failed), 1, "{now:?}");
    assert_eq!(count(&now, RunState::Succeeded), 1, "{now:?}");
    assert_eq!(count(&now, RunState::Queued), 1, "{now:?}");
    assert_eq!(runs.iter().map(|id| starts_of(&hub, *id)).sum::<usize>(), 3);
    assert!(openseat_exec::Backend::runtime_refusal(&hub.fake).is_some());
    let last = runs[now.iter().position(|s| *s == RunState::Queued).unwrap()];
    assert_eq!(starts_of(&hub, last), 1, "the test went to the next run");
    assert_eq!(hub.deployer.run(last).await.unwrap().attempt, 1);

    hub.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    let ran = ended(&hub, last).await;
    assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
    assert_eq!(ran.attempt, 1, "{ran:?}");
}

/// C151(7): the test start of a standing refusal goes to each waiting
/// run in turn, not to two of them. With three runs held and every test
/// start unseen, three tries start each run once, and six start each
/// twice; every run keeps its attempt. Mutation caught: the turn kept
/// only for the run tested last (the first and second run then take the
/// tests by turns, and the third is never tried).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_test_start_goes_to_each_of_three_waiting_runs_in_turn() {
    let hub = Hub::new().await;
    let spaces = [
        script(&hub, "daily", "").await,
        script(&hub, "weekly", "").await,
        script(&hub, "monthly", "").await,
    ];
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    hub.fake
        .set_runtime_refusal(Some("no source of liveness sees the containers"));
    let mut runs = Vec::new();
    for space in &spaces {
        runs.push(request(&hub, space.id).await.id);
    }
    a_while(&hub).await;
    let starts = |hub: &Hub| {
        runs.iter()
            .map(|id| starts_of(hub, *id))
            .collect::<Vec<_>>()
    };
    assert_eq!(starts(&hub), [0, 0, 0]);
    for tries in 1..=6 {
        openseat_exec::Backend::retry_runtime(&hub.fake)
            .await
            .unwrap();
        hub.until(
            "the test start to be asked and its run to wait again",
            || async {
                tick(&hub).await;
                let mut waiting = 0;
                for id in &runs {
                    if hub.deployer.run(*id).await.unwrap().state == RunState::Queued {
                        waiting += 1;
                    }
                }
                starts(&hub).iter().sum::<usize>() == tries && waiting == 3
            },
        )
        .await;
        a_while(&hub).await;
        assert_eq!(starts(&hub).iter().sum::<usize>(), tries, "one start a try");
        if tries % 3 == 0 {
            assert_eq!(starts(&hub), [tries / 3; 3], "each run had its turn");
        }
    }
    for id in &runs {
        let run = hub.deployer.run(*id).await.unwrap();
        assert_eq!(run.attempt, 1, "{run:?}");
        assert_eq!(run.state, RunState::Queued, "{run:?}");
    }
    hub.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&hub.fake)
        .await
        .unwrap();
    for id in &runs {
        let ran = ended(&hub, *id).await;
        assert_eq!(ran.state, RunState::Succeeded, "{ran:?}");
        assert_eq!(ran.attempt, 1, "{ran:?}");
    }
}

/// C149(4): a render of a deployment is not held while its backend
/// refuses its runtime. It is refused at once, the deployment fails with
/// `backend.runtime_refused`, and nothing is tried again; when the render
/// is the start let through as the test and is not seen, it fails the
/// same way. Mutations caught: the render held (the deployment then
/// stays in its start phase with no sign, and holds the space's other
/// changes); the unseen test render put back to wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_render_fails_at_once_while_its_backend_refuses_its_runtime() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .set_runtime_refusal(Some("no source of liveness sees the containers"));
    for test in [false, true] {
        if test {
            openseat_exec::Backend::retry_runtime(&hub.fake)
                .await
                .unwrap();
        }
        let begun = hub
            .begin(space.id, &document_files(&project, "# One\n"))
            .await;
        let failed = hub.finish_as_time_passes(begun.id).await;
        assert_eq!(failed.state, DeploymentState::Failed, "test: {test}");
        let error = hub.deployer.deployment_error(&failed).unwrap();
        assert_eq!(error.code, ErrorCode::BackendRuntimeRefused, "{error:?}");
        let run = hub.deployer.run(failed.run_id.unwrap()).await.unwrap();
        assert_eq!(run.trigger, RunTrigger::Deploy);
        assert_eq!(run.state, RunState::Failed, "{run:?}");
        assert_eq!(run.reason, Some(ErrorCode::BackendRuntimeRefused));
        assert_eq!(starts_of(&hub, run.id), 1, "asked once, not held");
        assert_eq!(
            hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
            if test { 2 } else { 1 },
            "a render is not tried again"
        );
        assert_eq!(hub.reload(space.id).await.active_version_id, None);
        assert!(
            openseat_exec::Backend::runtime_refusal(&hub.fake).is_some(),
            "the refusal stands"
        );
    }
}

/// C156(1), C154(1): a start that failed after the backend had started
/// the run leaves the backend's record of it, kept until the Hub removes
/// it. When that removal fails, and its tries in the background run out,
/// the record is not left for ever: the next sweep of left runs finds
/// the run by its directory and removes the record through the backend.
/// The run ends lost, with its attempt used. Mutation caught: the sweep
/// not asking the backend for a run that is over (the record then stays,
/// and holds the space's move).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_record_whose_removal_failed_is_removed_by_the_next_sweep() {
    let hub = Hub::with(with_runs(RunLimits {
        remove_retries: 0,
        ..RunLimits::default()
    }))
    .await;
    let space = script(&hub, "nightly", "").await;
    hub.fake
        .set_run_behaviour(RunBehaviour::StartFailsKept(Error::new(
            ErrorCode::BackendRuntimeUnavailable,
            "the run's container was not started",
        )));
    hub.fake.fail_run_removals(1);
    let run = request(&hub, space.id).await;
    let lost = ended(&hub, run.id).await;
    assert_eq!(lost.state, RunState::Lost, "{lost:?}");
    assert_eq!(lost.attempt, 1, "{lost:?}");
    hub.until("the runner's removal to have failed", || async {
        removals_of(&hub, run.id) == 1 && !hub.deployer.run_in_hand(run.id)
    })
    .await;
    let target = openseat_exec::RunRef {
        run_id: run.id,
        instance_id: lost.instance_id.clone().unwrap(),
    };
    assert_eq!(
        openseat_exec::Backend::run_was_started(&hub.fake, &target).await,
        Some(true),
        "the backend still holds its record"
    );
    // The `podman` kind keeps the run's directory beside its record
    // (its own test states that); the fake backend makes none, so the
    // test puts it there.
    std::fs::create_dir_all(hub.layout.run_scratch(run.id)).unwrap();
    let swept = hub.deployer.sweep_runs().await.unwrap();
    assert_eq!(swept.removed, [run.id], "{swept:?}");
    assert_eq!(
        openseat_exec::Backend::run_was_started(&hub.fake, &target).await,
        Some(false),
        "the record is removed"
    );
    assert!(!hub.layout.run_scratch(run.id).exists());
}

/// C153(6): a deployment's render whose start waited too long at the
/// kind's gate, beside the test of untried sources, with no refusal
/// standing, is asked once more, as a service's candidate is: the
/// deployment goes on when that start is made. A render answered so
/// twice fails its deployment with the refusal's own code, and is not
/// asked a third time. The second asking is under a new instance id,
/// which the run's row then names (C154(3)). Mutations caught: the
/// render failed at the first such answer; the render asked without end;
/// the second asking under the first one's id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_render_that_waited_too_long_at_the_gate_is_asked_once_more() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .set_run_behaviour(RunBehaviour::succeeds(&[("index.html", "<p>One</p>")]));

    hub.fake.refuse_at_gate(1);
    let begun = hub
        .begin(space.id, &document_files(&project, "# One\n"))
        .await;
    let done = hub.finish_as_time_passes(begun.id).await;
    assert_eq!(done.state, DeploymentState::Succeeded, "{done:?}");
    let run = hub.deployer.run(done.run_id.unwrap()).await.unwrap();
    assert_eq!(run.trigger, RunTrigger::Deploy);
    assert_eq!(run.state, RunState::Succeeded, "{run:?}");
    assert_eq!(run.attempt, 1, "{run:?}");
    assert_eq!(starts_of(&hub, run.id), 2, "asked once more");
    let asked_as = hub.fake.started_as(run.id);
    assert_ne!(asked_as[0], asked_as[1], "under a new instance id");
    assert_eq!(run.instance_id.as_ref(), Some(&asked_as[1]), "{run:?}");
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1
    );

    hub.fake.refuse_at_gate(5);
    let begun = hub
        .begin(space.id, &document_files(&project, "# Two\n"))
        .await;
    let failed = hub.finish_as_time_passes(begun.id).await;
    assert_eq!(failed.state, DeploymentState::Failed, "{failed:?}");
    let error = hub.deployer.deployment_error(&failed).unwrap();
    assert_eq!(error.code, ErrorCode::BackendRuntimeRefused, "{error:?}");
    let run = hub.deployer.run(failed.run_id.unwrap()).await.unwrap();
    assert_eq!(run.state, RunState::Failed, "{run:?}");
    assert_eq!(starts_of(&hub, run.id), 2, "asked twice, and no more");
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        2,
        "a render is not tried again"
    );
    assert!(openseat_exec::Backend::runtime_refusal(&hub.fake).is_none());
}

/// C146(4): the retry of a refused run is not started on the backend while
/// the refusal stands, and the job's retries bound it as any other: with
/// none, the run that had started is not tried again, also after the
/// refusal has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_runtime_was_refused_after_its_start_has_only_the_jobs_retries() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::StartedThenRefused("refused".to_owned()));
    let first = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(
        first.reason,
        Some(ErrorCode::BackendRuntimeRefused),
        "{first:?}"
    );
    hub.fake.set_runtime_refusal(None);
    for _ in 0..200 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1,
        "no retries: not tried again"
    );
}

/// C147(1): a start the backend's kind refused before it made anything,
/// for a passing state of the host (a keep tag that could not be added, a
/// space's data in the middle of a move), says so: the run keeps the
/// refusal's code, counts no unit of unknown state, is not given up, asks
/// the backend to stop or remove nothing, and is tried again under the
/// job's retries. Mutation caught: the mark not read (the run is then lost
/// and given up, beside a unit of unknown state).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_a_kind_refused_before_it_made_anything_is_tried_again() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 2\n").await;
    for (code, why) in [
        (
            ErrorCode::BackendRuntimeUnavailable,
            "the keep tag of the image cannot be added now; nothing was started",
        ),
        (
            ErrorCode::BackendRuntimeRefused,
            "a run of the space is refused: its data is in the middle of a move",
        ),
    ] {
        hub.fake.push_run_behaviour(RunBehaviour::StartFails(
            openseat_exec::error::mark_not_started(Error::new(code, why)),
        ));
    }
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    let first = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(first.state, RunState::Failed, "{first:?}");
    assert_eq!(first.reason, Some(ErrorCode::BackendRuntimeUnavailable));
    assert!(
        !first
            .message
            .clone()
            .unwrap_or_default()
            .contains("not tried again"),
        "{first:?}"
    );
    let second = ended(&hub, runs_of(&hub, space.id, 2).await[0].id).await;
    assert_eq!(
        second.reason,
        Some(ErrorCode::BackendRuntimeRefused),
        "{second:?}"
    );
    assert_eq!(second.attempt, 2);
    let third = ended(&hub, runs_of(&hub, space.id, 3).await[0].id).await;
    assert_eq!(third.state, RunState::Succeeded, "{third:?}");
    assert!(
        hub.store
            .stray_units(space.id, hub.now())
            .await
            .unwrap()
            .is_empty()
    );
    for run in [first.id, second.id] {
        assert!(
            !hub.fake.calls().iter().any(|call| matches!(
                call,
                Call::StopRun { run: id } if *id == run
            )),
            "nothing is stopped for a start that made nothing"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_few_looks_that_find_nothing_out_after_the_time_limit_do_not_give_a_run_up() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nrun_timeout = \"1m\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    // The Hub looks again long after the run's time limit, as after it was
    // down for a while, and the helper is busy at its first looks.
    hub.fake.fail_run_status(Some(could_not_find_out()));
    hub.clock.advance(Duration::from_secs(600));
    hub.breathe().await;
    for _ in 0..3 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.deployer.run(going.id).await.unwrap().state,
        RunState::Running
    );
    // The result waited on the disk: the run ends as it ended.
    hub.fake.fail_run_status(None);
    assert!(hub.fake.end_run(going.id, RunEnd::Success, Some(0)));
    assert_eq!(ended(&hub, going.id).await.state, RunState::Succeeded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_output_finds_the_disk_full_fails_is_not_retried_and_changes_nothing_served() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "[job]\nretries = 2\n");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let first = current(&hub, space.id).await.unwrap();

    hub.fake.set_run_behaviour(RunBehaviour::Ends {
        end: RunEnd::Success,
        exit_code: Some(0),
        output: FakeOutput::NoSpace(
            "cannot write the copy of `index.html`: No space left on device".into(),
        ),
    });
    let run = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.reason, Some(ErrorCode::StorageNoSpace));
    assert_eq!(run.exit_code, Some(0));
    let message = run.message.clone().unwrap_or_default();
    assert!(message.contains("the disk is full"), "{message}");
    assert!(message.contains("No space left on device"), "{message}");
    // Not retried, although `retries` would retry a failed run.
    for _ in 0..200 {
        tick(&hub).await;
    }
    let runs = hub.store.list_runs(space.id, None, 10).await.unwrap();
    assert!(
        runs.iter().all(|r| r.trigger != RunTrigger::Retry),
        "{runs:?}"
    );
    assert_eq!(runs.len(), 2, "{runs:?}");
    // What the space serves is what it served before.
    assert_eq!(current(&hub, space.id).await.unwrap().id, first.id);
    assert_eq!(page(&hub, space.id, "index.html"), "one");
    assert_eq!(state(&hub, space.id).await, SpaceState::Ready);
    assert!(hub.fake.running_runs().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_given_up_while_its_unit_may_still_run_is_not_retried_and_publishes_nothing() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "[job]\nretries = 2\n");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let first = current(&hub, space.id).await.unwrap();

    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    // The helper's record says it is not this run, and systemd cannot be
    // asked to stop its unit either.
    hub.fake.fail_stops_of(going.id);
    hub.fake.fail_run_status(Some(not_this_run()));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Lost);
    assert_eq!(run.reason, Some(ErrorCode::RunLost));
    let message = run.message.clone().unwrap_or_default();
    assert!(message.contains("is not tried again"), "{message}");
    assert!(message.contains("could not be stopped either"), "{message}");
    assert!(message.contains("its output is not published"), "{message}");
    // Its space keeps counting the unit, which may still be running, until
    // its time limit has surely ended it (M2 of the second review); in the
    // database, so that a Hub that restarts counts it too.
    let stray = hub.store.stray_units(space.id, hub.now()).await.unwrap();
    assert_eq!(
        stray.iter().map(|u| u.run_id).collect::<Vec<_>>(),
        [going.id],
        "{stray:?}"
    );
    assert_eq!(Some(&stray[0].instance_id), run.instance_id.as_ref());
    // Exactly its start, its own time limit (the default hour), the
    // grace of a stop (10 seconds) and a minute.
    assert_eq!(run.time_limit, Some(3_600_000));
    assert_eq!(
        stray[0].until,
        run.started_at.unwrap() + 3_600_000 + 10_000 + 60_000,
        "{stray:?}"
    );
    assert!(
        hub.store
            .stray_units(space.id, stray[0].until)
            .await
            .unwrap()
            .is_empty()
    );
    // Its unit goes on, and the run is not started a second time beside
    // it: `retries` does not apply to a run that may still be running.
    hub.fake.fail_run_status(None);
    for _ in 0..200 {
        tick(&hub).await;
    }
    assert!(hub.fake.running_runs().contains(&going.id));
    let runs = hub.store.list_runs(space.id, None, 10).await.unwrap();
    assert!(
        runs.iter().all(|r| r.trigger != RunTrigger::Retry),
        "{runs:?}"
    );
    assert_eq!(
        runs.len(),
        2,
        "the render of the deployment and this run: {runs:?}"
    );

    // When the unit ends by itself, what it leaves is not taken over.
    assert!(hub.fake.end_run(going.id, RunEnd::Success, Some(0)));
    for _ in 0..20 {
        tick(&hub).await;
    }
    assert_eq!(current(&hub, space.id).await.unwrap().id, first.id);
    assert_eq!(page(&hub, space.id, "index.html"), "one");
    let kept: Vec<bool> = hub
        .fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::FinishRun { run, keep_output } if run == going.id => Some(keep_output),
            _ => None,
        })
        .collect();
    assert!(
        !kept.is_empty() && kept.iter().all(|keep| !keep),
        "{kept:?}"
    );
    // Once a stop works, the unit is known to be gone and no longer counts.
    assert!(
        !hub.store
            .stray_units(space.id, hub.now())
            .await
            .unwrap()
            .is_empty()
    );
    hub.fake.allow_stops_of(going.id);
    hub.until("the stray unit to be forgotten", || async {
        tick(&hub).await;
        hub.store
            .stray_units(space.id, hub.now())
            .await
            .unwrap()
            .is_empty()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_without_a_type_becomes_a_document_rendered_by_its_first_deployment() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space_with(
            &"report".parse().unwrap(),
            "",
            None,
            None,
            openseat_deploy::NewOwner::User(hub.user),
            Some("Report".to_owned()),
        )
        .await
        .unwrap()
        .0;
    assert!(!space.has_type());
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("report.html", "<p>one</p>")]));
    let deployment = hub
        .deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let space = hub.reload(space.id).await;
    assert_eq!(space.content_type, "quarto");
    assert_eq!(space.kind, openseat_store::model::SpaceKind::Job);
    let run = hub.deployer.run(deployment.run_id.unwrap()).await.unwrap();
    assert_eq!(run.trigger, RunTrigger::Deploy);
    assert_eq!(run.state, RunState::Succeeded);
    assert_eq!(page(&hub, space.id, "report.html"), "<p>one</p>");
    assert_eq!(state(&hub, space.id).await, SpaceState::Ready);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_document_is_rendered_by_its_deployment_and_served_when_it_succeeds() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("report.html", "<p>one</p>")]));
    let deployment = hub
        .deploy(space.id, &document_files(&project, "# One\n"))
        .await;

    let version = hub.active_version(space.id).await;
    let output = current(&hub, space.id).await.unwrap();
    assert_eq!(output.version_id, version.id);
    assert_eq!(output.version_number, 1);
    // The only page is the index, whatever its name.
    assert_eq!(output.index_file, "report.html");
    assert_eq!(output.file_count, 1);
    assert_eq!(page(&hub, space.id, "report.html"), "<p>one</p>");
    assert_eq!(state(&hub, space.id).await, SpaceState::Ready);

    let run = hub.deployer.run(deployment.run_id.unwrap()).await.unwrap();
    assert_eq!(run.trigger, RunTrigger::Deploy);
    assert_eq!(run.state, RunState::Succeeded);
    assert_eq!(run.version_id, version.id);
    assert_eq!(output.run_id, run.id);

    let spec = hub.fake.run_specs().pop().unwrap();
    assert_eq!(
        spec.command,
        [
            "/opt/quarto/bin/quarto",
            "render",
            "./report.qmd",
            "--output-dir",
            hub.layout.run_output(run.id).to_str().unwrap()
        ]
    );
    // The document is rendered in a copy of the bundle it may write to.
    assert_eq!(spec.work_path, Some(hub.layout.run_work(run.id)));
    assert_eq!(spec.workdir, hub.layout.run_work(run.id));
    assert_eq!(spec.output_path, Some(hub.layout.run_output(run.id)));
    assert_eq!(
        spec.tool_paths,
        [std::path::PathBuf::from("/opt/quarto/bin")]
    );
    assert_eq!(spec.env["HOME"], "/tmp/home");
    // The output is where outputs are kept, not where the run wrote it.
    let StaticContent::Output(dir) = served(&hub, space.id) else {
        panic!("no output");
    };
    assert_eq!(dir.path, hub.layout.output(space.id, output.id));
    assert_eq!(dir.index_file, "report.html");
    assert!(!hub.layout.run_output(run.id).exists());
    assert_eq!(hub.starts(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_render_that_fails_leaves_what_was_served() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");

    // The first deployment fails: the space has no version at all.
    hub.fake.push_run_behaviour(RunBehaviour::fails(1));
    let begun = hub
        .begin(space.id, &document_files(&project, "# Bad\n"))
        .await;
    let failed = hub.finish_as_time_passes(begun.id).await;
    assert_eq!(failed.state, DeploymentState::Failed);
    let error = hub.deployer.deployment_error(&failed).unwrap();
    assert_eq!(error.code, ErrorCode::RunFailed);
    assert!(error.message.contains("code 1"), "{}", error.message);
    assert_eq!(hub.reload(space.id).await.active_version_id, None);
    assert_eq!(state(&hub, space.id).await, SpaceState::NotDeployed);
    assert_eq!(served(&hub, space.id), StaticContent::NoOutput);
    let run = hub.deployer.run(failed.run_id.unwrap()).await.unwrap();
    assert_eq!(run.state, RunState::Failed);
    // A deployment's render is not retried.
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1
    );

    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "good")]));
    hub.deploy(space.id, &document_files(&project, "# Good\n"))
        .await;
    let version = hub.active_version(space.id).await;
    let output = current(&hub, space.id).await.unwrap();

    // Then each way a render can go wrong, one after the other.
    let ways: Vec<(RunBehaviour, ErrorCode)> = vec![
        (RunBehaviour::fails(2), ErrorCode::RunFailed),
        (
            RunBehaviour::Ends {
                end: RunEnd::TimedOut,
                exit_code: None,
                output: FakeOutput::Files(Vec::new()),
            },
            ErrorCode::RunTimedOut,
        ),
        (
            RunBehaviour::Ends {
                end: RunEnd::Success,
                exit_code: Some(0),
                output: FakeOutput::Refused("`a/link` is a symbolic link".into()),
            },
            ErrorCode::RunOutputRefused,
        ),
        (
            RunBehaviour::Ends {
                end: RunEnd::Success,
                exit_code: Some(0),
                output: FakeOutput::TooLarge("more than 1 GiB".into()),
            },
            ErrorCode::RunOutputTooLarge,
        ),
        (
            RunBehaviour::Ends {
                end: RunEnd::Success,
                exit_code: Some(0),
                output: FakeOutput::NoSpace("No space left on device".into()),
            },
            ErrorCode::StorageNoSpace,
        ),
        (RunBehaviour::Lost, ErrorCode::RunLost),
        // A render that leaves no page at all.
        (RunBehaviour::succeeds(&[]), ErrorCode::RunOutputRefused),
    ];
    for (behaviour, code) in ways {
        hub.fake.push_run_behaviour(behaviour);
        let begun = hub
            .begin(space.id, &document_files(&project, "# Worse\n"))
            .await;
        let failed = hub.finish_as_time_passes(begun.id).await;
        assert_eq!(failed.state, DeploymentState::Failed, "{code:?}");
        assert_eq!(
            hub.deployer.deployment_error(&failed).unwrap().code,
            code,
            "{:?}",
            hub.deployer.deployment_error(&failed)
        );
        // The version, the output and the page are those of before.
        assert_eq!(hub.active_version(space.id).await.id, version.id);
        assert_eq!(current(&hub, space.id).await.unwrap().id, output.id);
        assert_eq!(page(&hub, space.id, "index.html"), "good");
        assert_eq!(state(&hub, space.id).await, SpaceState::Ready);
    }
    assert!(hub.fake.running_runs().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_is_cancelled_while_it_renders_stops_the_render() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let version = hub.active_version(space.id).await;

    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let begun = hub
        .begin(space.id, &document_files(&project, "# Two\n"))
        .await;
    hub.until("the render to start", || async {
        hub.fake.running_runs().len() == 1
    })
    .await;
    let run = hub.fake.running_runs()[0];
    // A render does not stand in the way of a run of the active version,
    // nor is it refused because of one.
    assert_eq!(state(&hub, space.id).await, SpaceState::Running);
    hub.deployer.cancel_deployment(begun.id).await.unwrap();
    let ended_deployment = hub.finish_as_time_passes(begun.id).await;
    assert_eq!(ended_deployment.state, DeploymentState::Cancelled);
    assert_eq!(
        hub.deployer.run(run).await.unwrap().state,
        RunState::Cancelled
    );
    assert!(hub.fake.running_runs().is_empty());
    assert_eq!(hub.active_version(space.id).await.id, version.id);
    assert_eq!(page(&hub, space.id, "index.html"), "<p>fake</p>");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_publishes_its_output_and_a_failed_one_does_not() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let first = current(&hub, space.id).await.unwrap();

    hub.fake.push_run_behaviour(RunBehaviour::succeeds(&[
        ("index.html", "two"),
        ("site/data.csv", "a,b\n"),
    ]));
    let run = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(run.state, RunState::Succeeded);
    let second = current(&hub, space.id).await.unwrap();
    assert_eq!(second.run_id, run.id);
    assert_eq!(page(&hub, space.id, "index.html"), "two");
    assert_eq!(page(&hub, space.id, "site/data.csv"), "a,b\n");
    assert_eq!(
        hub.events.kinds("output.").last().unwrap(),
        "output.published"
    );
    // The one before is kept, and marked as superseded.
    let kept = hub.store.output(first.id).await.unwrap().unwrap();
    assert!(kept.superseded_at.is_some());
    assert!(hub.layout.output(space.id, first.id).is_dir());

    hub.fake.push_run_behaviour(RunBehaviour::fails(1));
    let run = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(current(&hub, space.id).await.unwrap().id, second.id);
    assert_eq!(page(&hub, space.id, "index.html"), "two");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_run_that_ends_later_does_not_replace_newer_output() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "[job]\nconcurrency = \"allow\"\n");
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;

    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let older = request(&hub, space.id).await;
    until_running(&hub, older.id).await;
    let newer = request(&hub, space.id).await;
    until_running(&hub, newer.id).await;
    hub.fake.end_run(newer.id, RunEnd::Success, Some(0));
    assert_eq!(ended(&hub, newer.id).await.state, RunState::Succeeded);
    let published = current(&hub, space.id).await.unwrap();
    assert_eq!(published.run_id, newer.id);

    hub.fake.end_run(older.id, RunEnd::Success, Some(0));
    let older = ended(&hub, older.id).await;
    // It succeeded, and says why nobody sees its output.
    assert_eq!(older.state, RunState::Succeeded);
    assert!(older.message.unwrap().contains("not published"));
    assert_eq!(current(&hub, space.id).await.unwrap().id, published.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_of_a_version_that_is_no_longer_active_publishes_nothing() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;

    hub.fake.push_run_behaviour(RunBehaviour::Hangs);
    let run = request(&hub, space.id).await;
    until_running(&hub, run.id).await;
    // Meanwhile a new version is deployed and rendered.
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    let begun = hub
        .begin(space.id, &document_files(&project, "# Two\n"))
        .await;
    let done = hub.finish_as_time_passes(begun.id).await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    let second = hub.active_version(space.id).await;
    assert_eq!(second.number, 2);

    hub.fake.end_run(run.id, RunEnd::Success, Some(0));
    let run = ended(&hub, run.id).await;
    assert_eq!(run.state, RunState::Succeeded);
    assert_eq!(run.version_number, 1);
    assert!(run.message.unwrap().contains("not published"));
    let served = current(&hub, space.id).await.unwrap();
    assert_eq!(served.version_id, second.id);
    assert_eq!(page(&hub, space.id, "index.html"), "two");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_serves_the_output_the_version_had() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let first = hub.active_version(space.id).await;
    let first_output = current(&hub, space.id).await.unwrap();
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    hub.deploy(space.id, &document_files(&project, "# Two\n"))
        .await;
    assert_eq!(page(&hub, space.id, "index.html"), "two");
    let renders = hub.fake.run_specs().len();

    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            u32::try_from(first.number).unwrap(),
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    assert_eq!(hub.succeeded(&change).await.state, ChangeState::Succeeded);
    assert_eq!(hub.active_version(space.id).await.id, first.id);
    assert_eq!(current(&hub, space.id).await.unwrap().id, first_output.id);
    assert_eq!(page(&hub, space.id, "index.html"), "one");
    // Nothing was rendered for it.
    assert_eq!(hub.fake.run_specs().len(), renders);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_to_a_version_without_output_renders_it_first() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "[retention]\noutputs_kept = 1\n");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let first = hub.active_version(space.id).await;
    let first_output = current(&hub, space.id).await.unwrap();
    for text in ["two", "three"] {
        hub.fake
            .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", text)]));
        hub.deploy(space.id, &document_files(&project, text)).await;
    }
    let third = hub.active_version(space.id).await;
    // The first version's output is beyond what is kept, once the time
    // a page may still be loading from it has passed.
    hub.clock.advance(Duration::from_secs(11 * 60));
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.outputs, 1, "{report:?}");
    assert_eq!(hub.store.output(first_output.id).await.unwrap(), None);
    assert!(!hub.layout.output(space.id, first_output.id).exists());

    // A render that fails: the rollback fails and nothing changes.
    hub.fake.push_run_behaviour(RunBehaviour::fails(1));
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            u32::try_from(first.number).unwrap(),
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    let failed = loop {
        let now = hub.store.change(change.id).await.unwrap().unwrap();
        if now.state.is_terminal() {
            break now;
        }
        tick(&hub).await;
    };
    assert_eq!(failed.state, ChangeState::Failed);
    assert_eq!(
        hub.deployer.change_error(&failed).unwrap().code,
        ErrorCode::RunFailed
    );
    assert_eq!(hub.active_version(space.id).await.id, third.id);
    assert_eq!(page(&hub, space.id, "index.html"), "three");

    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one again")]));
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            u32::try_from(first.number).unwrap(),
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    let done = loop {
        let now = hub.store.change(change.id).await.unwrap().unwrap();
        if now.state.is_terminal() {
            break now;
        }
        tick(&hub).await;
    };
    assert_eq!(
        done.state,
        ChangeState::Succeeded,
        "{:?}",
        hub.deployer.change_error(&done)
    );
    assert_eq!(hub.active_version(space.id).await.id, first.id);
    assert_eq!(page(&hub, space.id, "index.html"), "one again");
    let output = current(&hub, space.id).await.unwrap();
    assert_eq!(output.version_id, first.id);
    let run = hub.deployer.run(output.run_id).await.unwrap();
    assert_eq!(run.trigger, RunTrigger::Rollback);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outputs_beyond_what_is_kept_are_deleted_but_never_the_last_two() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "[retention]\noutputs_kept = 1\n");
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let mut outputs = vec![current(&hub, space.id).await.unwrap()];
    for _ in 0..3 {
        let run = ended(&hub, request(&hub, space.id).await.id).await;
        assert_eq!(run.state, RunState::Succeeded);
        outputs.push(current(&hub, space.id).await.unwrap());
    }
    // Four outputs and none is old enough to go.
    hub.deployer.run_once(hub.now()).await;
    assert_eq!(hub.store.list_outputs(space.id).await.unwrap().len(), 4);

    hub.clock.advance(Duration::from_secs(11 * 60));
    let report = hub.deployer.run_once(hub.now()).await;
    assert_eq!(report.outputs, 2, "{report:?}");
    let kept: Vec<_> = hub
        .store
        .list_outputs(space.id)
        .await
        .unwrap()
        .into_iter()
        .map(|o| o.id)
        .collect();
    // The current one and the one before it, though one is to be kept.
    assert_eq!(kept.len(), 2);
    assert!(kept.contains(&outputs[3].id) && kept.contains(&outputs[2].id));
    for gone in &outputs[..2] {
        assert!(!hub.layout.output(space.id, gone.id).exists());
    }
    assert!(hub.layout.output(space.id, outputs[2].id).is_dir());
    assert_eq!(page(&hub, space.id, "index.html"), "<p>fake</p>");
    assert_eq!(hub.events.kinds("output.deleted").len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_records_beyond_what_is_kept_are_deleted() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[retention]\nruns_kept = 3\n").await;
    let mut runs = Vec::new();
    for _ in 0..5 {
        runs.push(ended(&hub, request(&hub, space.id).await.id).await.id);
    }
    hub.deployer.run_once(hub.now()).await;
    let kept: Vec<RunId> = hub
        .store
        .list_runs(space.id, None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|run| run.id)
        .collect();
    assert_eq!(kept, [runs[4], runs[3], runs[2]]);
    assert_eq!(
        hub.deployer.run(runs[0]).await.unwrap_err().code,
        ErrorCode::RequestNotFound
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_hub_takes_up_the_runs_it_finds() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nconcurrency = \"queue\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    let waiting = request(&hub, space.id).await;

    // The Hub stops; the run goes on and ends while nobody looks.
    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    host.fake.end_run(going.id, RunEnd::Failed, Some(7));

    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.watched, vec![going.id]);
    assert!(report.abandoned.is_empty());
    assert_eq!(report.waiting, 1);
    hub.deployer.load_outputs().await.unwrap();
    hub.deployer.start_runner();

    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.exit_code, Some(7));
    // It was started once only.
    let starts = hub.fake.run_specs();
    assert_eq!(starts.iter().filter(|s| s.run_id == going.id).count(), 1);
    until_running(&hub, waiting.id).await;
    hub.fake.end_run(waiting.id, RunEnd::Success, Some(0));
    assert_eq!(ended(&hub, waiting.id).await.state, RunState::Succeeded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_hub_serves_the_output_and_ends_a_render_left_behind() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let version = hub.active_version(space.id).await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let begun = hub
        .begin(space.id, &document_files(&project, "# Two\n"))
        .await;
    hub.until("the render to start", || async {
        hub.fake.running_runs().len() == 1
    })
    .await;
    let render = hub.fake.running_runs()[0];

    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.abandoned, vec![render]);
    hub.deployer.load_outputs().await.unwrap();
    hub.deployer.start_runner();

    let run = hub.deployer.run(render).await.unwrap();
    assert_eq!(run.state, RunState::Cancelled);
    assert!(hub.fake.running_runs().is_empty());
    assert_eq!(
        hub.deployment(begun.id).await.state,
        DeploymentState::Failed
    );
    assert_eq!(hub.active_version(space.id).await.id, version.id);
    assert_eq!(page(&hub, space.id, "index.html"), "one");
    assert_eq!(state(&hub, space.id).await, SpaceState::Ready);
}

/// M2 of the second review: a render left behind whose unit cannot be
/// stopped keeps counting for its space after its run has ended, also
/// across a further restart of the Hub.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_render_left_behind_that_cannot_be_stopped_still_counts_for_its_space() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.begin(space.id, &document_files(&project, "# Two\n"))
        .await;
    hub.until("the render to start", || async {
        hub.fake.running_runs().len() == 1
    })
    .await;
    let render = hub.fake.running_runs()[0];
    hub.fake.fail_stops_of(render);

    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.abandoned, vec![render]);
    let run = hub.deployer.run(render).await.unwrap();
    assert!(run.state.is_terminal(), "{run:?}");
    assert!(hub.fake.running_runs().contains(&render));
    let stray = |hub: &Hub| {
        let store = hub.store.clone();
        let now = hub.now();
        async move {
            store
                .stray_units(space.id, now)
                .await
                .unwrap()
                .into_iter()
                .map(|u| u.run_id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(stray(&hub).await, [render]);

    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    hub.deployer.resume_runs().await.unwrap();
    assert_eq!(stray(&hub).await, [render]);
}

/// The backend was asked to start this run, and its record says so: the
/// message says that the backend was asked to start the run, not that the
/// run was started, and never that no record of the start was found
/// (C123(4), C128(6)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_was_lost_with_its_host_is_recorded_as_lost() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    // The host restarted: neither a unit nor a result.
    host.fake.lose_run(going.id);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    hub.deployer.resume_runs().await.unwrap();
    hub.deployer.start_runner();
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Lost);
    assert_eq!(run.reason, Some(ErrorCode::RunLost));
    let message = run.message.unwrap_or_default();
    assert!(
        message.contains("the backend was asked to start the run"),
        "{message}"
    );
    assert!(!message.contains("the run was started"), "{message}");
    assert!(!message.contains("no record of its start"), "{message}");
}

/// A run is recorded `running` before its backend is asked to start it.
/// A Hub that stops in between leaves a run that the store says is going
/// and that nothing started. The next Hub finds no unit and no result: the
/// run is lost, whatever its time limit, and its message says that no
/// record of its start was found, which is all the backend can say; not
/// that the Hub surely stopped before the start (C128(6)). Seeing a run
/// `running` is not seeing its script run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_start_a_stopped_hub_cut_off_is_recorded_as_lost() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nrun_timeout = \"3s\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.fake.hold_run_starts(true);
    let going = request(&hub, space.id).await;
    hub.until("the run to be recorded running", || async {
        hub.deployer.run(going.id).await.unwrap().state == RunState::Running
    })
    .await;
    // The store says running; the backend was asked for nothing.
    assert!(hub.fake.running_runs().is_empty());
    assert!(
        !hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::StartRun { run } if *run == going.id))
    );

    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.watched, vec![going.id]);
    hub.deployer.start_runner();
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Lost, "{run:?}");
    assert_eq!(run.reason, Some(ErrorCode::RunLost));
    let message = run.message.unwrap_or_default();
    assert!(
        message.contains("no record of its start was found"),
        "{message}"
    );
    assert!(!message.contains("was asked to start"), "{message}");
    assert!(
        !message.contains("the Hub stopped before the run was started"),
        "{message}"
    );
    // The run is not started by the Hub that took it up.
    assert!(hub.fake.running_runs().is_empty());
    // The task of the Hub that stopped is let go; it is released.
    hub.fake.hold_run_starts(false);
}

/// The end of a run is stored before its backend is asked to remove it
/// (C128(5)). A Hub that stops between the two leaves a run that is over,
/// with its real end, never one still `running` whose traces are gone and
/// that the next Hub could only call lost. The next Hub's sweep removes
/// what is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_stopped_between_a_runs_end_and_its_removal_leaves_an_ended_run() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    let scratch = hub.layout.run_scratch(going.id);
    std::fs::create_dir_all(scratch.join("output")).unwrap();
    // The Hub stops where it asks for the removal.
    hub.backend.hold_removals(true);
    assert!(hub.fake.end_run(going.id, RunEnd::Success, Some(0)));
    for _ in 0..4000 {
        if hub.backend.removals_held() > 0 {
            break;
        }
        tick(&hub).await;
    }
    assert_eq!(hub.backend.removals_held(), 1, "the removal was asked");
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Succeeded, "{run:?}");
    assert!(scratch.exists());
    assert!(!hub.fake.removed_runs().contains(&going.id));

    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    host.backend.hold_removals(false);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert!(report.watched.is_empty(), "{report:?}");
    let swept = hub.deployer.sweep_runs().await.unwrap();
    assert_eq!(swept.removed, vec![going.id], "{swept:?}");
    assert!(!scratch.exists());
    assert!(hub.fake.removed_runs().contains(&going.id));
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Succeeded, "{run:?}");
}

/// A run found going on a stopped backend whose cancel fails at a start
/// does not keep the Hub from starting, and is not left going with only a
/// line in the log: `admin status` names it, and each pass of the
/// scheduler cancels it again until it is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_of_a_stopped_backend_whose_cancel_failed_is_cancelled_again() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    hub.until("the first Hub's start to be over", || async {
        hub.backend.looked_at(going.id)
    })
    .await;
    hub.store
        .sync_backends(
            &[(common::DEFAULT.to_owned(), "process".to_owned())],
            hub.now(),
        )
        .await
        .unwrap();
    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    host.store
        .set_backend_state(common::DEFAULT, BackendState::Stopped, None, 0)
        .await
        .unwrap();
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    // The store refuses to record the cancel.
    hub.refuse_writes(
        ("refuse_cancel", "the test refuses the cancel"),
        "UPDATE",
        "runs",
        Some("NEW.reason = 'run.cancelled'"),
        Some("NEW.reason = 'run.cancelled'"),
    )
    .await;
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.watched, vec![going.id]);
    assert!(report.stopped.is_empty(), "{report:?}");
    assert_eq!(report.uncancelled, vec![going.id]);
    let named = hub.deployer.uncancelled_runs();
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(named[0].contains(&going.id.to_string()), "{named:?}");
    assert!(
        named[0].contains("stopped backend `default`")
            && named[0].contains("could not be cancelled yet"),
        "{named:?}"
    );

    // Tried again at each pass while the store refuses, and named.
    hub.deployer.start_runner();
    for _ in 0..4000 {
        if hub
            .deployer
            .uncancelled_runs()
            .first()
            .is_some_and(|said| said.contains("tried 3 time(s)"))
        {
            break;
        }
        tick(&hub).await;
    }
    let said = hub.deployer.uncancelled_runs();
    assert!(said[0].contains("tried 3 time(s)"), "{said:?}");
    assert!(said[0].contains(hub.refusal_said()), "{said:?}");
    assert!(
        !said[0].contains("the test refuses the cancel"),
        "the database's text is for the log only: {said:?}"
    );
    assert_eq!(
        hub.deployer.run(going.id).await.unwrap().state,
        RunState::Running
    );

    // Once the store records it, the run is cancelled and no longer named.
    hub.allow_writes("refuse_cancel", "runs").await;
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Cancelled, "{run:?}");
    assert!(hub.deployer.uncancelled_runs().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_of_a_job_change_without_a_render() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let output = current(&hub, space.id).await.unwrap();
    let renders = hub.fake.run_specs().len();

    let change = hub
        .deployer
        .set_secret(space.id, hub.user, "TOKEN", "abc", false)
        .await
        .unwrap();
    assert_eq!(hub.succeeded(&change).await.state, ChangeState::Succeeded);
    assert_eq!(hub.reload(space.id).await.secrets_revision, 1);
    // What is served is what was served; the next run sees the secret.
    assert_eq!(hub.fake.run_specs().len(), renders);
    assert_eq!(current(&hub, space.id).await.unwrap().id, output.id);
    ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(hub.fake.run_specs().pop().unwrap().env["TOKEN"], "abc");

    // A job has no instances to restart.
    let error = hub.deployer.restart(space.id, hub.user).await.unwrap_err();
    assert!(error.message.contains("run"), "{}", error.message);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_job_space_ends_its_runs_and_removes_its_outputs() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let run = request(&hub, space.id).await;
    until_running(&hub, run.id).await;
    let outputs = hub.layout.outputs(space.id);
    assert!(outputs.is_dir());

    let deleting = {
        let deployer = hub.deployer.clone();
        let user = hub.user;
        let id = space.id;
        tokio::spawn(async move { deployer.delete_space(id, Some(user)).await })
    };
    hub.deletion_over(space.id, &deleting).await;
    deleting.await.unwrap().unwrap();
    assert!(hub.fake.running_runs().is_empty());
    assert!(!outputs.exists());
    assert_eq!(hub.store.run(run.id).await.unwrap(), None);
    assert_eq!(served(&hub, space.id), StaticContent::NotAJob);
}

/// An operator's definition of the type `nightly`, as a service or as a
/// job.
fn nightly_definition(kind: &str) -> String {
    let (declared, plan) = if kind == "job" {
        (
            "kind = \"job\"",
            "job_plan(environment = no_environment(), run = run(command = [\"/bin/true\"]))",
        )
    } else {
        (
            "kind = \"service\", slot_unit = \"request\"",
            "service_plan(environment = python_uv(lockfile = \"uv.lock\", python = None), \
             launch = launch(command = [\"{env}/bin/python\"], listen = unix_socket()), \
             readiness = http_get(path = \"/\"))",
        )
    };
    format!(
        "content_type(name = \"nightly\", api_version = 1, definition_version = \"1\", {declared})\n\
         def detect(bundle):\n    return None\n\
         def plan(ctx):\n    return {plan}\n"
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_of_another_kind_than_the_space_has_is_refused_when_the_type_was_replaced_meanwhile()
{
    use openseat_content::{FileOutcome, OperatorFile};
    let hub = Hub::new().await;
    let no_spaces = std::collections::BTreeMap::new();
    let loaded = hub.registry.replace(
        &[OperatorFile::new(
            "nightly.star",
            nightly_definition("service"),
        )],
        &no_spaces,
    );
    assert_eq!(loaded[0].outcome, FileOutcome::Loaded, "{loaded:?}");
    let space = job_space(&hub, "nightly", "nightly").await;
    assert_eq!(space.kind, openseat_store::model::SpaceKind::Service);

    // A reload that looked for spaces of the type before this one was
    // made: it knows of none, and lets the type become a job's.
    let loaded = hub.registry.replace(
        &[OperatorFile::new("nightly.star", nightly_definition("job"))],
        &no_spaces,
    );
    assert_eq!(loaded[0].outcome, FileOutcome::Loaded, "{loaded:?}");

    let project = job_project("nightly", "nightly", "");
    let begun = hub.begin(space.id, &[("openseat.toml", &project)]).await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(
            &ended,
            openseat_types::ErrorCode::PlanScriptError,
            openseat_types::api::Phase::Plan,
        )
        .await;
    assert!(
        error.message.contains("now plans a job") && error.message.contains("is a service"),
        "{}",
        error.message
    );
    // Nothing of a job was made of the service.
    assert_eq!(hub.reload(space.id).await.kind, space.kind);
    assert!(hub.fake.run_specs().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fault_in_an_operator_s_definition_reaches_the_publisher_without_lines_of_the_definition()
{
    use openseat_content::{FileOutcome, OperatorFile};
    let hub = Hub::new().await;
    // The definition loads; its `plan` fails when it is called, on a
    // line that holds something of the operator's.
    let definition = "content_type(name = \"nightly\", api_version = 1, \
         definition_version = \"1\", kind = \"job\")\n\
         def detect(bundle):\n    return None\n\
         def plan(ctx):\n    return 1 + \"registry.internal.example\"\n";
    let loaded = hub.registry.replace(
        &[OperatorFile::new("nightly.star", definition)],
        &std::collections::BTreeMap::new(),
    );
    assert_eq!(loaded[0].outcome, FileOutcome::Loaded, "{loaded:?}");
    let space = job_space(&hub, "nightly", "nightly").await;
    let project = job_project("nightly", "nightly", "");
    let begun = hub.begin(space.id, &[("openseat.toml", &project)]).await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(
            &ended,
            openseat_types::ErrorCode::PlanScriptError,
            openseat_types::api::Phase::Plan,
        )
        .await;
    let shown = serde_json::to_string(&error).unwrap();
    assert!(!shown.contains("registry.internal.example"), "{shown}");
    assert!(!shown.contains("\"detail\""), "{shown}");
    assert!(error.message.contains("`nightly`"), "{}", error.message);
    // The log of the deployment, which the publisher reads, has no more.
    let log = hub.log_lines(begun.id).join("\n");
    assert!(!log.contains("registry.internal.example"), "{log}");
}

/// [4.1-B] F5: on a Hub of one backend the run queue behaves as it did
/// before the set of backends: the oldest run that does not fit in the
/// budget keeps its turn, and a smaller run asked for after it does not
/// start before it (C48).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_does_not_fit_keeps_its_turn_before_smaller_runs() {
    const MIB: u64 = 1 << 20;
    let hub = Hub::with_dispatch(
        config(),
        DispatchOptions {
            host_memory: Some(1024 * MIB),
            ..DispatchOptions::default()
        },
    )
    .await;
    let big = script(&hub, "big", "[resources]\nmemory = \"768MiB\"\n").await;
    let small = script(&hub, "small", "[resources]\nmemory = \"128MiB\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    // Half the memory is taken: the big run does not fit, the small one
    // would.
    let taken = hub
        .dispatcher
        .reserve_run(common::DEFAULT, 512 * MIB)
        .unwrap();
    let first = request(&hub, big.id).await;
    let second = request(&hub, small.id).await;
    for _ in 0..20 {
        tick(&hub).await;
    }
    assert!(hub.fake.running_runs().is_empty());
    for id in [first.id, second.id] {
        assert_eq!(hub.deployer.run(id).await.unwrap().state, RunState::Queued);
    }

    // Room is made: the big run starts, and the small one fits beside it.
    drop(taken);
    for _ in 0..4000 {
        if hub.fake.running_runs().len() == 2 {
            break;
        }
        tick(&hub).await;
    }
    until_running(&hub, first.id).await;
    until_running(&hub, second.id).await;
}

/// Sets the backend recorded for every space and version back to none,
/// as migration 0017 leaves the rows of an upgraded installation until
/// they are assigned (C60).
async fn unassigned(hub: &Hub) {
    for table in ["spaces", "versions"] {
        hub.on_the_database(&format!("UPDATE {table} SET backend = NULL"))
            .await;
    }
}

/// [4.1-B] F6: a run of a version recorded on no backend waits, queued:
/// it is not failed for a record that is missing, and it starts once the
/// version has a backend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_of_a_version_on_no_backend_waits_until_it_has_one() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    unassigned(&hub).await;
    let run = request(&hub, space.id).await;
    for _ in 0..20 {
        tick(&hub).await;
    }
    let waiting = hub.deployer.run(run.id).await.unwrap();
    assert_eq!(waiting.state, RunState::Queued, "{waiting:?}");
    assert!(hub.fake.run_specs().is_empty());

    hub.store
        .assign_unassigned(common::DEFAULT, hub.now())
        .await
        .unwrap();
    assert_eq!(ended(&hub, run.id).await.state, RunState::Succeeded);
}

/// [4.1-B] F6: a run that a restarted Hub finds going, of a version
/// recorded on no backend, is not given up long after its time limit:
/// nothing was asked about it. Once the version is assigned, it ends as
/// it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_on_no_backend_found_by_a_restarted_hub_is_not_given_up() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nrun_timeout = \"10s\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    unassigned(&hub).await;

    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.watched, vec![going.id]);
    hub.deployer.load_outputs().await.unwrap();
    hub.deployer.start_runner();
    // Far past the time limit, its stop's grace and the margin after it.
    for _ in 0..600 {
        tick(&hub).await;
    }
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Running, "{run:?}");
    assert!(hub.fake.running_runs().contains(&going.id));

    hub.store
        .assign_unassigned(common::DEFAULT, hub.now())
        .await
        .unwrap();
    hub.fake.end_run(going.id, RunEnd::Success, Some(0));
    assert_eq!(ended(&hub, going.id).await.state, RunState::Succeeded);
}

/// [4.1-B] F11: a run asked for while its backend is stopped fails with
/// `backend.stopped`, not `run.lost`; nothing is asked of the backend and
/// the run is not tried again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_on_a_stopped_backend_fails_with_backend_stopped() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 2\n").await;
    hub.store
        .sync_backends(
            &[(common::DEFAULT.to_owned(), "process".to_owned())],
            hub.now(),
        )
        .await
        .unwrap();
    hub.store
        .set_backend_state(common::DEFAULT, BackendState::Stopped, None, hub.now())
        .await
        .unwrap();
    let run = request(&hub, space.id).await;
    let run = ended(&hub, run.id).await;
    assert_eq!(run.state, RunState::Failed, "{run:?}");
    assert_eq!(run.reason, Some(ErrorCode::BackendStopped), "{run:?}");
    assert!(hub.fake.run_specs().is_empty());
    assert!(
        !hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::StartRun { .. })),
        "{:?}",
        hub.fake.calls()
    );
    for _ in 0..40 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.store.list_runs(space.id, None, 50).await.unwrap().len(),
        1
    );
}

/// [4.1-B] F10: content without an environment on a backend that lacks a
/// protection it requires fails in the Restore phase, as content with an
/// environment does, and nothing is prepared or started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_on_a_backend_without_a_required_protection_fails_in_restore() {
    let first = Hub::new().await;
    first
        .backend
        .require(&[openseat_exec::Protection::FsIsolation]);
    let hub = Hub::on(first.host.clone(), config());
    hub.fake
        .set_capabilities(openseat_exec::Capabilities::uniform(
            "fake",
            &openseat_exec::Established::missing("the helper is not running"),
        ));
    let space = job_space(&hub, "nightly", "script-bash").await;
    let project = job_project("nightly", "script-bash", "");
    let begun = hub
        .begin(
            space.id,
            &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
        )
        .await;
    let ended = hub.finish(begun.id).await;
    let error = hub
        .assert_failed(
            &ended,
            ErrorCode::IsolationProtectionMissing,
            openseat_types::api::Phase::Restore,
        )
        .await;
    assert!(error.message.contains("`default`"), "{}", error.message);
    assert!(
        !hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::PrepareSpace { .. })),
        "{:?}",
        hub.fake.calls()
    );
}

/// [4.1-B] F11 residue: a run found going at a start on a backend that is
/// stopped (the Hub was down at the stop, or the stop's cancel failed) is
/// stopped and ended as cancelled, as the stop would have ended it, and as
/// the instances of that backend are stopped at adoption (C59).
///
/// The first Hub's start must be over before the backend is stopped: the
/// Hub of a test is not a process that ends, and a start still under way
/// reads the backend's state once more after the backend started the run,
/// finds it stopped, and ends the run `failed` itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_found_going_on_a_stopped_backend_at_a_start_is_stopped() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    hub.until("the first Hub's start to be over", || async {
        hub.backend.looked_at(going.id)
    })
    .await;
    hub.store
        .sync_backends(
            &[(common::DEFAULT.to_owned(), "process".to_owned())],
            hub.now(),
        )
        .await
        .unwrap();

    // The backend is stopped while no Hub runs.
    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    host.store
        .set_backend_state(common::DEFAULT, BackendState::Stopped, None, 0)
        .await
        .unwrap();
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.stopped, vec![going.id]);
    hub.deployer.start_runner();
    hub.until("the run to be stopped", || async {
        hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::StopRun { run } if *run == going.id))
    })
    .await;
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Cancelled, "{run:?}");
}

/// Whether the backend of a run found going is stopped is read at a
/// start; when it cannot be read, the start fails with the store's error
/// instead of taking the run for one on an open backend, where it would
/// go on with nothing to say so. Read again, the run is taken up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_cannot_read_whether_a_runs_backend_is_stopped_fails() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    hub.until("the first Hub's start to be over", || async {
        hub.backend.looked_at(going.id)
    })
    .await;
    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    hub.on_the_database("ALTER TABLE backends RENAME TO backends_away")
        .await;
    let error = hub.deployer.resume_runs().await.unwrap_err();
    assert!(
        error.message.contains("whether the backend of run")
            && error.message.contains("cannot be read"),
        "{}",
        error.message
    );
    hub.on_the_database("ALTER TABLE backends_away RENAME TO backends")
        .await;
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.watched, vec![going.id]);
    assert!(report.stopped.is_empty());
}

/// Whether the fake was asked to stop or to remove the run.
fn stopped_or_removed(hub: &Hub, id: RunId) -> Vec<Call> {
    hub.fake
        .calls()
        .into_iter()
        .filter(
            |call| matches!(call, Call::StopRun { run } | Call::RemoveRun { run } if *run == id),
        )
        .collect()
}

/// A store error right after a run started does not stop the run or
/// remove it: the backend answered that it started, and it goes on. It
/// ends by itself and is recorded with its own result (C136(1)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_error_right_after_a_start_neither_stops_nor_removes_the_run() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.fake.hold_run_starts(true);
    let going = request(&hub, space.id).await;
    hub.until("the start to be under way", || async {
        hub.backend.start_asked(going.id)
    })
    .await;
    // The backend's state cannot be read from now on.
    hub.on_the_database("ALTER TABLE backends RENAME TO backends_away")
        .await;
    hub.fake.hold_run_starts(false);
    hub.until("the Hub to look at the run", || async {
        hub.backend.looked_at(going.id)
    })
    .await;
    for _ in 0..10 {
        tick(&hub).await;
    }
    assert_eq!(stopped_or_removed(&hub, going.id), Vec::new());
    assert!(hub.fake.running_runs().contains(&going.id));
    hub.on_the_database("ALTER TABLE backends_away RENAME TO backends")
        .await;
    assert!(hub.fake.end_run(going.id, RunEnd::Failed, Some(3)));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Failed, "{run:?}");
    assert_eq!(run.exit_code, Some(3));
    assert_eq!(
        run.message.as_deref(),
        Some("the run exited with code 3"),
        "{run:?}"
    );
}

/// A run taken up at the Hub's start whose version, or whose space,
/// cannot be read from the store is kept: it is neither stopped nor
/// removed nor ended, and is read again at each poll. Once the store
/// answers, the run is followed to its own end (C137(8)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_taken_up_whose_space_or_version_cannot_be_read_is_kept_and_read_again() {
    // A text that is not JSON, in front of what the column holds: the
    // row cannot be read until the character is taken off again.
    for (table, column) in [("versions", "plan"), ("spaces", "settings")] {
        let hub = Hub::new().await;
        let space = script(&hub, "nightly", "").await;
        hub.fake.set_run_behaviour(RunBehaviour::Hangs);
        let going = request(&hub, space.id).await;
        until_running(&hub, going.id).await;
        hub.deployer.release_runs();

        let host = hub.host.clone();
        drop(hub);
        let hub = Hub::on(host, config());
        hub.deployer.recover().await.unwrap();
        // The run's version (or space) cannot be read from now on.
        hub.on_the_database(&format!("UPDATE {table} SET {column} = '!' || {column}"))
            .await;
        let report = hub.deployer.resume_runs().await.unwrap();
        assert_eq!(report.watched, vec![going.id], "{table}");
        hub.deployer.start_runner();
        for _ in 0..10 {
            tick(&hub).await;
        }
        assert_eq!(stopped_or_removed(&hub, going.id), Vec::new(), "{table}");
        assert!(hub.fake.running_runs().contains(&going.id), "{table}");
        let row = hub.deployer.run(going.id).await.unwrap();
        assert_eq!(row.state, RunState::Running, "{table}: {row:?}");

        hub.on_the_database(&format!(
            "UPDATE {table} SET {column} = substr({column}, 2)"
        ))
        .await;
        assert!(hub.fake.end_run(going.id, RunEnd::Failed, Some(3)));
        let run = ended(&hub, going.id).await;
        assert_eq!(run.state, RunState::Failed, "{table}: {run:?}");
        assert_eq!(
            run.message.as_deref(),
            Some("the run exited with code 3"),
            "{table}: {run:?}"
        );
    }
}

/// A waiting run whose version cannot be read from the store is not
/// failed for it: the store said nothing about the run. It waits, and
/// starts once the store answers (C137(8)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_run_whose_version_cannot_be_read_waits_and_is_not_failed() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nconcurrency = \"queue\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let first = request(&hub, space.id).await;
    until_running(&hub, first.id).await;
    let second = request(&hub, space.id).await;
    hub.on_the_database("ALTER TABLE versions RENAME TO versions_away")
        .await;
    hub.fake.end_run(first.id, RunEnd::Failed, Some(1));
    ended(&hub, first.id).await;
    for _ in 0..10 {
        tick(&hub).await;
    }
    let waiting = hub.deployer.run(second.id).await.unwrap();
    assert_eq!(waiting.state, RunState::Queued, "{waiting:?}");
    hub.on_the_database("ALTER TABLE versions_away RENAME TO versions")
        .await;
    // The next pass of the scheduler reads it again.
    tick(&hub).await;
    tick(&hub).await;
    until_running(&hub, second.id).await;
}

/// A backend of another release may answer an end this Hub does not
/// know. The answer is read, and the run is recorded lost with the word
/// as it came (C137(9)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_this_hub_does_not_know_is_recorded_lost_with_its_word() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    assert!(hub.fake.end_run_as(
        going.id,
        RunStatus::EndedUnknown {
            end: "frozen".to_owned(),
            exit_code: Some(4),
        },
    ));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Lost, "{run:?}");
    assert_eq!(run.reason, Some(ErrorCode::RunLost));
    assert_eq!(run.exit_code, Some(4));
    let message = run.message.unwrap_or_default();
    assert!(message.contains("`frozen`"), "{message}");
    assert!(message.contains("does not know"), "{message}");
}

/// The failure on a hosted runner: a Hub asked to stop right after it
/// asked for a run's start. It lets go of its runs first, and its store
/// closes; the start's answer arrives after that. Nothing stops or removes
/// the run, which goes on until its own time limit ends it, and the next
/// Hub records `timed_out` with its message (C136(2), (7)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_stopped_right_after_a_start_leaves_the_run_to_its_time_limit() {
    let hub = Hub::new().await;
    let space = script(&hub, "takes-too-long", "[job]\nrun_timeout = \"20s\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.fake.hold_run_starts(true);
    let going = request(&hub, space.id).await;
    hub.until("the start to be under way", || async {
        hub.backend.start_asked(going.id)
    })
    .await;
    // The Hub is asked to stop: it lets go of its runs, and its store
    // closes while the start is under way.
    hub.deployer.release_runs();
    hub.on_the_database("ALTER TABLE backends RENAME TO backends_away")
        .await;
    hub.fake.hold_run_starts(false);
    hub.until("the start to be answered", || async {
        hub.fake.running_runs().contains(&going.id)
    })
    .await;
    for _ in 0..10 {
        tick(&hub).await;
    }
    assert_eq!(stopped_or_removed(&hub, going.id), Vec::new());

    let host = hub.host.clone();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.on_the_database("ALTER TABLE backends_away RENAME TO backends")
        .await;
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.watched, vec![going.id]);
    hub.deployer.start_runner();
    // The unit's own limit ends it while no Hub stops it.
    assert!(hub.fake.end_run(going.id, RunEnd::TimedOut, None));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::TimedOut, "{run:?}");
    assert_eq!(run.reason, Some(ErrorCode::RunTimedOut));
    assert_eq!(
        run.message.as_deref(),
        Some("the run took longer than 20s and was ended (`[job] run_timeout`)"),
        "{run:?}"
    );
}

/// A Hub that let go of its runs stops nothing, records nothing and
/// removes nothing for a start that answers an error meanwhile, also one
/// that does not show that nothing was made: the next Hub takes the run
/// up (C136(2)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_that_let_go_of_its_runs_stops_nothing_for_a_start_that_failed() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::StartFails(Error::new(
            ErrorCode::InstanceLost,
            "scripted fault: the helper did not answer in time",
        )));
    hub.fake.hold_run_starts(true);
    let going = request(&hub, space.id).await;
    hub.until("the start to be under way", || async {
        hub.backend.start_asked(going.id)
    })
    .await;
    hub.deployer.release_runs();
    hub.fake.hold_run_starts(false);
    hub.until("the start to be answered", || async {
        hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::StartRun { run } if *run == going.id))
    })
    .await;
    for _ in 0..10 {
        tick(&hub).await;
    }
    assert_eq!(stopped_or_removed(&hub, going.id), Vec::new());
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Running, "{run:?}");
    let stray = hub.store.stray_units(space.id, hub.now()).await.unwrap();
    assert!(stray.is_empty(), "{stray:?}");
}

/// A unit ended by a stop that no one in the Hub asked for is not the
/// program's failure "ended by a signal": the run is lost, "stopped by a
/// signal", and the message does not say who sent it (C136(3), C137(9)).
/// A stop the Hub asked for, a cancel, keeps its own end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_stopped_from_outside_is_lost_and_not_failed_by_a_signal() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    assert!(hub.fake.end_run(going.id, RunEnd::Stopped, None));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Lost, "{run:?}");
    assert_eq!(run.reason, Some(ErrorCode::RunLost));
    let message = run.message.unwrap_or_default();
    assert!(message.contains("stopped by a signal"), "{message}");
    assert!(message.contains("the Hub did not stop it"), "{message}");
    assert!(!message.contains("ended by a signal"), "{message}");
    assert!(!message.contains("outside"), "{message}");

    // A cancel stops the unit too, and the run is cancelled.
    let next = request(&hub, space.id).await;
    until_running(&hub, next.id).await;
    hub.deployer.cancel_run(next.id, None).await.unwrap();
    let cancelled = ended(&hub, next.id).await;
    assert_eq!(cancelled.state, RunState::Cancelled, "{cancelled:?}");
    assert!(
        hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::StopRun { run } if *run == next.id))
    );
}

/// A Hub that finds a run's backend in a state that is not known decides
/// nothing about the run's end: it is watched and not cancelled, and its
/// own end is recorded (C136(4)). `admin status` names it meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_of_a_backend_whose_state_is_not_known_is_not_cancelled_at_a_start() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    // A state the store never gives, but the set of backends may (C129(4)).
    host.backend
        .say_state(common::DEFAULT, Some(BackendState::Unknown));
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.watched, vec![going.id]);
    assert!(report.stopped.is_empty(), "{report:?}");
    assert!(report.uncancelled.is_empty(), "{report:?}");
    assert_eq!(report.unknown, vec![going.id]);
    let named = hub.deployer.uncancelled_runs();
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(
        named[0].contains(&going.id.to_string()) && named[0].contains("not known"),
        "{named:?}"
    );
    hub.deployer.start_runner();
    for _ in 0..10 {
        tick(&hub).await;
    }
    assert!(hub.fake.running_runs().contains(&going.id));
    // The run's own limit ends it: its end is its own.
    assert!(hub.fake.end_run(going.id, RunEnd::TimedOut, None));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::TimedOut, "{run:?}");
    hub.until("the run to be no longer named", || async {
        hub.deployer.uncancelled_runs().is_empty()
    })
    .await;
}

/// A start the backend answers busy made nothing: it is asked again, and
/// the run is not recorded as lost (C136(6)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_answered_busy_is_asked_again_and_the_run_is_not_lost() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake
        .push_run_behaviour(RunBehaviour::StartFails(openseat_exec::error::busy(
            "the space's data",
            "scripted fault: the accounts are locked; ask again",
        )));
    hub.fake.push_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    for _ in 0..4000 {
        if hub.fake.running_runs().contains(&going.id) {
            break;
        }
        let run = hub.deployer.run(going.id).await.unwrap();
        assert!(!run.state.is_terminal(), "{run:?}");
        tick(&hub).await;
    }
    assert!(hub.fake.running_runs().contains(&going.id));
    let starts = hub
        .fake
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::StartRun { run } if *run == going.id))
        .count();
    assert_eq!(starts, 2);
    assert!(hub.fake.end_run(going.id, RunEnd::Success, Some(0)));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Succeeded, "{run:?}");
    assert_eq!(run.attempt, 1);
}

/// The start of a Hub asks for the stops of the units of every interrupted
/// deployment at once, and waits for them as one, within a bound
/// (C136(5)): units whose processes do not end do not hold the start one
/// after the other. A unit not stopped by then counts for its space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stops_of_interrupted_deployments_are_asked_together_and_bounded() {
    let hub = Hub::new().await;
    let mut renders = Vec::new();
    let mut spaces = Vec::new();
    for name in ["report-a", "report-b"] {
        let space = job_space(&hub, name, "quarto").await;
        let project = job_project(name, "quarto", "");
        hub.fake.set_run_behaviour(RunBehaviour::Hangs);
        hub.begin(space.id, &document_files(&project, "# Two\n"))
            .await;
        spaces.push(space.id);
        let count = renders.len() + 1;
        hub.until("the render to start", || async {
            hub.fake.running_runs().len() == count
        })
        .await;
        let render = hub
            .fake
            .running_runs()
            .into_iter()
            .find(|run| !renders.contains(run))
            .unwrap();
        renders.push(render);
    }

    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    // Units whose processes do not end: no stop returns.
    hub.fake.hold_run_stops(true);
    let resuming = {
        let deployer = hub.deployer.clone();
        tokio::spawn(async move { deployer.resume_runs().await })
    };
    hub.until("both stops to be asked", || async {
        renders.iter().all(|render| {
            hub.fake
                .calls()
                .iter()
                .any(|call| matches!(call, Call::StopRun { run } if run == render))
        })
    })
    .await;
    for _ in 0..4000 {
        if resuming.is_finished() {
            break;
        }
        tick(&hub).await;
    }
    assert!(resuming.is_finished(), "the start waits for the stops");
    let report = resuming.await.unwrap().unwrap();
    let mut abandoned = report.abandoned.clone();
    abandoned.sort();
    let mut expected = renders.clone();
    expected.sort();
    assert_eq!(abandoned, expected, "{report:?}");
    for (space, render) in spaces.iter().zip(&renders) {
        let run = hub.deployer.run(*render).await.unwrap();
        assert_eq!(run.state, RunState::Cancelled, "{run:?}");
        let stray: Vec<RunId> = hub
            .store
            .stray_units(*space, hub.now())
            .await
            .unwrap()
            .into_iter()
            .map(|unit| unit.run_id)
            .collect();
        assert_eq!(stray, [*render], "an unstopped unit counts for its space");
    }
    hub.fake.hold_run_stops(false);
}

/// A Hub that let go of its runs stops no run that is cancelled meanwhile,
/// as a request still being answered while the Hub stops may ask: the row
/// says cancelled, and the next Hub stops the unit and records the cancel
/// (C136(2)).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_after_the_hub_let_go_of_its_runs_is_carried_out_by_the_next_hub() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    hub.deployer.release_runs();
    let marked = hub.deployer.cancel_run(going.id, None).await.unwrap();
    assert_eq!(marked.reason, Some(ErrorCode::RunCancelled));
    for _ in 0..10 {
        tick(&hub).await;
    }
    assert_eq!(stopped_or_removed(&hub, going.id), Vec::new());
    assert!(hub.fake.running_runs().contains(&going.id));

    let host = hub.host.clone();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    hub.deployer.resume_runs().await.unwrap();
    hub.deployer.start_runner();
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Cancelled, "{run:?}");
    assert!(!hub.fake.running_runs().contains(&going.id));
}

/// The moment the test above reached only now and then (C136(2)): a look
/// at a going run has found that the Hub has not let go of its runs, and
/// has not yet read whether the run was cancelled. Right then the Hub
/// lets go of its runs and the run is cancelled. The look reads the
/// cancel and stops nothing; the next Hub carries it out. The look's read
/// is held at the store, so the moment is reached every time. Mutation
/// caught: the release looked at only before the read of the cancel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_that_reads_a_cancel_made_after_the_release_stops_nothing() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    // Nothing but the look reads a run while the test waits here, so the
    // read held is the look's.
    hub.store.hold("run", 1);
    for _ in 0..4000 {
        if hub.store.held("run") == 1 {
            break;
        }
        tick(&hub).await;
    }
    assert_eq!(hub.store.held("run"), 1, "no look read the run");
    hub.deployer.release_runs();
    let marked = hub.deployer.cancel_run(going.id, None).await.unwrap();
    assert_eq!(marked.reason, Some(ErrorCode::RunCancelled));
    let read = hub.store.calls("run");
    hub.store.let_go("run");
    hub.until("the look to read the cancel", || async {
        hub.store.calls("run") > read
    })
    .await;
    for _ in 0..10 {
        tick(&hub).await;
    }
    assert_eq!(stopped_or_removed(&hub, going.id), Vec::new());
    assert!(hub.fake.running_runs().contains(&going.id));
}

/// [R1] A Hub that stopped after it moved a run's output to its place and
/// before it recorded the run's end: the next Hub finds the output where
/// it was moved, publishes it once, and the run succeeds. The fake answers
/// the old place again, as a stored record of the backend's can. Mutation
/// caught: the output found in its place removed because the backend's
/// place is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_output_moved_before_the_hub_stopped_is_published_once() {
    use openseat_exec::Backend as _;
    use openseat_types::spec::OutputTree;
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let first = current(&hub, space.id).await.unwrap();
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    let going = until_running(&hub, going.id).await;

    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    // What the stopped Hub did before it stopped: the run ended, its
    // output was taken over, and moved to its place.
    assert!(host.fake.set_run_output(
        going.id,
        FakeOutput::Files(vec![("index.html".into(), "two".into())])
    ));
    assert!(host.fake.end_run(going.id, RunEnd::Success, Some(0)));
    let target = openseat_exec::RunRef {
        run_id: going.id,
        instance_id: going.instance_id.clone().unwrap(),
    };
    let finished = host.fake.finish_run(&target, true).await.unwrap();
    let OutputTree::Accepted { path, .. } = finished.output else {
        panic!("{finished:?}");
    };
    let dest = host
        .layout
        .output(space.id, going.id.to_string().parse().unwrap());
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::rename(&path, &dest).unwrap();

    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.watched, vec![going.id]);
    hub.deployer.load_outputs().await.unwrap();
    hub.deployer.start_runner();
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Succeeded, "{:?}", run.message);
    let now = current(&hub, space.id).await.unwrap();
    assert_ne!(now.id, first.id);
    assert_eq!(now.run_id, going.id);
    assert_eq!(page(&hub, space.id, "index.html"), "two");
    let outputs = hub.store.list_outputs(space.id).await.unwrap();
    assert_eq!(
        outputs.iter().filter(|o| o.run_id == going.id).count(),
        1,
        "{outputs:?}"
    );
}

/// [R3] A fault of finishing a run whose output is kept is the Hub's, and
/// is tried again: the run is not recorded lost, its traces are not
/// removed before a finish works, and the output is published. Past five
/// tries the error is said once in the run's log. Mutation caught: a
/// failed finish recorded as `run.lost` and its run removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fault_of_finishing_a_run_is_tried_again_and_its_output_is_kept() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    hub.fake
        .set_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    hub.fake.fail_run_finishes(7);
    // The fake makes no logs: the directory a kind makes for them.
    std::fs::create_dir_all(hub.layout.run_logs()).unwrap();
    let id = request(&hub, space.id).await.id;
    let run = ended(&hub, id).await;
    assert_eq!(run.state, RunState::Succeeded, "{:?}", run.message);
    assert_eq!(page(&hub, space.id, "index.html"), "two");
    let calls = hub.fake.calls();
    let finish = |c: &Call| matches!(c, Call::FinishRun { run, keep_output: true } if *run == id);
    assert_eq!(calls.iter().filter(|c| finish(c)).count(), 8, "{calls:?}");
    let last_finish = calls.iter().rposition(finish).unwrap();
    assert!(
        calls
            .iter()
            .position(|c| matches!(c, Call::RemoveRun { run } if *run == id))
            .is_none_or(|removed| removed > last_finish),
        "{calls:?}"
    );
    let log = std::fs::read_to_string(openseat_exec::runs::run_log(&hub.layout, id)).unwrap();
    assert_eq!(
        log.matches("could not be taken over after 5 tries").count(),
        1,
        "{log}"
    );
    assert!(log.contains("kept in the fake's tree"), "{log}");
}

/// [C157(2)] The database refuses the record of a good output once, after
/// its tree was moved into place: the tree is not removed and the run is
/// not recorded lost; the next look finds the stored tree and records it,
/// and the space serves it. Mutation caught: the tree removed when
/// `insert_output` fails (the run is then recorded lost, its output gone).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_record_of_an_output_keeps_it_for_the_next_look() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    hub.fake
        .set_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    std::fs::create_dir_all(hub.layout.run_logs()).unwrap();
    hub.host.store.arm("insert_output", 1);
    let id = request(&hub, space.id).await.id;
    let run = ended(&hub, id).await;
    assert_eq!(hub.host.store.fired("insert_output"), 1);
    assert_eq!(run.state, RunState::Succeeded, "{:?}", run.message);
    assert_eq!(page(&hub, space.id, "index.html"), "two");
    assert_eq!(current(&hub, space.id).await.unwrap().run_id, id);
}

/// [C157(2)] The sweep of outputs: a directory among a space's outputs
/// that no record names is removed once its run is over or its run's
/// record is gone; one of a run that still goes is kept, since its record
/// may still be stored, and so are the outputs records name. Mutation
/// caught: the sweep not called (the stray directory stays).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outputs_no_record_names_are_swept_once_their_run_is_over() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let first = current(&hub, space.id).await.unwrap();
    std::fs::create_dir_all(hub.layout.run_logs()).unwrap();
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    let going = until_running(&hub, going.id).await;
    let dir = |id: String| hub.layout.output(space.id, id.parse().unwrap());
    let of_going = dir(going.id.to_string());
    let of_nothing = dir(openseat_types::id::RunId::new().to_string());
    for stray in [&of_going, &of_nothing] {
        std::fs::create_dir_all(stray).unwrap();
        std::fs::write(stray.join("index.html"), "stray").unwrap();
    }
    let report = hub.deployer.run_once(hub.now()).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(!of_nothing.exists(), "no run names it");
    assert!(of_going.exists(), "its run still goes");
    assert!(dir(first.id.to_string()).is_dir(), "a record names it");
    assert_eq!(page(&hub, space.id, "index.html"), "one");
}

/// [C159(2)] What the sweep of outputs is for, and what it must keep.
/// Three directories that no record named when the records were read:
/// one of a run that is over, which is removed (the tree of a record the
/// database refused); one of a run that still goes, which is kept (its
/// record may still be stored); and one of a run that is over whose
/// record was stored after the records were read, which is kept (the
/// sweep asks about it once more). Mutations caught: a directory removed
/// only when its run's record is gone (the first stays); the second
/// question left out (the third is removed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sweep_removes_the_output_of_a_run_that_is_over_and_keeps_one_recorded_late() {
    use openseat_store::repo::RunRepo;
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let first = current(&hub, space.id).await.unwrap();
    std::fs::create_dir_all(hub.layout.run_logs()).unwrap();
    // Two runs that are over and have no record of an output.
    hub.fake.set_run_behaviour(RunBehaviour::fails(1));
    let over = ended(&hub, request(&hub, space.id).await.id).await;
    let late = ended(&hub, request(&hub, space.id).await.id).await;
    assert_eq!(over.state, RunState::Failed, "{over:?}");
    assert_eq!(late.state, RunState::Failed, "{late:?}");
    // And one that still goes.
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    let going = until_running(&hub, going.id).await;
    let dir = |id: RunId| hub.layout.output(space.id, id.to_string().parse().unwrap());
    let stray = |id: RunId| {
        std::fs::create_dir_all(dir(id)).unwrap();
        std::fs::write(dir(id).join("index.html"), "stray").unwrap();
    };
    stray(over.id);
    stray(going.id);

    // The pass reads the records, and waits before its sweep.
    hub.host.store.hold("prune_runs", 1);
    let pass = {
        let deployer = hub.deployer.clone();
        let now = hub.now();
        tokio::spawn(async move { deployer.run_once(now).await })
    };
    hub.until("the pass to come to its sweep", || async {
        hub.host.store.held("prune_runs") == 1
    })
    .await;
    // Meanwhile the record of the third is stored, and its tree is there:
    // the record first, so that no sweep sees the tree without it.
    let mut recorded = first.clone();
    recorded.id = late.id.to_string().parse().unwrap();
    recorded.run_id = late.id;
    hub.store.inner.insert_output(&recorded).await.unwrap();
    stray(late.id);
    hub.host.store.let_go("prune_runs");
    let report = pass.await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);

    assert!(
        !dir(over.id).exists(),
        "its run is over and nothing names it"
    );
    assert!(dir(going.id).exists(), "its run still goes");
    assert!(dir(late.id).exists(), "a record names it by now");
    assert!(dir(first.run_id).is_dir(), "a record named it all along");
    assert_eq!(page(&hub, space.id, "index.html"), "one");
}

/// [C159(3)] The sweep goes on after a removal that failed. Three
/// directories that no record names and no run has; the first in the
/// sweep's order cannot be removed (it is deeper than a removal goes).
/// The other two are removed all the same, and the pass reports the
/// failure. Mutation caught: the sweep ended at the first failure (the
/// other two stay).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sweep_of_outputs_goes_on_after_a_removal_that_failed() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let mut ids: Vec<String> = (0..3).map(|_| RunId::new().to_string()).collect();
    ids.sort();
    let dir = |id: &str| hub.layout.output(space.id, id.parse().unwrap());
    for id in &ids {
        std::fs::create_dir_all(dir(id)).unwrap();
        std::fs::write(dir(id).join("index.html"), "stray").unwrap();
    }
    // The first in the order of the names: a tree deeper than a removal
    // goes, for a root as for any other user.
    let mut deep = dir(&ids[0]);
    for _ in 0..140 {
        deep.push("d");
    }
    std::fs::create_dir_all(&deep).unwrap();

    let report = hub.deployer.run_once(hub.now()).await;
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("cannot remove an output that no record names")),
        "{:?}",
        report.errors
    );
    assert!(dir(&ids[0]).exists(), "it could not be removed");
    assert!(!dir(&ids[1]).exists(), "the sweep went on");
    assert!(!dir(&ids[2]).exists(), "the sweep went on");
    assert_eq!(page(&hub, space.id, "index.html"), "one");
}

/// A quarto space that serves "one", and a run of it that goes: for the
/// tests of what storing a kept output comes to.
async fn a_run_that_goes(hub: &Hub) -> (Space, Output, Run) {
    let space = job_space(hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    let first = current(hub, space.id).await.unwrap();
    std::fs::create_dir_all(hub.layout.run_logs()).unwrap();
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(hub, space.id).await;
    let going = until_running(hub, going.id).await;
    assert!(hub.fake.set_run_output(
        going.id,
        FakeOutput::Files(vec![("index.html".into(), "two".into())])
    ));
    (space, first, going)
}

/// Ends the run with success and waits until the record of its output
/// is on its way to the store, where it is held.
async fn end_and_hold_the_record(hub: &Hub, run: RunId) {
    hub.host.store.hold("insert_output", 1);
    assert!(hub.fake.end_run(run, RunEnd::Success, Some(0)));
    for _ in 0..4000 {
        if hub.host.store.held("insert_output") == 1 {
            return;
        }
        tick(hub).await;
    }
    panic!("the record of the output was never stored");
}

/// [C159(2)] Storing a kept output ends `released`: the database does
/// not answer for the record, and the Hub lets go of its runs. Nothing is
/// recorded for the run, it is not ended, and its tree stays in its
/// place among the outputs. The next Hub repeats the step, finds the
/// tree, records the output and publishes it. Mutation caught: a Hub
/// that let go ends the run as cancelled (the next Hub publishes
/// nothing).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_that_lets_go_while_an_output_s_record_waits_leaves_it_to_the_next_hub() {
    let hub = Hub::new().await;
    let (space, _first, going) = a_run_that_goes(&hub).await;
    end_and_hold_the_record(&hub, going.id).await;
    let tree = hub
        .layout
        .output(space.id, going.id.to_string().parse().unwrap());
    assert!(tree.is_dir(), "the tree was moved to its place");
    // The Hub lets go, and the database's answer is lost.
    let host = hub.host.clone();
    hub.deployer.release_runs();
    let calls = host.store.calls("insert_output");
    host.store.let_go_and_lose("insert_output");
    hub.until("the store to answer", || async {
        host.store.calls("insert_output") > calls
    })
    .await;
    for _ in 0..20 {
        tick(&hub).await;
    }
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Running, "nothing is recorded: {run:?}");
    assert!(tree.is_dir(), "the tree stays");
    assert_eq!(page(&hub, space.id, "index.html"), "one");
    drop(hub);

    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    hub.deployer.resume_runs().await.unwrap();
    hub.deployer.start_runner();
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Succeeded, "{:?}", run.message);
    assert_eq!(page(&hub, space.id, "index.html"), "two");
    assert_eq!(current(&hub, space.id).await.unwrap().run_id, going.id);
}

/// [C159(2)] Storing a kept output ends `cancelled`: the database does
/// not answer for the record, and the run is cancelled meanwhile. The
/// wait for the record ends there: the record is not asked again, the
/// run ends `cancelled` and its output is not published, so the space
/// serves what it served. Mutation caught: the cancel not looked at
/// while the record is asked again (the record is asked a second time,
/// and the run does not end while the database does not answer).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_cancelled_while_its_output_s_record_waits_ends_cancelled() {
    let hub = Hub::new().await;
    let (space, first, going) = a_run_that_goes(&hub).await;
    end_and_hold_the_record(&hub, going.id).await;
    let asked = hub.host.store.calls("insert_output");
    hub.deployer.cancel_run(going.id, None).await.unwrap();
    hub.host.store.let_go_and_lose("insert_output");
    // The database goes on not answering: a second try would wait here.
    hub.host.store.hold("insert_output", 1);
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Cancelled, "{run:?}");
    assert_eq!(run.reason, Some(ErrorCode::RunCancelled), "{run:?}");
    assert_eq!(hub.host.store.fired("insert_output"), 1);
    assert_eq!(
        hub.host.store.calls("insert_output"),
        asked + 1,
        "the record was not asked again after the cancel"
    );
    assert_eq!(hub.host.store.held("insert_output"), 0);
    assert_eq!(page(&hub, space.id, "index.html"), "one");
    assert_eq!(current(&hub, space.id).await.unwrap().id, first.id);
}

/// [C159(2)] An error of the store that does not say the database is
/// out of reach is its last word: the record is not asked again. Here
/// the store refuses the record because another record already names
/// the run, and no stored record of this output explains that. The run ends lost,
/// with what could not be stored, and its tree, which no record names,
/// is removed by the sweep; the space serves what it served. Mutation
/// caught: every error of the store asked again (the run never ends).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_the_store_refuses_for_good_ends_the_run_lost_and_the_sweep_takes_its_tree() {
    use openseat_store::repo::RunRepo;
    let hub = Hub::new().await;
    let (space, first, going) = a_run_that_goes(&hub).await;
    // A record of another output that names this run: the run's own
    // record is then refused, and reading it back finds nothing.
    let mut other = first.clone();
    other.id = RunId::new().to_string().parse().unwrap();
    other.run_id = going.id;
    hub.store.inner.insert_output(&other).await.unwrap();
    let before = hub.host.store.calls("insert_output");
    assert!(hub.fake.end_run(going.id, RunEnd::Success, Some(0)));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Lost, "{run:?}");
    assert_eq!(run.reason, Some(ErrorCode::RunLost), "{run:?}");
    let said = run.message.clone().unwrap_or_default();
    assert!(said.contains("could not be stored"), "{said}");
    assert_eq!(
        hub.host.store.calls("insert_output"),
        before + 1,
        "asked once"
    );
    let report = hub.deployer.run_once(hub.now()).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let tree = hub
        .layout
        .output(space.id, going.id.to_string().parse().unwrap());
    assert!(!tree.exists(), "no record names it and its run is over");
    assert_eq!(page(&hub, space.id, "index.html"), "one");
    assert_eq!(current(&hub, space.id).await.unwrap().id, first.id);
}

/// [5.1-D1, joined with 4.3-H; C58(2), C139(1)] A run whose output is kept
/// and that ends while the Hub may not work (its database's lease not
/// renewed) is not finished: its backend is not asked, its output is not
/// taken and its tree is not removed, and no try is counted against it.
/// Once the Hub may work again the output is taken over and published.
/// Mutation caught: `finish_run` not asked of the work gate (the backend
/// is asked to finish while the Hub may not work).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_ends_while_the_hub_may_not_work_is_finished_once_it_may() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    std::fs::create_dir_all(hub.layout.run_logs()).unwrap();
    let may = Arc::new(AtomicBool::new(true));
    let asked = Arc::clone(&may);
    hub.deployer
        .gate_starts(Arc::new(move || asked.load(Ordering::SeqCst)));
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    let going = until_running(&hub, going.id).await;
    assert!(hub.fake.set_run_output(
        going.id,
        FakeOutput::Files(vec![("index.html".into(), "two".into())])
    ));
    may.store(false, Ordering::SeqCst);
    assert!(hub.fake.end_run(going.id, RunEnd::Success, Some(0)));
    // Past the bound of the finish's pauses, and more than five of them.
    for _ in 0..400 {
        tick(&hub).await;
    }
    let calls = hub.fake.calls();
    assert!(
        !calls.iter().any(|c| matches!(
            c,
            Call::FinishRun { run, .. } | Call::RemoveRun { run } if *run == going.id
        )),
        "{calls:?}"
    );
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Running, "{run:?}");
    let log = std::fs::read_to_string(openseat_exec::runs::run_log(&hub.layout, going.id))
        .unwrap_or_default();
    assert!(!log.contains("could not be taken over"), "{log}");

    may.store(true, Ordering::SeqCst);
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Succeeded, "{:?}", run.message);
    assert_eq!(page(&hub, space.id, "index.html"), "two");
}

/// C59(5): what `admin status` says of a run whose record cannot be read
/// is the store's composed cause, never the text of the database's error.
/// Mutation caught: the store's error written into the entry whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_status_says_only_the_store_s_own_words_of_a_run_it_cannot_read() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    let host = hub.host.clone();
    hub.deployer.release_runs();
    drop(hub);
    host.backend
        .say_state(common::DEFAULT, Some(BackendState::Unknown));
    let hub = Hub::on(host, config());
    hub.deployer.recover().await.unwrap();
    let report = hub.deployer.resume_runs().await.unwrap();
    assert_eq!(report.unknown, vec![going.id]);
    // Every read of the run's record answers that the database is away.
    hub.host.store.arm("run", 10_000);
    hub.deployer.start_runner();
    for _ in 0..4000 {
        if hub
            .deployer
            .uncancelled_runs()
            .iter()
            .any(|said| said.contains("could not be read"))
        {
            break;
        }
        tick(&hub).await;
    }
    let said = hub.deployer.uncancelled_runs().join("\n");
    assert!(
        said.contains(openseat_types::error::DATABASE_UNAVAILABLE_MESSAGE),
        "{said}"
    );
    // The store's composed cause is the opening phrase of the error, cut
    // where a name or a colon begins; what follows is not said.
    assert!(!said.contains("`run`"), "{said}");
    assert!(!said.contains("the answer was lost"), "{said}");
}

/// A hub on PostgreSQL with a moving deadline whose backend says that it
/// stops a run at one, and a run of a job that hangs, ready to be asked for.
async fn deadline_hub(grace: Duration) -> (Hub, Space) {
    use openseat_exec::backend::Backend;
    let hub = Hub::new().await;
    let mut caps = Backend::capabilities(&hub.fake);
    caps.moving_deadline = true;
    hub.fake.set_capabilities(caps);
    hub.deployer
        .set_deadline_source(std::sync::Arc::new(|| Duration::from_secs(1_000)), grace);
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    (hub, space)
}

fn deadline_calls(hub: &Hub, run: RunId) -> Vec<(Duration, Duration)> {
    hub.fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::MoveDeadline {
                run: of,
                deadline,
                grace,
            } if of == run => Some((deadline, grace)),
            _ => None,
        })
        .collect()
}

/// [C79, C91, C141(1)] On a Hub with a moving deadline, a run on a backend
/// that stops at one is given a deadline as soon as its unit starts, on
/// the boot clock, from the last heartbeat that was sent plus the grace;
/// and its row says that it has one once that is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_has_a_deadline_from_its_start_where_the_backend_stops_at_one() {
    let (hub, space) = deadline_hub(Duration::from_secs(120)).await;
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    hub.until("the row to say that the run has a deadline", || async {
        hub.deployer.run(going.id).await.unwrap().has_deadline
    })
    .await;
    assert_eq!(
        deadline_calls(&hub, going.id),
        vec![(Duration::from_secs(1_120), Duration::from_secs(120))]
    );
}

/// [C141(1)] A run is not recorded as having a deadline before a timer is
/// armed for it: while the backend has not answered the first arming, the
/// row says that the run has none, so that the janitor does not take the
/// flag for proof that the run was stopped when a Hub that died there
/// leaves it going. The row says it once the backend has answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_is_not_recorded_as_having_a_deadline_before_its_first_arming_is_answered() {
    let (hub, space) = deadline_hub(Duration::from_secs(120)).await;
    hub.fake.hold_deadlines(true);
    let going = request(&hub, space.id).await;
    hub.until("the first arming to be asked", || async {
        !deadline_calls(&hub, going.id).is_empty()
    })
    .await;
    let run = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(run.state, RunState::Running, "{run:?}");
    for _ in 0..20 {
        tick(&hub).await;
    }
    let stored = hub.deployer.run(going.id).await.unwrap();
    assert!(
        !run.has_deadline && !stored.has_deadline,
        "the arming was not answered: {stored:?}"
    );
    hub.fake.hold_deadlines(false);
    hub.until("the row to say that the run has a deadline", || async {
        hub.deployer.run(going.id).await.unwrap().has_deadline
    })
    .await;
}

/// [C141(1)] A first arming that the backend refuses leaves the row saying
/// that the run has none, and so the run is not tried again by itself if
/// its node is gone (`may_still_run`). The loop that moves deadlines
/// records it once it can arm.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_first_arming_is_refused_is_recorded_as_having_none_until_one_is_armed() {
    let (hub, space) = deadline_hub(Duration::from_secs(120)).await;
    hub.fake.fail_deadlines(Some(Error::new(
        ErrorCode::InstanceLost,
        "scripted fault: the helper is not there",
    )));
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    hub.until("the first arming to be tried", || async {
        !deadline_calls(&hub, going.id).is_empty()
    })
    .await;
    for _ in 0..20 {
        tick(&hub).await;
    }
    assert!(!hub.deployer.run(going.id).await.unwrap().has_deadline);
    // The next round arms, and then the row says so.
    hub.fake.fail_deadlines(None);
    let me = hub.deployer.run(going.id).await.unwrap().node_id;
    hub.deployer
        .extend_deadlines(&me, Duration::from_secs(2_000), Duration::from_secs(120))
        .await
        .unwrap();
    assert!(hub.deployer.run(going.id).await.unwrap().has_deadline);
}

/// [C92, C100] A round after a rejoin moves the deadline of a run that was
/// taken back: it is made for the member this process is now, whose name
/// the run's row has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_deadline_of_a_run_that_was_taken_back_is_moved_for_the_new_member() {
    let (hub, space) = deadline_hub(Duration::from_secs(120)).await;
    let going = request(&hub, space.id).await;
    hub.until("the first arming", || async {
        hub.deployer.run(going.id).await.unwrap().has_deadline
    })
    .await;
    let before = deadline_calls(&hub, going.id).len();
    // The member of before has the run; the new one has none.
    hub.deployer.set_member("later");
    hub.deployer.renew_deadlines().await;
    assert_eq!(deadline_calls(&hub, going.id).len(), before);
    let row = hub.deployer.run(going.id).await.unwrap();
    hub.deployer.set_member(&row.node_id);
    hub.deployer.renew_deadlines().await;
    assert_eq!(deadline_calls(&hub, going.id).len(), before + 1);
    // The loop asks who it is in each round: started as one member, it
    // goes on as another.
    hub.deployer.set_member("later");
    openseat_deploy::deadlines::start(
        &hub.deployer,
        std::sync::Arc::new(|| Duration::from_secs(1_000)),
        Duration::from_secs(120),
    );
    for _ in 0..20 {
        tick(&hub).await;
    }
    assert_eq!(deadline_calls(&hub, going.id).len(), before + 1);
    hub.deployer.set_member(&row.node_id);
    hub.until("a round for the member of now", || async {
        tick(&hub).await;
        deadline_calls(&hub, going.id).len() > before + 1
    })
    .await;
}

/// [C141(1)] A backend that has not said that it can arm (a helper of the
/// release before) is given no deadline: none is asked for, the row says
/// that the run has none, and a round of the loop leaves it so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_on_a_backend_that_did_not_say_it_can_arm_has_none_and_none_is_asked_for() {
    use openseat_exec::backend::Backend;
    let (hub, space) = deadline_hub(Duration::from_secs(120)).await;
    let mut caps = Backend::capabilities(&hub.fake);
    caps.moving_deadline = false;
    hub.fake.set_capabilities(caps);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    let me = hub.deployer.run(going.id).await.unwrap().node_id;
    let round = hub
        .deployer
        .extend_deadlines(&me, Duration::from_secs(2_000), Duration::from_secs(120))
        .await
        .unwrap();
    assert_eq!(round, openseat_deploy::deadlines::Round::default());
    for _ in 0..20 {
        tick(&hub).await;
    }
    assert!(!hub.deployer.run(going.id).await.unwrap().has_deadline);
    assert!(deadline_calls(&hub, going.id).is_empty());
}

/// [C79] Without a moving deadline (SQLite, or a backend that does not
/// stop at one) a run has none, and none is set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_has_no_deadline_where_none_moves() {
    let hub = Hub::new().await;
    let space = job_space(&hub, "report", "quarto").await;
    let project = job_project("report", "quarto", "");
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(space.id, &document_files(&project, "# One\n"))
        .await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    let run = until_running(&hub, going.id).await;
    assert!(!run.has_deadline, "{run:?}");
    assert!(
        !hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::MoveDeadline { .. }))
    );
}

/// A run that its backend stopped at its moving deadline ends lost with
/// the detail `deadline` in the event, and, because it certainly does not
/// go any more, is tried again under the job's `retries` (C79, C101). A
/// run that was only given up is not (checked by the tests of the
/// janitor).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_stopped_at_its_deadline_is_lost_with_the_detail_and_tried_again() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 1\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    assert!(hub.fake.end_run(going.id, RunEnd::Deadline, None));
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Lost, "{run:?}");
    assert_eq!(run.reason, Some(ErrorCode::RunLost));
    assert!(
        run.message.unwrap_or_default().contains("its deadline"),
        "the message names the deadline"
    );
    let lost = hub.events.last("run.lost").expect("the event of the end");
    assert_eq!(lost.detail["detail"], "deadline", "{:?}", lost.detail);
    let retry = runs_of(&hub, space.id, 2).await[0].clone();
    assert_eq!(retry.retry_of, Some(run.id));
}

/// [C141(5), L4] A run that was cancelled, and that the backend then says
/// ended at its deadline, ends `cancelled` and is not tried again: the
/// cancel is decided before the way the run ended is looked at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_run_that_the_backend_reports_stopped_at_its_deadline_stays_cancelled() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "[job]\nretries = 2\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.fake.hold_run_stops(true);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    hub.deployer
        .cancel_run(going.id, Some(hub.user))
        .await
        .unwrap();
    // The stop is held, so the run is still there to be ended by the
    // host's timer in the same moment.
    assert!(hub.fake.end_run(going.id, RunEnd::Deadline, None));
    hub.fake.hold_run_stops(false);
    let run = ended(&hub, going.id).await;
    assert_eq!(run.state, RunState::Cancelled, "{run:?}");
    assert_eq!(run.reason, Some(ErrorCode::RunCancelled));
    for _ in 0..20 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.store.list_runs(space.id, None, 10).await.unwrap().len(),
        1,
        "a cancelled run is not tried again"
    );
}

/// [C151(1)] A round that lands between the take and the start of the unit
/// is told that the unit is not going. That is not an arming: the row says
/// that the run has no deadline, and says so until a timer is armed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_round_before_the_unit_starts_leaves_the_run_recorded_as_having_no_deadline() {
    let (hub, space) = deadline_hub(Duration::from_secs(120)).await;
    hub.fake.hold_run_starts(true);
    let going = request(&hub, space.id).await;
    hub.until("the run to be recorded as running", || async {
        let row = hub.deployer.run(going.id).await.unwrap();
        row.state == RunState::Running && row.instance_id.is_some()
    })
    .await;
    let me = hub.deployer.run(going.id).await.unwrap().node_id;
    let round = hub
        .deployer
        .extend_deadlines(&me, Duration::from_secs(2_000), Duration::from_secs(120))
        .await
        .unwrap();
    assert_eq!(round.failed, 0, "{round:?}");
    assert_eq!(
        deadline_calls(&hub, going.id).len(),
        1,
        "the round asked the backend"
    );
    assert!(
        !hub.deployer.run(going.id).await.unwrap().has_deadline,
        "nothing was armed"
    );
    // The unit starts, the first arming is answered, and then it says so.
    hub.fake.hold_run_starts(false);
    hub.until("the row to say that the run has a deadline", || async {
        hub.deployer.run(going.id).await.unwrap().has_deadline
    })
    .await;
}

/// [C151(1)] A round that lands after the unit ended, before the Hub has
/// stored the end, arms nothing and records nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_round_after_the_unit_ended_leaves_the_run_recorded_as_having_no_deadline() {
    let (hub, space) = deadline_hub(Duration::from_secs(120)).await;
    hub.fake.fail_deadlines(Some(Error::new(
        ErrorCode::InstanceLost,
        "scripted fault: the helper is not there",
    )));
    hub.fake.hold_run_finishes(true);
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    hub.until("the first arming to be tried", || async {
        !deadline_calls(&hub, going.id).is_empty()
    })
    .await;
    assert!(hub.fake.end_run(going.id, RunEnd::Success, Some(0)));
    hub.fake.fail_deadlines(None);
    let me = hub.deployer.run(going.id).await.unwrap().node_id;
    let before = deadline_calls(&hub, going.id).len();
    hub.deployer
        .extend_deadlines(&me, Duration::from_secs(2_000), Duration::from_secs(120))
        .await
        .unwrap();
    assert!(
        deadline_calls(&hub, going.id).len() > before,
        "it was asked"
    );
    assert!(!hub.deployer.run(going.id).await.unwrap().has_deadline);
    hub.fake.hold_run_finishes(false);
}

/// [C151, L-b] A run recorded as having a deadline, whose backend can no
/// longer arm one, is recorded as having none again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_backend_can_no_longer_arm_is_recorded_as_having_none_again() {
    use openseat_exec::backend::Backend;
    let (hub, space) = deadline_hub(Duration::from_secs(120)).await;
    let going = request(&hub, space.id).await;
    until_running(&hub, going.id).await;
    hub.until("the row to say that the run has a deadline", || async {
        hub.deployer.run(going.id).await.unwrap().has_deadline
    })
    .await;
    let mut caps = Backend::capabilities(&hub.fake);
    caps.moving_deadline = false;
    hub.fake.set_capabilities(caps);
    let me = hub.deployer.run(going.id).await.unwrap().node_id;
    hub.deployer
        .extend_deadlines(&me, Duration::from_secs(2_000), Duration::from_secs(120))
        .await
        .unwrap();
    assert!(!hub.deployer.run(going.id).await.unwrap().has_deadline);
}

/// [C153(6)] The first arming of a run whose unit is over by the time the
/// backend answers is told "not going" and records nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_arming_answered_not_going_leaves_the_run_recorded_as_having_no_deadline() {
    let (hub, space) = deadline_hub(Duration::from_secs(120)).await;
    hub.fake.hold_deadlines(true);
    hub.fake.hold_run_finishes(true);
    let going = request(&hub, space.id).await;
    hub.until("the first arming to be asked", || async {
        !deadline_calls(&hub, going.id).is_empty()
    })
    .await;
    assert!(hub.fake.end_run(going.id, RunEnd::Success, Some(0)));
    hub.fake.hold_deadlines(false);
    for _ in 0..20 {
        tick(&hub).await;
    }
    let row = hub.deployer.run(going.id).await.unwrap();
    assert_eq!(row.state, RunState::Running, "its end is held: {row:?}");
    assert!(!row.has_deadline, "{row:?}");
    hub.fake.hold_run_finishes(false);
}

/// [6.3-A, C34, C75 (5)] A run that an ended member of another node left
/// going on a backend whose units outlive their Hub is taken over by this
/// member while it runs: moved to it on the condition that the row still
/// names that member, and watched here from then on, so that its end is
/// this member's to record. A run of a member that lives is not taken.
#[tokio::test]
async fn a_run_left_by_a_member_of_another_node_is_taken_over_and_ends_here() {
    use openseat_store::model::NodeId;
    use openseat_store::repo::MemberRepo;
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let run = request(&hub, space.id).await;
    let going = until_running(&hub, run.id).await;
    assert_eq!(going.node_id, "node-1");

    // Another node's process: its member lives, so it takes nothing.
    hub.deployer.set_member("node-2");
    assert_eq!(
        hub.deployer.take_over_run(&going).await,
        openseat_deploy::TakeOver::Unknown,
        "a member that lives keeps its run: asked again later"
    );
    assert_eq!(hub.deployer.run(run.id).await.unwrap().node_id, "node-1");

    // The member is ended (declared gone, or it left with the run going).
    assert!(
        hub.store
            .leave_member(&NodeId("node-1".to_owned()), true)
            .await
            .unwrap()
    );
    join_member_as(&hub.store.inner, "node-2", "other", false).await;
    let openseat_deploy::TakeOver::Taken(moved) = hub.deployer.take_over_run(&going).await else {
        panic!("the run is taken over");
    };
    assert_eq!(moved.node_id, "node-2");
    assert_eq!(moved.state, RunState::Running);
    // A second take (a move whose answer was lost) finds it this
    // member's already.
    assert!(matches!(
        hub.deployer.take_over_run(&going).await,
        openseat_deploy::TakeOver::Taken(row) if row.node_id == "node-2"
    ));
    let watching = {
        let deployer = hub.deployer.clone();
        tokio::spawn(async move { deployer.watch_taken(*moved).await })
    };
    hub.until("the run to be watched here", || async {
        hub.clock.advance(Duration::from_millis(500));
        watching.is_finished()
    })
    .await;
    assert!(
        hub.deployer.run_in_hand(run.id),
        "carried by a task of this member"
    );
    assert_eq!(hub.fake.running_runs(), vec![run.id], "the run went on");
    assert!(hub.fake.end_run(run.id, RunEnd::Success, Some(0)));
    let done = ended(&hub, run.id).await;
    assert_eq!(done.state, RunState::Succeeded, "{done:?}");
    assert_eq!(done.node_id, "node-2");
}
