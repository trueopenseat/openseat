//! Runs of jobs as pods of the `kubernetes` kind (stage 6, piece 6.2-A)
//! over the tests' cluster, whose pods are an agent and a launcher as
//! processes of this host: the neutral cases of runs, a run that outlives
//! its backend object, `run_was_started` from the row, a pull that hangs,
//! the attempts' directories, a result given again, and the finishing by
//! a maintenance pod. A real cluster is `tests/cluster/kubernetes`.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, RunRef};
use openseat_exec::conformance::runs::{self, Hostile, HostileFound, wait_ended};
use openseat_exec::host_pod::Faults;
use openseat_exec::kubernetes::runs::why;
use openseat_exec::remote::machine::{CrashPoint, reason};
use openseat_types::error::ErrorCode;
use openseat_types::id::InstanceId;
use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
use openseat_types::spec::{OutputTree, RunEnd, RunStatus};
use std::time::{Duration, Instant};

#[path = "support/host_pod.rs"]
mod fixture;
use fixture::Fixture;

const LIMIT: Duration = Duration::from_secs(60);

fn row_of(f: &Fixture, id: &InstanceId) -> RemoteInstance {
    f.records
        .rows()
        .into_iter()
        .find(|r| r.id == *id)
        .expect("a row")
}

fn ref_of(spec: &openseat_types::spec::RunSpec) -> RunRef {
    RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    }
}

async fn no_pod_left(f: &Fixture) {
    let until = Instant::now() + Duration::from_secs(10);
    while !f.cluster.pods().is_empty() {
        assert!(
            Instant::now() < until,
            "a pod is left: {:?}",
            f.cluster.pods()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `runs::run_all` but its moving deadline, which this kind does not
/// declare (`moving_deadline` is false until 6.3-B): every case on runs
/// as pods. No hostile entry is prevented: the workload's user may make
/// each, and the Hub refuses the output naming it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_kind_passes_the_run_cases() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let h = &f.harness;
    assert!(
        !backend.capabilities().moving_deadline,
        "no moving deadline before 6.3-B: `ends_a_run_at_its_moving_deadline` is not run"
    );
    runs::succeeds_and_hands_over_its_output(&backend, h).await;
    runs::reports_the_exit_code_of_a_failure(&backend, h).await;
    runs::ends_a_run_at_its_time_limit(&backend, h).await;
    runs::stops_a_run(&backend, h).await;
    runs::refuses_an_output_with_a_link(&backend, h).await;
    let found = runs::refuses_a_hostile_output(&backend, h, &[]).await;
    assert_eq!(
        found,
        Hostile::ALL
            .iter()
            .map(|hostile| (*hostile, HostileFound::Refused))
            .collect::<Vec<_>>()
    );
    runs::drops_an_output_that_is_not_kept(&backend, h).await;
    runs::knows_nothing_of_a_run_it_never_had(&backend).await;
    runs::finds_its_parameters_in_its_working_copy(&backend, h).await;
    // Every attempt was a pod, and none is left.
    assert!(
        f.records
            .rows()
            .iter()
            .filter(|r| r.kind == RemoteKind::Run)
            .count()
            >= 10
    );
    no_pod_left(&f).await;
}

/// The run's pod is the cluster's: a new backend object (a Hub that
/// started anew) takes the run over, follows it to its end and finishes
/// it (C36, the runs column of `survives_hub_restart`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_outlives_the_backend_object() {
    let f = fixture!();
    runs::outlives_the_backend_object(|| f.kind_with(|_| {}), &f.harness, None).await;
    no_pod_left(&f).await;
}

/// The time limit is counted on the Hub's clock, and the end it gives is
/// the row's reason, written before the pod was deleted (C31).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_time_limit_ends_the_run_by_the_hubs_clock_and_the_row_says_so() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let mut spec = f.harness.run_spec("echo started; sleep 300");
    spec.timeout = openseat_types::units::Duration::from_secs(1);
    let run = backend.start_run(spec).await.unwrap();
    let status = wait_ended(&backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::TimedOut,
            exit_code: None
        }
    );
    let row = row_of(&f, &run.instance_id);
    assert_eq!(row.state, RemoteState::Closed);
    assert_eq!(row.reason.as_deref(), Some(why::TIMED_OUT));
    // A new object reads the same end from the row.
    let again = f.kind_with(|_| {});
    assert_eq!(again.run_status(&run).await.unwrap(), status);
    again.finish_run(&run, true).await.unwrap();
    again.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// `run_was_started` is the row's (§7): `Some(false)` while `asked_at`
/// is unset, so that a run whose Hub died before it asked the cluster is
/// queued again (the runner removes it and starts it again, with the
/// same run id), and `Some(true)` once it is set.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_was_started_follows_asked_at_and_a_run_that_died_with_the_hub_is_queued_again() {
    let f = fixture!();
    let dying = f.kind_with(|_| {});
    let spec = f
        .harness
        .run_spec("echo '<p>again</p>' > \"$OUT/index.html\"");
    let run = ref_of(&spec);
    assert_eq!(dying.run_was_started(&run).await, Some(false));
    dying.remote().crash_at(Some(CrashPoint::AfterInsert));
    assert!(dying.start_run(spec.clone()).await.is_err());
    drop(dying);
    let row = row_of(&f, &run.instance_id);
    assert_eq!(row.asked_at, None);
    assert_eq!(row.run_id, Some(run.run_id));
    // The next Hub: never started, so queued again with its attempt.
    let next = f.kind_with(|_| {});
    assert!(next.start_record_lasts());
    assert_eq!(next.run_was_started(&run).await, Some(false));
    next.remove_run(&run).await.unwrap();
    let mut again = spec.clone();
    again.instance_id = InstanceId::new();
    let rerun = next.start_run(again).await.expect("started again");
    assert_eq!(rerun.run_id, run.run_id);
    assert_eq!(next.run_was_started(&rerun).await, Some(true));
    let status = wait_ended(&next, &rerun, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        }
    );
    let finished = next.finish_run(&rerun, true).await.unwrap();
    assert!(matches!(
        finished.output,
        OutputTree::Accepted { files: 1, .. }
    ));
    next.remove_run(&rerun).await.unwrap();

    // Asked of the cluster, then the Hub died: started, and looked for.
    let dying = f.kind_with(|cfg| cfg.no_pod_grace = Duration::from_millis(500));
    let spec = f.harness.run_spec("echo hello");
    let run = ref_of(&spec);
    dying.remote().crash_at(Some(CrashPoint::AfterAsked));
    assert!(dying.start_run(spec).await.is_err());
    drop(dying);
    assert!(row_of(&f, &run.instance_id).asked_at.is_some());
    let next = f.kind_with(|cfg| cfg.no_pod_grace = Duration::from_millis(500));
    assert_eq!(next.run_was_started(&run).await, Some(true));
    // No pod was made: positive evidence, once the grace is past.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(next.run_status(&run).await.unwrap(), RunStatus::Lost);
    next.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// C59: with a pull that hangs, the Hub ends the run at `startup_timeout`
/// by its own clock and does not wait for the pod's backstop, which is
/// later by the time limit and a minute: at the start, and where the Hub
/// that began the start died and another reads the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_that_hangs_ends_the_run_at_the_start_timeout() {
    let f = fixture!();
    let startup = Duration::from_secs(2);
    let backend = f.kind_with(|cfg| cfg.startup_timeout = startup);
    f.cluster.set_faults(Faults {
        pull_hangs: Some("ErrImagePull: the registry does not answer".to_owned()),
        ..Faults::default()
    });
    let spec = f.harness.run_spec("echo never");
    let run = ref_of(&spec);
    let began = Instant::now();
    let error = backend.start_run(spec).await.unwrap_err();
    let took = began.elapsed();
    assert_eq!(error.code, ErrorCode::BackendImageMissing, "{error:?}");
    assert!(
        took >= startup && took < Duration::from_secs(20),
        "the start was given up after {took:?}; the backstop is {}s",
        openseat_exec::kubernetes::runs::backstop_seconds(Duration::from_secs(120), startup)
    );
    no_pod_left(&f).await;
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    assert!(matches!(
        backend.run_status(&run).await.unwrap(),
        RunStatus::SetupFailed { .. }
    ));
    let row = row_of(&f, &run.instance_id);
    assert_eq!(row.reason.as_deref(), Some(reason::IMAGE_MISSING));
    backend.remove_run(&run).await.unwrap();

    // The Hub that began the start dies while the pull hangs; the next
    // reads the run, past the start timeout, by its own clock.
    let spec = f.harness.run_spec("echo never");
    let run = ref_of(&spec);
    let dying = f.kind_with(|cfg| cfg.startup_timeout = Duration::from_secs(60));
    let starting = tokio::spawn(async move {
        let _ = dying.start_run(spec).await;
    });
    let until = Instant::now() + Duration::from_secs(10);
    while f.cluster.pods().is_empty() {
        assert!(Instant::now() < until, "the pod was not made");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    starting.abort();
    let _ = starting.await;
    let next = f.kind_with(|cfg| cfg.startup_timeout = startup);
    assert_eq!(next.run_status(&run).await.unwrap(), RunStatus::Running);
    tokio::time::sleep(startup + Duration::from_millis(300)).await;
    let status = next.run_status(&run).await.unwrap();
    assert!(
        matches!(&status, RunStatus::SetupFailed { message } if message.contains("registry")),
        "{status:?}"
    );
    assert_eq!(
        row_of(&f, &run.instance_id).reason.as_deref(),
        Some(why::START_TIMED_OUT)
    );
    no_pod_left(&f).await;
    f.cluster.set_faults(Faults::default());
    next.finish_run(&run, true).await.unwrap();
    next.remove_run(&run).await.unwrap();
}

/// Two attempts write to two directories (each is a run id of its own),
/// and a run started again under its id finds nothing of the earlier
/// start in its output.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_attempts_write_to_different_directories() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let first = f
        .harness
        .run_spec("echo first > \"$OUT/index.html\"; sleep 1");
    let second = f
        .harness
        .run_spec("echo second > \"$OUT/index.html\"; sleep 1");
    let (a, b) = (ref_of(&first), ref_of(&second));
    assert_ne!(first.output_path, second.output_path);
    backend.start_run(first.clone()).await.unwrap();
    backend.start_run(second.clone()).await.unwrap();
    for run in [&a, &b] {
        wait_ended(&backend, run, LIMIT).await;
    }
    for (run, spec, text) in [(&a, &first, "first\n"), (&b, &second, "second\n")] {
        let finished = backend.finish_run(run, true).await.unwrap();
        let OutputTree::Accepted { path, .. } = &finished.output else {
            panic!("{finished:?}");
        };
        assert_eq!(Some(path), spec.output_path.as_ref());
        assert_eq!(
            std::fs::read_to_string(path.join("index.html")).unwrap(),
            text
        );
    }
    backend.remove_run(&a).await.unwrap();
    backend.remove_run(&b).await.unwrap();

    // The same run id again, under a new instance id, after an attempt
    // that left its output: emptied before the pod is made.
    let spec = f.harness.run_spec("echo old > \"$OUT/old.txt\"; exit 3");
    let run = backend.start_run(spec.clone()).await.unwrap();
    wait_ended(&backend, &run, LIMIT).await;
    let mut again = spec.clone();
    again.instance_id = InstanceId::new();
    again.command[2] = "ls \"$OUT\"; echo new > \"$OUT/index.html\"".to_owned();
    let rerun = backend.start_run(again).await.unwrap();
    wait_ended(&backend, &rerun, LIMIT).await;
    let finished = backend.finish_run(&rerun, true).await.unwrap();
    assert!(
        matches!(finished.output, OutputTree::Accepted { files: 1, .. }),
        "{finished:?}"
    );
    let out = spec.output_path.unwrap();
    assert!(!out.join("old.txt").exists());
    assert_eq!(row_of(&f, &run.instance_id).state, RemoteState::Closed);
    backend.remove_run(&rerun).await.unwrap();
    no_pod_left(&f).await;
}

/// The result of a finishing is written before the pod or any directory
/// is deleted, and given again: by the same object, by a new one, and,
/// once the runner moved the output away, without it (R1).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_stored_result_is_given_again() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let spec = f
        .harness
        .run_spec("echo '<p>kept</p>' > \"$OUT/index.html\"");
    let output = spec.output_path.clone().unwrap();
    let run = backend.start_run(spec).await.unwrap();
    wait_ended(&backend, &run, LIMIT).await;
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert!(matches!(
        finished.output,
        OutputTree::Accepted {
            files: 1,
            size: 12,
            ..
        }
    ));
    let row = row_of(&f, &run.instance_id);
    assert!(
        row.finish
            .as_deref()
            .is_some_and(|t| t.contains("\"what\":\"run\"")),
        "{:?}",
        row.finish
    );
    assert_eq!(row.state, RemoteState::Closed, "the pod was deleted after");
    assert_eq!(backend.finish_run(&run, true).await.unwrap(), finished);
    let next = f.kind_with(|_| {});
    assert_eq!(next.finish_run(&run, true).await.unwrap(), finished);
    assert_eq!(next.run_status(&run).await.unwrap(), finished.status);
    // The runner moves the output to its place.
    let moved = output.with_file_name("published");
    std::fs::rename(&output, &moved).unwrap();
    let again = next.finish_run(&run, true).await.unwrap();
    assert_eq!(again.status, finished.status);
    assert_eq!(again.output, OutputTree::None);
    std::fs::rename(&moved, &output).unwrap();
    next.remove_run(&run).await.unwrap();
    assert_eq!(next.run_status(&run).await.unwrap(), RunStatus::Lost);
    no_pod_left(&f).await;
}

/// C30: when the agent of the run's pod does not answer, the pod is
/// deleted and a maintenance pod that mounts only the run's output does
/// the checks; the Hub's own copy and check follow as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_maintenance_pod_finishes_the_output_when_the_agent_does_not() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    backend.work().mute_agent(true);
    let spec = f.harness.run_spec(
        "mkdir \"$OUT/sub\"; echo '<p>hello</p>' > \"$OUT/index.html\"; \
         echo data > \"$OUT/sub/a.txt\"; chmod 600 \"$OUT/sub/a.txt\"",
    );
    let output = spec.output_path.clone().unwrap();
    let run = backend.start_run(spec).await.unwrap();
    wait_ended(&backend, &run, LIMIT).await;
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert_eq!(
        finished.output,
        OutputTree::Accepted {
            path: output.clone(),
            size: 18,
            files: 2
        }
    );
    let maintenance = f
        .records
        .rows()
        .into_iter()
        .filter(|r| r.kind == RemoteKind::Maintenance)
        .count();
    assert_eq!(maintenance, 1, "one maintenance pod finished the output");
    backend.remove_run(&run).await.unwrap();

    // A hostile entry: refused by the maintenance pod's check.
    let spec = f
        .harness
        .run_spec("echo ok > \"$OUT/index.html\"; mkfifo \"$OUT/qx-fifo\"");
    let output = spec.output_path.clone().unwrap();
    let run = backend.start_run(spec).await.unwrap();
    wait_ended(&backend, &run, LIMIT).await;
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert!(
        matches!(&finished.output, OutputTree::Refused { .. }),
        "{finished:?}"
    );
    assert!(!output.exists());
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}
