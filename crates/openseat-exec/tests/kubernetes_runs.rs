//! Runs of jobs as pods of the `kubernetes` kind (stage 6, piece 6.2-A)
//! over the tests' cluster, whose pods are an agent and a launcher as
//! processes of this host: the neutral cases of runs, a run that outlives
//! its backend object, `run_was_started` from the row, a pull that hangs,
//! the attempts' directories, a result given again, and the finishing by
//! a maintenance pod. A real cluster is `tests/cluster/kubernetes`.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, DeadlineSet, RunRef};
use openseat_exec::conformance::runs::{self, Hostile, HostileFound, wait_ended};
use openseat_exec::host_pod::Faults;
use openseat_exec::kubernetes::runs::why;
use openseat_exec::kubernetes::tasks::{Crash, PodRoom};
use openseat_exec::remote::cluster::PodFailure;
use openseat_exec::remote::machine::{CrashPoint, reason};
use openseat_types::error::ErrorCode;
use openseat_types::id::InstanceId;
use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
use openseat_types::spec::{OutputTree, RunEnd, RunStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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

/// Every case of `runs::run_all` on runs as pods, the moving deadline
/// held by the agent among them (piece 6.3-B). No hostile entry is
/// prevented: the workload's user may make each, and the Hub refuses the
/// output naming it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_kind_passes_the_run_cases() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let h = &f.harness;
    assert!(
        backend.capabilities().moving_deadline,
        "the agent holds a run's moving deadline (6.3-B)"
    );
    runs::ends_a_run_at_its_moving_deadline(&backend, h).await;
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
            >= 13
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

/// A run without a working copy and without outputs (a script type whose
/// plan reads the bundle in place and keeps nothing): the Hub's spec has
/// neither path, and the kind starts it all the same. The cluster showed
/// every such run refused as `backend.volume_mismatch` ("a run of this
/// kind has its working copy and its output where the Hub's layout puts
/// them"), a bash script's one-off run among them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_without_a_working_copy_or_outputs_is_started() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let mut spec = f.harness.run_spec("echo in place");
    spec.workdir = spec.bundle_path.clone();
    spec.work_path = None;
    spec.output_path = None;
    let run = backend
        .start_run(spec)
        .await
        .expect("a run without a copy or outputs starts");
    let status = wait_ended(&backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        }
    );
    backend.finish_run(&run, false).await.unwrap();
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// A start the kind refuses before anything runs (here the cluster
/// refuses the pod) is marked as having made nothing, so the runner
/// removes nothing after it: the kind leaves none of the run's
/// directories behind. The cluster showed `runs/<run>` and
/// `logs/runs/<instance>` left by every refused start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_refused_before_anything_ran_leaves_no_directory() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    f.cluster.set_faults(Faults {
        refuse_creates: Some("refused by the test".to_owned()),
        ..Faults::default()
    });
    let spec = f.harness.run_spec("echo never");
    let (run, instance) = (spec.run_id, spec.instance_id.clone());
    let error = backend
        .start_run(spec)
        .await
        .expect_err("the pod is refused");
    f.cluster.set_faults(Faults::default());
    assert!(
        openseat_exec::error::refused_before_start(&error),
        "the start is marked as having made nothing: {error}"
    );
    assert!(
        !f.layout.run_scratch(run).exists(),
        "the run's directory is left"
    );
    assert!(
        !f.layout.run_logs().join(instance.as_str()).exists(),
        "the agent's log directory of the run is left"
    );
    no_pod_left(&f).await;
}

/// Values for a file of parameters without a working copy to put them in
/// are refused, as on the other kinds, and nothing is made: they are not
/// dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parameters_for_a_file_without_a_working_copy_are_refused() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let mut spec = f.harness.run_spec("echo in place");
    spec.workdir = spec.bundle_path.clone();
    spec.work_path = None;
    spec.params_file = Some("{\"a\": 1}".to_owned());
    let run = spec.run_id;
    let error = backend
        .start_run(spec)
        .await
        .expect_err("the values have no place");
    assert_eq!(error.code, ErrorCode::RunFailed, "{error}");
    assert!(error.message.contains("file of parameters"), "{error}");
    assert!(!f.layout.run_scratch(run).exists());
    assert!(f.cluster.pods().is_empty());
}

/// [C18] A pod that was admitted changed (a mutating webhook) is deleted
/// and the start is answered as having made nothing, but the pod may still
/// be there, being deleted, with the run's directories mounted: they stay
/// until no pod of the attempt can be found, so that no kubelet makes a
/// sub-path again under a pod that still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mutated_pod_that_lingers_keeps_the_runs_directories() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    f.cluster.set_faults(Faults {
        mutate_shape: true,
        linger_deleted: Some(Duration::from_secs(600)),
        ..Faults::default()
    });
    let spec = f.harness.run_spec("echo never");
    let (run, instance) = (spec.run_id, spec.instance_id.clone());
    let error = backend
        .start_run(spec)
        .await
        .expect_err("the admitted pod differs");
    assert!(
        openseat_exec::error::refused_before_start(&error),
        "{error}"
    );
    let lingering: Vec<String> = f.cluster.pods().into_iter().map(|p| p.name).collect();
    assert_eq!(lingering.len(), 1, "the deleted pod is still shown");
    assert!(
        f.layout.run_scratch(run).exists(),
        "the run's directory was removed while its pod may still run"
    );
    assert!(f.layout.run_logs().join(instance.as_str()).exists());
    f.cluster.set_faults(Faults::default());
    for name in lingering {
        f.cluster.vanish(&name);
    }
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

fn pod_of(id: &InstanceId) -> String {
    openseat_exec::remote::cluster::pod_name(id.as_str())
}

/// Waits until the cluster shows the run's application as ended.
async fn app_ended(f: &Fixture, id: &InstanceId) {
    let name = pod_of(id);
    let until = Instant::now() + LIMIT;
    loop {
        if f.cluster
            .pods()
            .iter()
            .any(|p| p.name == name && p.terminated.is_some())
        {
            return;
        }
        assert!(Instant::now() < until, "the run's application did not end");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until the cluster shows the run's application as running.
async fn app_running(f: &Fixture, id: &InstanceId) {
    let name = pod_of(id);
    let until = Instant::now() + LIMIT;
    while !f
        .cluster
        .pods()
        .iter()
        .any(|p| p.name == name && p.app_started_ms.is_some())
    {
        assert!(
            Instant::now() < until,
            "the run's application did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn deadline() -> PodFailure {
    PodFailure::Other(
        "DeadlineExceeded: Pod was active on the node longer than the specified deadline"
            .to_owned(),
    )
}

/// M1 (C31): the agent's container keeps the pod running after the
/// application ended, so the backstop may end the pod of a run that had
/// succeeded (a Hub that was away longer than the deadline). The
/// application's own end decides, and its output is taken; only an end
/// that is the deadline's kill is a time-out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backstop_after_the_runs_own_end_leaves_that_end() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let spec = f
        .harness
        .run_spec("echo '<p>done</p>' > \"$OUT/index.html\"");
    let run = backend.start_run(spec).await.unwrap();
    app_ended(&f, &run.instance_id).await;
    // The Hub that started it is gone before it stored the end: the next
    // reads it from the pod alone.
    drop(backend);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut row = row_of(&f, &run.instance_id);
    row.exit_code = None;
    row.exit_reason = None;
    f.records.put(row);
    f.cluster.set_failure(&pod_of(&run.instance_id), deadline());
    let next = f.kind_with(|_| {});
    assert_eq!(
        next.run_status(&run).await.unwrap(),
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        }
    );
    let finished = next.finish_run(&run, true).await.unwrap();
    assert!(
        matches!(finished.output, OutputTree::Accepted { files: 1, .. }),
        "{finished:?}"
    );
    next.remove_run(&run).await.unwrap();

    // Killed by the deadline: the backstop's end.
    let backend = next;
    let spec = f.harness.run_spec("sleep 300");
    let run = backend.start_run(spec).await.unwrap();
    app_running(&f, &run.instance_id).await;
    f.cluster
        .set_terminated(&pod_of(&run.instance_id), 137, "Error");
    f.cluster.set_failure(&pod_of(&run.instance_id), deadline());
    assert_eq!(
        wait_ended(&backend, &run, LIMIT).await,
        RunStatus::Ended {
            end: RunEnd::TimedOut,
            exit_code: None
        }
    );
    backend.finish_run(&run, true).await.unwrap();
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// M2 (C35, C71 (1)): a run the Hub ends (its time limit) is `Running`
/// until its pod is shown gone: a pod that stays terminating may still
/// write, and a run concluded beside it could be started again. Then
/// the reason written first is the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_is_not_concluded_while_its_deleted_pod_is_still_there() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    f.cluster.set_faults(Faults {
        linger_deleted: Some(Duration::from_secs(4)),
        ..Faults::default()
    });
    let mut spec = f.harness.run_spec("sleep 300");
    spec.timeout = openseat_types::units::Duration::from_secs(1);
    let run = backend.start_run(spec).await.unwrap();
    app_running(&f, &run.instance_id).await;
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let began = Instant::now();
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Running);
    assert_eq!(
        row_of(&f, &run.instance_id).reason.as_deref(),
        Some(why::TIMED_OUT),
        "the reason is written before the pod is deleted"
    );
    assert!(f.cluster.pods().iter().any(|p| p.deleting));
    // A new object sees the same: the pod is still there.
    let next = f.kind_with(|_| {});
    assert_eq!(next.run_status(&run).await.unwrap(), RunStatus::Running);
    let status = wait_ended(&next, &run, LIMIT).await;
    assert!(
        began.elapsed() >= Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::TimedOut,
            exit_code: None
        }
    );
    f.cluster.set_faults(Faults::default());
    next.finish_run(&run, true).await.unwrap();
    next.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// A pod deleted from outside while its run goes: once a fresh look
/// finds no pod, the run is lost (positive evidence, C35).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_deleted_from_outside_mid_run_is_a_lost_run() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let run = backend
        .start_run(f.harness.run_spec("sleep 300"))
        .await
        .unwrap();
    app_running(&f, &run.instance_id).await;
    f.cluster.vanish(&pod_of(&run.instance_id));
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Lost);
    let row = row_of(&f, &run.instance_id);
    assert_eq!(row.reason.as_deref(), Some(reason::POD_GONE));
    backend.finish_run(&run, true).await.unwrap();
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// L1 (C73 (9)): an eviction for the pod's own limits is its storage's
/// (a memory kill is the container's `OOMKilled` or 137): the run failed,
/// and is not shown as a memory kill.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_eviction_for_the_pods_own_storage_is_a_failure_not_a_memory_kill() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let run = backend
        .start_run(f.harness.run_spec("sleep 300"))
        .await
        .unwrap();
    app_running(&f, &run.instance_id).await;
    f.cluster.set_failure(
        &pod_of(&run.instance_id),
        PodFailure::OverOwnLimit(
            "Evicted: Pod ephemeral local storage usage exceeds the total limit of containers \
             1Gi."
                .to_owned(),
        ),
    );
    let status = wait_ended(&backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: None
        }
    );
    assert_eq!(
        row_of(&f, &run.instance_id).reason.as_deref(),
        Some(why::OVER_LIMIT)
    );
    // Read back from the closed row the same.
    let next = f.kind_with(|_| {});
    assert_eq!(next.run_status(&run).await.unwrap(), status);
    next.finish_run(&run, true).await.unwrap();
    next.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// A room for pods that counts what it is asked for (C37).
#[derive(Default)]
struct Room {
    most: usize,
    held: Arc<AtomicUsize>,
}

struct Taken(Arc<AtomicUsize>);

impl Drop for Taken {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl PodRoom for Room {
    fn take(&self, backend: &str, memory: u64) -> Option<Box<dyn Send + Sync>> {
        if self.held.load(Ordering::SeqCst) >= self.most {
            return None;
        }
        Some(self.count(backend, memory))
    }

    fn count(&self, _backend: &str, _memory: u64) -> Box<dyn Send + Sync> {
        self.held.fetch_add(1, Ordering::SeqCst);
        Box::new(Taken(self.held.clone()))
    }
}

/// M3 (C37): with room for one pod, held by the Hub for the run, the
/// maintenance pod that finishes the output takes the run pod's place
/// once that pod is shown gone, and needs no room of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn at_capacity_one_a_maintenance_pod_finishes_the_runs_output() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let room = Room {
        most: 1,
        ..Room::default()
    };
    let held = room.held.clone();
    let room = Arc::new(room);
    backend.work().rooms().set(room.clone());
    backend.work().mute_agent(true);
    // The Hub's room for the run, as it holds it while the run goes.
    let slot = room
        .take(fixture::BACKEND, 512 << 20)
        .expect("room for the run");
    let spec = f
        .harness
        .run_spec("echo '<p>one</p>' > \"$OUT/index.html\"");
    let run = backend.start_run(spec).await.unwrap();
    wait_ended(&backend, &run, LIMIT).await;
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert!(
        matches!(finished.output, OutputTree::Accepted { files: 1, .. }),
        "{finished:?}"
    );
    let rows = f.records.rows();
    let maintenance = rows
        .iter()
        .find(|r| r.kind == RemoteKind::Maintenance)
        .expect("a maintenance pod finished the output");
    let run_row = row_of(&f, &run.instance_id);
    assert!(
        run_row
            .ended_at
            .is_some_and(|ended| ended <= maintenance.started_at),
        "the run's pod was ended before the maintenance pod was asked for"
    );
    assert_eq!(
        held.load(Ordering::SeqCst),
        1,
        "only the run's room is held"
    );
    drop(slot);
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// L3: `remove_run` without a row removes `runs/<run>` by the run's id;
/// and an earlier attempt's removal leaves what a later attempt of the
/// same run made, which names its attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removal_by_the_runs_id_and_never_of_a_later_attempts_directories() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    // A directory with no row: a start that made it and died before
    // its row (or a row the housekeeping deleted).
    let spec = f.harness.run_spec("echo x");
    let run = ref_of(&spec);
    let scratch = f.layout.run_scratch(run.run_id);
    std::fs::create_dir_all(scratch.join("output")).unwrap();
    std::fs::write(scratch.join("output/left.txt"), b"x").unwrap();
    backend.remove_run(&run).await.unwrap();
    assert!(!scratch.exists(), "runs/<run> is removed without a row");

    // Two attempts under one run id: the first ended, the second started
    // after it, and the first's removal comes late.
    let spec = f
        .harness
        .run_spec("echo first > \"$OUT/index.html\"; exit 3");
    let first = backend.start_run(spec.clone()).await.unwrap();
    wait_ended(&backend, &first, LIMIT).await;
    let mut again = spec.clone();
    again.instance_id = InstanceId::new();
    again.command[2] = "echo second > \"$OUT/index.html\"; sleep 1".to_owned();
    let second = backend.start_run(again).await.unwrap();
    backend.remove_run(&first).await.unwrap();
    let scratch = f.layout.run_scratch(second.run_id);
    assert!(scratch.exists(), "the later attempt's directories stay");
    assert_eq!(backend.run_status(&first).await.unwrap(), RunStatus::Lost);
    let status = wait_ended(&backend, &second, LIMIT).await;
    assert!(
        matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::Success,
                ..
            }
        ),
        "{status:?}"
    );
    let finished = backend.finish_run(&second, true).await.unwrap();
    let OutputTree::Accepted { path, .. } = &finished.output else {
        panic!("{finished:?}");
    };
    assert_eq!(
        std::fs::read_to_string(path.join("index.html")).unwrap(),
        "second\n"
    );
    backend.remove_run(&second).await.unwrap();
    assert!(!scratch.exists());
    no_pod_left(&f).await;
}

/// C30: the output changed after the agent listed it (a writer that
/// outlived the run): the Hub's copy differs from the list, and the
/// output is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_output_changed_after_the_agents_list_is_refused() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    backend.work().after_agent_finished(Some(Arc::new(
        |_pod: &InstanceId, tree: &std::path::Path| {
            std::fs::write(tree.join("late.txt"), b"written after the list").unwrap();
        },
    )));
    let spec = f.harness.run_spec("echo '<p>a</p>' > \"$OUT/index.html\"");
    let run = backend.start_run(spec).await.unwrap();
    wait_ended(&backend, &run, LIMIT).await;
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert!(
        matches!(&finished.output, OutputTree::Refused { reason } if reason.contains("differs")),
        "{finished:?}"
    );
    backend.work().after_agent_finished(None);
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// A Hub that stopped after it moved the finished output aside: the
/// next takes the copy from where it was moved, without a list.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_after_the_output_was_moved_aside_is_finished_by_the_next_hub() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let spec = f
        .harness
        .run_spec("echo '<p>aside</p>' > \"$OUT/index.html\"");
    let output = spec.output_path.clone().unwrap();
    let run = backend.start_run(spec).await.unwrap();
    wait_ended(&backend, &run, LIMIT).await;
    backend.work().crash_at(Some(Crash::AfterOutputAside));
    assert!(backend.finish_run(&run, true).await.is_err());
    assert!(!output.exists(), "moved aside");
    drop(backend);
    let next = f.kind_with(|_| {});
    let finished = next.finish_run(&run, true).await.unwrap();
    assert_eq!(
        finished.output,
        OutputTree::Accepted {
            path: output.clone(),
            size: 13,
            files: 1
        }
    );
    assert_eq!(
        std::fs::read_to_string(output.join("index.html")).unwrap(),
        "<p>aside</p>\n"
    );
    next.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// The clock from boot, as the Hub counts a deadline on it.
fn boot_now() -> Duration {
    let at = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    Duration::new(at.tv_sec as u64, at.tv_nsec as u32)
}

const GRACE: Duration = Duration::from_secs(120);

/// A run that goes on, started and seen running.
async fn a_run_that_goes_on(
    f: &Fixture,
    backend: &openseat_exec::kubernetes::KubernetesBackend,
) -> RunRef {
    let run = backend
        .start_run(f.harness.run_spec("echo started; sleep 300"))
        .await
        .unwrap();
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Running);
    run
}

async fn stop_and_remove(backend: &openseat_exec::kubernetes::KubernetesBackend, run: &RunRef) {
    backend.stop_run(run, Duration::from_secs(2)).await.unwrap();
    wait_ended(backend, run, LIMIT).await;
    backend.finish_run(run, false).await.unwrap();
    backend.remove_run(run).await.unwrap();
}

/// [6.3-B, C36] `move_run_deadline` is `Armed` only once the agent has
/// acknowledged the confirmation: a run the kind has no pod of is not
/// going, and an agent that does not answer (its node frozen) arms
/// nothing; once it answers again, the deadline is armed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn move_run_deadline_is_armed_only_after_the_agent_acknowledged() {
    let f = fixture!();
    let backend = f.kind_with(|cfg| cfg.connect_wait = Duration::from_secs(2));
    let none = RunRef {
        run_id: openseat_types::id::RunId::new(),
        instance_id: InstanceId::new(),
    };
    assert_eq!(
        backend
            .move_run_deadline(&none, boot_now() + GRACE, GRACE)
            .await
            .unwrap(),
        DeadlineSet::NotGoing,
        "no pod: nothing holds a deadline"
    );
    let run = a_run_that_goes_on(&f, &backend).await;
    let pod = openseat_exec::remote::cluster::pod_name(run.instance_id.as_str());
    f.cluster.pause_agent(&pod);
    let answer = backend
        .move_run_deadline(&run, boot_now() + GRACE, GRACE)
        .await;
    assert!(
        !matches!(answer, Ok(DeadlineSet::Armed)),
        "an agent that did not answer armed nothing: {answer:?}"
    );
    f.cluster.resume_agent(&pod);
    let mut armed = None;
    for _ in 0..20 {
        match backend
            .move_run_deadline(&run, boot_now() + GRACE, GRACE)
            .await
        {
            Ok(answer) => {
                armed = Some(answer);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
    assert_eq!(armed, Some(DeadlineSet::Armed));
    stop_and_remove(&backend, &run).await;
    // An ended run holds no deadline any more.
    assert_eq!(
        backend
            .move_run_deadline(&run, boot_now() + GRACE, GRACE)
            .await
            .unwrap(),
        DeadlineSet::NotGoing
    );
    no_pod_left(&f).await;
}

/// [6.3-B, C36] A Hub out of contact sends no more confirmations: the
/// agent ends the run at the deadline it holds, on its own clock, and
/// writes the mark `deadline` in its own directory; a Hub that comes back
/// reads the run's end as `Deadline` by that mark.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hub_out_of_contact_ends_the_run_at_the_agents_deadline_with_the_mark() {
    let f = fixture!();
    let run = {
        let backend = f.kind_with(|_| {});
        let run = a_run_that_goes_on(&f, &backend).await;
        assert_eq!(
            backend
                .move_run_deadline(&run, boot_now() + Duration::from_secs(3), GRACE)
                .await
                .unwrap(),
            DeadlineSet::Armed
        );
        run
        // The Hub is gone: its object, and every connection of it.
    };
    let mark = openseat_exec::kubernetes::runs::agent_log_dir(&f.layout, &run.instance_id)
        .join(openseat_agent::deadline::MARK_NAME);
    let until = Instant::now() + Duration::from_secs(30);
    while !mark.exists() {
        assert!(Instant::now() < until, "no mark at the deadline");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let back = f.kind_with(|_| {});
    let status = wait_ended(&back, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Deadline,
            exit_code: None
        }
    );
    // The end is stored, and read again so.
    let again = f.kind_with(|_| {});
    assert_eq!(again.run_status(&run).await.unwrap(), status);
    let finished = again.finish_run(&run, false).await.unwrap();
    assert_eq!(finished.status, status);
    again.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// [6.3-B, C36, C34] A run on a node that cannot be reached is
/// `may_still_run`: no deadline is armed for it (so its row never says it
/// has one, and a holder that is lost leaves it not retried), and the run
/// is not concluded while the node does not answer. (A confirmation the
/// Hub gave up on may still reach the agent when the node answers again:
/// the agent times it from the moment the Hub stamped it, so it never
/// sets the agent's deadline later than the Hub's; see
/// `a_confirmation_delivered_late_does_not_move_the_deadline_past_the_hubs`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_on_an_unreachable_node_is_may_still_run() {
    let f = fixture!();
    let backend = f.kind_with(|cfg| cfg.connect_wait = Duration::from_secs(2));
    let run = a_run_that_goes_on(&f, &backend).await;
    let pod = openseat_exec::remote::cluster::pod_name(run.instance_id.as_str());
    f.cluster.pause_agent(&pod);
    let answer = backend
        .move_run_deadline(&run, boot_now() + Duration::from_secs(1), GRACE)
        .await;
    assert!(
        !matches!(answer, Ok(DeadlineSet::Armed)),
        "nothing is armed on a node that cannot be reached: {answer:?}"
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        backend.run_status(&run).await.unwrap(),
        RunStatus::Running,
        "the run may still run"
    );
    f.cluster.resume_agent(&pod);
    stop_and_remove(&backend, &run).await;
    no_pod_left(&f).await;
}

/// [6.3-B, C36] A confirmation that reaches the agent late (here, held
/// while the node was frozen, long after the Hub gave up on it) does not
/// move the agent's deadline past the Hub's: the agent times it from the
/// moment the Hub stamped it, and ends the run at once when that deadline
/// is past, not what was left of it after the confirmation came.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_confirmation_delivered_late_does_not_move_the_deadline_past_the_hubs() {
    let f = fixture!();
    let backend = f.kind_with(|cfg| cfg.connect_wait = Duration::from_secs(2));
    let run = a_run_that_goes_on(&f, &backend).await;
    let pod = openseat_exec::remote::cluster::pod_name(run.instance_id.as_str());
    let began = Instant::now();
    f.cluster.pause_agent(&pod);
    let answer = backend
        .move_run_deadline(&run, boot_now() + Duration::from_secs(6), GRACE)
        .await;
    assert!(
        !matches!(answer, Ok(DeadlineSet::Armed)),
        "nothing is armed while the node is frozen: {answer:?}"
    );
    // The Hub's deadline passes while the node is frozen.
    tokio::time::sleep(Duration::from_secs(10).saturating_sub(began.elapsed())).await;
    f.cluster.resume_agent(&pod);
    let resumed = Instant::now();
    let status = wait_ended(&backend, &run, Duration::from_secs(5)).await;
    assert!(
        resumed.elapsed() < Duration::from_secs(5),
        "the run ends at once, not six seconds after the confirmation came"
    );
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Deadline,
            exit_code: None
        }
    );
    backend.finish_run(&run, false).await.unwrap();
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// [6.3-B, C36, M2] A run that ended by itself is its own end, even with
/// the agent's mark in place (one that succeeded as its deadline came):
/// only an end by the stop's signal is the deadline's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_that_succeeded_as_its_deadline_came_is_a_success() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let run = backend
        .start_run(f.harness.run_spec("sleep 3; exit 0"))
        .await
        .unwrap();
    let dir = openseat_exec::kubernetes::runs::agent_log_dir(&f.layout, &run.instance_id);
    let mark = openseat_agent::deadline::Mark {
        wall_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64,
        boot_ms: 1,
        stopped: true,
    };
    std::fs::write(dir.join(openseat_agent::deadline::MARK_NAME), mark.text()).unwrap();
    let status = wait_ended(&backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        }
    );
    // Read again so by a Hub that started anew.
    let again = f.kind_with(|_| {});
    assert_eq!(again.run_status(&run).await.unwrap(), status);
    again.finish_run(&run, false).await.unwrap();
    again.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// [6.3-B, C36, L2] An end by the stop's signal whose mark cannot be read
/// (here the mark is not a file) is not concluded: the status is an
/// error, not a failure, until the mark can be read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_end_whose_mark_cannot_be_read_is_not_concluded() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let run = backend
        .start_run(f.harness.run_spec("sleep 2; kill -TERM $$"))
        .await
        .unwrap();
    let dir = openseat_exec::kubernetes::runs::agent_log_dir(&f.layout, &run.instance_id);
    let mark = dir.join(openseat_agent::deadline::MARK_NAME);
    std::fs::create_dir(&mark).unwrap();
    app_ended(&f, &run.instance_id).await;
    for _ in 0..3 {
        let status = backend.run_status(&run).await;
        assert!(status.is_err(), "not concluded: {status:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    std::fs::remove_dir(&mark).unwrap();
    let status = wait_ended(&backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(143)
        },
        "no mark: the signal was not the agent's stop"
    );
    backend.finish_run(&run, false).await.unwrap();
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// [6.3-B, C36, L-c] An end by the stop's signal whose agent directory is
/// gone can never be told: the run is `Lost` at once (the runner then goes
/// by whether a deadline was armed), not an error for ever, and not a
/// failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_end_whose_agent_directory_is_gone_is_lost() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let run = backend
        .start_run(f.harness.run_spec("sleep 2; kill -TERM $$"))
        .await
        .unwrap();
    let dir = openseat_exec::kubernetes::runs::agent_log_dir(&f.layout, &run.instance_id);
    let kept = dir.with_extension("kept");
    std::fs::rename(&dir, &kept).unwrap();
    app_ended(&f, &run.instance_id).await;
    let until = Instant::now() + LIMIT;
    let status = loop {
        match backend.run_status(&run).await {
            Ok(RunStatus::Running) => {}
            other => break other,
        }
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(status.unwrap(), RunStatus::Lost);
    std::fs::rename(&kept, &dir).unwrap();
    backend
        .stop_run(&run, Duration::from_secs(1))
        .await
        .unwrap();
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// [6.3-B, C36, H1] A pod whose agent is older than the Hub holds no
/// deadline, and only it: the kind still says it moves deadlines, every
/// other pod's agent is still confirmed and keeps its workload past the
/// grace while the confirmations go on, and only the start of an instance
/// of a space on one node is refused from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_agent_in_one_pod_leaves_the_others_confirmed() {
    use openseat_exec::backend::Backend;
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let old = a_run_that_goes_on(&f, &backend).await;
    let kept = a_run_that_goes_on(&f, &backend).await;
    let grace = Duration::from_secs(3);
    assert_eq!(
        backend
            .move_run_deadline(&kept, boot_now() + grace, grace)
            .await
            .unwrap(),
        DeadlineSet::Armed
    );
    // The first pod's agent answers as one of an earlier release.
    let unknown = serde_json::json!({
        "type": "error", "re": 1, "code": "agent.bad_message",
        "message": "unknown message type `confirm_run`",
    });
    assert!(
        backend
            .agent_answered(&old.instance_id, unknown.as_object().unwrap().clone())
            .await
            .is_err()
    );
    assert!(backend.capabilities().moving_deadline);
    assert!(!backend.arms_new_instances());
    // The old pod is not asked again; the other is, past its grace.
    let began = Instant::now();
    while began.elapsed() < grace * 3 {
        assert!(
            backend
                .move_run_deadline(&old, boot_now() + grace, grace)
                .await
                .is_err()
        );
        assert_eq!(
            backend
                .move_run_deadline(&kept, boot_now() + grace, grace)
                .await
                .unwrap(),
            DeadlineSet::Armed
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(backend.run_status(&kept).await.unwrap(), RunStatus::Running);
    assert_eq!(backend.run_status(&old).await.unwrap(), RunStatus::Running);
    stop_and_remove(&backend, &old).await;
    stop_and_remove(&backend, &kept).await;
    no_pod_left(&f).await;
}

/// [6.3-B, C36, M-a] The Hub's end of a run stopped at its deadline
/// before it started: the agent keeps its mark, stopped, and the
/// launcher exits as a `TERM` would (143). The end is the deadline's, so
/// that the run is tried again; not a failure of exit 143. (The agent's
/// side is `deadline::with_no_launcher_at_the_deadline_the_stop_is_sent_
/// when_one_connects`; here the launcher's exit is the workload's, as no
/// stand-in starts a launcher without its environment.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_stopped_before_it_started_ends_at_its_deadline() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let run = backend
        .start_run(f.harness.run_spec("sleep 2; exit 143"))
        .await
        .unwrap();
    let dir = openseat_exec::kubernetes::runs::agent_log_dir(&f.layout, &run.instance_id);
    let mark = openseat_agent::deadline::Mark {
        wall_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64,
        boot_ms: 1,
        stopped: true,
    };
    std::fs::write(dir.join(openseat_agent::deadline::MARK_NAME), mark.text()).unwrap();
    let status = wait_ended(&backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Deadline,
            exit_code: None
        }
    );
    backend.finish_run(&run, false).await.unwrap();
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}

/// [6.3-B, C36, L-a] An end by a signal more than a second before the
/// mark's time is not the deadline's, also once the exit is stored in the
/// row (the machine stores it when the agent says the workload ended):
/// the time of the end is the pod's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stored_end_before_the_marks_time_is_its_own() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let run = backend
        .start_run(f.harness.run_spec("sleep 1; kill -TERM $$"))
        .await
        .unwrap();
    app_ended(&f, &run.instance_id).await;
    // The exit is stored before the mark is looked at.
    let until = Instant::now() + LIMIT;
    while row_of(&f, &run.instance_id).exit_code.is_none() {
        assert!(Instant::now() < until, "the exit is stored");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let dir = openseat_exec::kubernetes::runs::agent_log_dir(&f.layout, &run.instance_id);
    let mark = openseat_agent::deadline::Mark {
        wall_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            + 10_000,
        boot_ms: 1,
        stopped: true,
    };
    std::fs::write(dir.join(openseat_agent::deadline::MARK_NAME), mark.text()).unwrap();
    let status = wait_ended(&backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(143)
        }
    );
    backend.finish_run(&run, false).await.unwrap();
    backend.remove_run(&run).await.unwrap();
    no_pod_left(&f).await;
}
