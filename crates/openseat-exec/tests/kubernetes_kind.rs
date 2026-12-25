//! The `kubernetes` kind for services (stage 6, piece 6.1-D1) over the
//! tests' cluster, whose pods are an agent and a launcher as processes of
//! this host: the neutral cases, the answers of §1, the sweep's gate
//! (C35) and the refusal of a directory the Hub did not make (C55). A
//! real cluster is piece 6.1-H's.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, ExitReason, HubSocketPlace, Status};
use openseat_exec::conformance::{lifecycle, volumes, wait_ready};
use openseat_exec::error::Error as BackendError;
use openseat_exec::host_pod::Faults;
use openseat_exec::kubernetes::KubernetesBackend;
use openseat_exec::remote::cluster::PodFailure;
use openseat_exec::remote::cluster::{
    ExpectedMount, LABEL_BACKEND, LABEL_INSTALLATION, LABEL_INSTANCE, pod_name,
};
use openseat_exec::remote::machine::{CrashPoint, SweepGate, reason};
use openseat_types::error::ErrorCode;
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::remote::{RemoteInstance, RemoteState};
use std::time::Duration;

#[path = "support/host_pod.rs"]
mod fixture;
use fixture::Fixture;

const READY: Duration = Duration::from_secs(20);

fn row_of(f: &Fixture, id: &InstanceId) -> RemoteInstance {
    f.records
        .rows()
        .into_iter()
        .find(|r| r.id == *id)
        .expect("a row")
}

async fn started(f: &Fixture, b: &KubernetesBackend) -> openseat_exec::backend::InstanceRef {
    let i = b.start(f.harness.spec(&[])).await.expect("start");
    wait_ready(b, &i, READY).await;
    i
}

/// Every case of `lifecycle::run_all`, and the answer of C39: the kind
/// moves no space.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_kind_passes_the_lifecycle_cases_and_moves_no_space() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let h = &f.harness;
    lifecycle::starts_and_serves(&backend, h).await;
    lifecycle::never_connects_through_a_link(&backend, h).await;
    lifecycle::gives_only_the_specs_environment(&backend, h).await;
    lifecycle::writes_output_to_its_log(&backend, h).await;
    lifecycle::stops_within_the_grace_period(&backend, h).await;
    lifecycle::kills_after_the_grace_period(&backend, h).await;
    lifecycle::reports_an_exit_at_start(&backend, h).await;
    lifecycle::keeps_the_whole_log_after_an_exit(&backend, h).await;
    lifecycle::refuses_a_command_that_cannot_run(&backend, h).await;
    lifecycle::lists_instances_with_their_metadata(&backend, h).await;
    lifecycle::fails_for_an_instance_it_does_not_hold(&backend).await;
    assert!(
        !lifecycle::moves_a_space_or_refuses(&backend, SpaceId::new()).await,
        "the kind reports that it moves no space"
    );
    lifecycle::ends_an_instance_at_its_moving_deadline(&backend, h).await;
    assert!(backend.list().await.unwrap().is_empty());
    assert!(f.cluster.pods().is_empty(), "no pod is left behind");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_object_finds_its_pods_again() {
    let f = fixture!();
    lifecycle::adopts_after_restart(|| f.kind_with(|_| {}), &f.harness).await;
}

/// §1, C24 and C39: what the kind answers where it does nothing or
/// refuses, each stated and none left to a default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_move_is_unsupported_and_the_fixed_answers_are_as_the_design_says() {
    let f = fixture!();
    let b = f.kind_with(|_| {});
    let space = SpaceId::new();
    let unsupported = |e: openseat_types::error::Error, what: &str| {
        assert_eq!(
            BackendError::of(&e),
            Some(BackendError::Unsupported),
            "{what}: {e}"
        );
    };
    unsupported(
        b.space_data_empty(space).await.unwrap_err(),
        "space_data_empty",
    );
    unsupported(
        b.hand_over_space(space).await.unwrap_err(),
        "hand_over_space",
    );
    unsupported(b.take_space(space).await.unwrap_err(), "take_space");
    unsupported(
        b.space_data_size(space).await.unwrap_err(),
        "space_data_size",
    );
    unsupported(b.room_for_move(1).await.unwrap_err(), "room_for_move");
    // A refusal that reaches a deployment's log names no path of the
    // volume.
    let data = f.layout.data_dir().display().to_string();
    let said = b.move_refusal(
        "the removal",
        space,
        openseat_types::error::Error::new(
            ErrorCode::BackendRuntimeUnavailable,
            format!("cannot remove {data}/spaces/{space}/data/x: busy"),
        ),
    );
    assert!(!said.message.contains(&data), "{}", said.message);
    assert!(said.message.ends_with(": busy"), "{}", said.message);

    assert!(b.start_record_lasts());
    assert_eq!(b.runtime_refusal(), None);
    b.retry_runtime().await.unwrap();
    assert!(!b.runtime_test());
    assert!(b.unreadable_notes().await.is_empty());
    assert!(b.kind_version().starts_with("kubernetes"));
    // The Hub socket is relayed through the agent, never a directory.
    let id = InstanceId::new();
    assert!(matches!(
        b.hub_socket_dir(space, &id).await.unwrap(),
        HubSocketPlace::Relayed
    ));
    assert_eq!(b.hub_socket_dirs().await.unwrap(), vec![id.clone()]);
    b.remove_hub_socket_dir(&id).await.unwrap();
    assert!(b.hub_socket_dirs().await.unwrap().is_empty());

    let caps = b.establish().await.unwrap();
    assert_eq!(caps, b.capabilities());
    assert_eq!(caps.kind, "kubernetes");
    assert!(caps.moving_deadline && !caps.testing_only);
    assert!(
        caps.note.is_some(),
        "the volume's ownership is said once (C20)"
    );
}

/// C31: the exit and the memory kill are the pod's status, as the cluster
/// says it. The agent's `ended` is a hint to look and nothing more: while
/// the status does not show an end, the instance has not ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_is_the_pods_status_and_never_the_agents_word() {
    let f = fixture!();
    let b = f.kind_with(|_| {});
    f.cluster.set_faults(Faults {
        hide_exits: true,
        ..Default::default()
    });
    // The application exits with 3 after it has served: its agent sees
    // the end and says so; the cluster's status does not show it.
    let mut spec = f.harness.spec(&[]);
    spec.command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "sleep 1; exit 3".to_owned(),
    ];
    let i = b.start(spec).await.expect("start");
    let name = pod_name(i.instance_id.as_str());
    tokio::time::sleep(Duration::from_secs(3)).await;
    let status = b.status(&i).await.unwrap();
    assert!(
        !matches!(status, Status::Exited { .. }),
        "the agent's word is not an exit: {status:?}"
    );
    let listed = b.list().await.unwrap();
    assert!(
        listed
            .iter()
            .all(|l| !matches!(l.status, Status::Exited { .. })),
        "{listed:?}"
    );
    // The cluster says the container was killed for its memory.
    f.cluster.set_terminated(&name, 137, "OOMKilled");
    assert_eq!(
        b.status(&i).await.unwrap(),
        Status::Exited {
            code: Some(137),
            reason: ExitReason::OomKilled,
        }
    );
    // And an exit code is the status's, whatever ended the process.
    f.cluster.set_terminated(&name, 3, "Error");
    assert_eq!(
        b.status(&i).await.unwrap(),
        Status::Exited {
            code: Some(3),
            reason: ExitReason::Exited,
        }
    );
    f.cluster.set_faults(Default::default());
    b.stop(&i, Duration::from_secs(2)).await.unwrap();
    assert!(f.cluster.pods().is_empty());
}

/// C35: "not seen is not gone". A list that is cut, and an API that does
/// not answer, close no row and delete no pod, and `list` answers from
/// each pod's own state, never with an empty answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_incomplete_list_closes_nothing() {
    let f = fixture!();
    let b = f.kind_with(|c| {
        c.no_pod_grace = Duration::ZERO;
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(20);
        c.sweep_start.clean_stop = true;
    });
    let i = started(&f, &b).await;
    let j = started(&f, &b).await;
    let k = started(&f, &b).await;
    // A complete list with a row for every pod: the sweep is on.
    b.housekeeping().await.unwrap();
    assert_eq!(b.remote().sweep_gate(), SweepGate::Open);
    // A pod whose row is gone, which the sweep would delete.
    f.records.forget(&k.instance_id);
    f.cluster.set_faults(Faults {
        incomplete_lists: true,
        ..Default::default()
    });
    for _ in 0..3 {
        b.housekeeping().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(f.cluster.pods().len(), 3, "no pod is deleted");
    assert_eq!(row_of(&f, &i.instance_id).state, RemoteState::Ready);
    // And a Hub that has seen nothing but such lists has judged nothing.
    let fresh = f.kind_with(|c| c.sweep_start.clean_stop = true);
    fresh.housekeeping().await.unwrap();
    assert_eq!(
        fresh.remote().sweep_gate(),
        SweepGate::Waiting,
        "nothing is judged"
    );
    drop(fresh);
    let listed = b.list().await.unwrap();
    assert_eq!(listed.len(), 2, "both rows are answered for: {listed:?}");
    assert!(
        listed.iter().all(|l| l.status == Status::Running),
        "each from its own pod: {listed:?}"
    );
    // The API does not answer at all, and meanwhile a pod is lost with
    // its node: the list is an error, and the row stays open, since
    // nothing said that its pod is gone.
    f.cluster.set_faults(Faults {
        unavailable: true,
        ..Default::default()
    });
    f.cluster.vanish(&pod_name(j.instance_id.as_str()));
    for _ in 0..3 {
        b.housekeeping().await.ok();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(b.list().await.is_err(), "unknown is not an empty answer");
    assert_eq!(row_of(&f, &j.instance_id).state, RemoteState::Ready);
    // Complete lists: the row without a pod is closed, and the pod
    // without a row goes after a second list (the sweep is on).
    f.cluster.set_faults(Default::default());
    b.housekeeping().await.unwrap();
    assert_eq!(row_of(&f, &j.instance_id).state, RemoteState::Closed);
    assert_eq!(f.cluster.pods().len(), 2, "one list is not enough");
    tokio::time::sleep(Duration::from_millis(40)).await;
    b.housekeeping().await.unwrap();
    assert_eq!(f.cluster.pods().len(), 1, "the pod without a row is gone");
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// [6.4-B] A token that ended or was revoked: every call is answered
/// `401` (C83), for longer than any time the machine waits on a pod. An
/// API that answers so is one that cannot be used now: a running
/// instance is never taken for lost, ended or stopped, its row stays
/// open, its pod is not deleted, and it serves throughout. With a token
/// accepted again, nothing was done to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_run_of_unauthorized_answers_marks_no_running_instance_lost_or_stopped() {
    let f = fixture!();
    let b = f.kind_with(|c| {
        c.no_pod_grace = Duration::ZERO;
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(20);
        c.sweep_start.clean_stop = true;
    });
    let i = started(&f, &b).await;
    b.housekeeping().await.unwrap();
    assert_eq!(b.remote().sweep_gate(), SweepGate::Open);
    f.cluster.set_faults(Faults {
        unauthorized: true,
        ..Default::default()
    });
    let until = std::time::Instant::now() + Duration::from_secs(4);
    let mut rounds = 0;
    while std::time::Instant::now() < until {
        b.housekeeping().await.ok();
        let status = b.status(&i).await;
        assert!(
            !matches!(status, Ok(Status::Exited { .. })),
            "round {rounds}: {status:?}"
        );
        let row = row_of(&f, &i.instance_id);
        assert_eq!(row.state, RemoteState::Ready, "round {rounds}: {row:?}");
        assert_eq!(
            f.cluster.pods().len(),
            1,
            "round {rounds}: no pod is deleted"
        );
        rounds += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(rounds > 20, "{rounds}");
    f.cluster.set_faults(Default::default());
    b.housekeeping().await.unwrap();
    wait_ready(&b, &i, READY).await;
    assert_eq!(b.status(&i).await.unwrap(), Status::Running);
    assert_eq!(row_of(&f, &i.instance_id).state, RemoteState::Ready);
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
    assert!(f.cluster.pods().is_empty());
}

/// C35, the gate: a Hub that starts on a database that lacks rows (a
/// restore, a move, a copied file) finds running pods it has no row for.
/// They are somebody's instances and are not deleted, whether or not the
/// last stop was a clean one: the sweep stays shut, and names them, until
/// the operator says what they are.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_start_on_a_database_that_lacks_rows_running_pods_are_not_deleted() {
    let f = fixture!();
    let first = f.kind_with(|_| {});
    let kept = started(&f, &first).await;
    let lost = started(&f, &first).await;
    let lost_pod = pod_name(lost.instance_id.as_str());
    let lost_uid = row_of(&f, &lost.instance_id).pod_uid.expect("a pod");
    drop(first);
    // The database is an older one: it never heard of the second.
    f.records.forget(&lost.instance_id);

    for clean_stop in [false, true] {
        let b = f.kind_with(|c| {
            c.orphan_age = Duration::ZERO;
            c.orphan_gap = Duration::from_millis(20);
            c.sweep_start.clean_stop = clean_stop;
        });
        assert!(b.remote().config().sweep_orphans, "the kind sweeps");
        assert_eq!(b.remote().sweep_gate(), SweepGate::Waiting);
        for _ in 0..4 {
            b.housekeeping().await.unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(
            f.cluster.pods().len(),
            2,
            "clean stop {clean_stop}: the pod without a row runs on"
        );
        match b.remote().sweep_gate() {
            SweepGate::Shut { why, unknown } => {
                // After a clean stop the pod is the reason, and is named.
                if clean_stop {
                    assert_eq!(unknown.len(), 1, "{why}");
                    assert_eq!(unknown[0].name, lost_pod);
                    assert_eq!(unknown[0].uid, lost_uid);
                }
                assert!(!why.is_empty());
            }
            other => panic!("clean stop {clean_stop}: the gate is {other:?}"),
        }
        // The instance the database knows is found again and served.
        wait_ready(&b, &kept, READY).await;
    }

    // The operator said to leave it: the gate opens, and that pod is
    // never the sweep's.
    let b = f.kind_with(|c| {
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(20);
        c.sweep_start.allowed = true;
        c.sweep_start.left = vec![lost_uid.clone()];
    });
    for _ in 0..4 {
        b.housekeeping().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(b.remote().sweep_gate(), SweepGate::Open);
    assert_eq!(f.cluster.pods().len(), 2, "a pod that was left is left");
    drop(b);

    // M1, a restored database: the operator's word says that the
    // database is the right one, in the place of a clean stop's record,
    // and says nothing of the pods. A database that carries the word and
    // lacks a row (a backup taken after the operator's command, restored
    // later) still meets a pod it does not know, and deletes nothing.
    let b = f.kind_with(|c| {
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(20);
        c.sweep_start.allowed = true;
    });
    for _ in 0..4 {
        b.housekeeping().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    match b.remote().sweep_gate() {
        SweepGate::Shut { why, unknown } => {
            assert!(why.contains("no row"), "{why}");
            assert_eq!(unknown.len(), 1);
            assert_eq!(unknown[0].name, lost_pod);
            assert_eq!(unknown[0].uid, lost_uid);
            assert!(unknown[0].created_ms > 0);
            assert_eq!(
                unknown[0].labels.get(LABEL_INSTANCE).map(String::as_str),
                Some(lost.instance_id.as_str())
            );
        }
        other => panic!("the operator's word alone opened the gate: {other:?}"),
    }
    assert_eq!(f.cluster.pods().len(), 2, "the unknown pod runs on");
    drop(b);

    // The operator's command stopped what was unknown (`--stop-unknown`
    // deletes the pods itself): with its word, and no pod without a row,
    // the gate opens although no clean stop is recorded. The command
    // returns while the pods it stopped still end, so a Hub started right
    // after it lists them: a pod the cluster is deleting is not judged.
    f.cluster.ending(&lost_pod);
    {
        let b = f.kind_with(|c| {
            c.orphan_age = Duration::ZERO;
            c.orphan_gap = Duration::from_millis(20);
            c.sweep_start.allowed = true;
        });
        for _ in 0..2 {
            b.housekeeping().await.unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(b.remote().sweep_gate(), SweepGate::Open);
    }
    f.cluster.vanish(&lost_pod);
    let b = f.kind_with(|c| {
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(20);
        c.sweep_start.allowed = true;
    });
    for _ in 0..2 {
        b.housekeeping().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(b.remote().sweep_gate(), SweepGate::Open);
    let pods = f.cluster.pods();
    assert_eq!(pods.len(), 1, "{pods:?}");
    assert_eq!(pods[0].name, pod_name(kept.instance_id.as_str()));
    b.stop(&kept, Duration::from_secs(5)).await.unwrap();
}

/// [6.1-H] A database new to the backend (no mark ever, no row) has no
/// clean stop to record: the first Hub on it opened the sweep only after
/// it had been stopped once. Its gate opens when the first complete list
/// holds no pod of the installation, and any such pod keeps it shut, as
/// without a mark; a database that is not new stays shut without one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_database_opens_the_sweep_only_while_no_pod_of_the_installation_runs() {
    let f = fixture!();
    let b = f.kind_with(|c| c.sweep_start.fresh = true);
    b.housekeeping().await.unwrap();
    assert_eq!(b.remote().sweep_gate(), SweepGate::Open);
    // A pod this Hub made since its start has its row: still open.
    let mine = started(&f, &b).await;
    b.housekeeping().await.unwrap();
    assert_eq!(b.remote().sweep_gate(), SweepGate::Open);
    b.stop(&mine, Duration::from_secs(5)).await.unwrap();
    drop(b);
    // Not new, no mark: shut, as before.
    let b = f.kind_with(|_| {});
    b.housekeeping().await.unwrap();
    assert!(
        matches!(b.remote().sweep_gate(), SweepGate::Shut { .. }),
        "{:?}",
        b.remote().sweep_gate()
    );
    drop(b);
    // A pod of the installation that the new database does not know.
    let first = f.kind_with(|_| {});
    let lost = started(&f, &first).await;
    drop(first);
    f.records.forget(&lost.instance_id);
    let b = f.kind_with(|c| {
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(20);
        c.sweep_start.fresh = true;
    });
    for _ in 0..3 {
        b.housekeeping().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    match b.remote().sweep_gate() {
        SweepGate::Shut { why, unknown } => {
            assert!(why.contains("new to this backend"), "{why}");
            assert_eq!(unknown.len(), 1, "{unknown:?}");
            assert_eq!(unknown[0].name, pod_name(lost.instance_id.as_str()));
        }
        other => panic!("the gate is {other:?}"),
    }
    assert_eq!(f.cluster.pods().len(), 1, "the pod runs on");
}

/// After a clean stop, with every pod's row there, the first complete
/// list opens the gate by itself, and a pod made later with the Hub's
/// labels and no row is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clean_stop_and_a_row_for_every_pod_open_the_sweep() {
    let f = fixture!();
    let b = f.kind_with(|c| {
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(20);
        c.sweep_start.clean_stop = true;
    });
    let i = started(&f, &b).await;
    b.housekeeping().await.unwrap();
    assert_eq!(b.remote().sweep_gate(), SweepGate::Open);
    // A pod nobody recorded: one left by a create whose row was lost.
    let spec = f.harness.spec(&[]);
    let mut plan = b.pod_plan(&spec).await.unwrap();
    plan.name = pod_name(spec.instance_id.as_str());
    plan.labels = [
        (LABEL_INSTALLATION, fixture::INSTALLATION),
        (LABEL_BACKEND, fixture::BACKEND),
        (LABEL_INSTANCE, spec.instance_id.as_str()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    plan.nonce = "0".repeat(32);
    plan.installation = fixture::INSTALLATION.to_owned();
    plan.authorities = f.authorities.get().pems();
    f.cluster.stray(&plan).await.unwrap();
    assert_eq!(f.cluster.pods().len(), 2);
    for _ in 0..3 {
        b.housekeeping().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(f.cluster.pods().len(), 1, "the stray pod is deleted");
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// C55: a pod whose agent reports a mounted directory that belongs to
/// root, where the Hub made it as its own, is deleted before anything
/// secret is sent, and the start is refused as `backend.volume_mismatch`
/// without counting as a crash of the application.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_with_a_mounted_directory_owned_by_root_is_deleted_before_any_secret() {
    let f = fixture!();
    let b = f.kind_with(|_| {});
    let mut spec = f.harness.spec(&[]);
    spec.env
        .insert("SECRET_TOKEN".to_owned(), "do-not-send".to_owned());
    // The application would leave a mark the moment it is run, and it is
    // run only when its environment was handed over.
    let mark = f.layout.data_dir().join("the-application-ran");
    spec.command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        format!("echo \"$SECRET_TOKEN\" > '{}'; sleep 30", mark.display()),
    ];
    let id = spec.instance_id.clone();
    let mut plan = b.pod_plan(&spec).await.unwrap();
    // The root of the pod's file system belongs to root. The Hub's plan
    // says it made that directory itself, as another user.
    plan.expected.mounts = Some(vec![ExpectedMount {
        path: "/".to_owned(),
        owner_uid: 100_123,
        owner_gid: 100_123,
        mode: 0o2770,
    }]);
    let error = b.start_planned(spec, plan).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendVolumeMismatch, "{error}");
    assert!(
        openseat_exec::error::refused_before_start(&error),
        "nothing is left started, and it is no crash: {error}"
    );
    let row = row_of(&f, &id);
    assert_eq!(row.state, RemoteState::Closed);
    assert_eq!(row.reason.as_deref(), Some(reason::VOLUME_MISMATCH));
    assert!(f.cluster.pods().is_empty(), "the pod is deleted");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !mark.exists(),
        "the environment was never sent, so the application never ran"
    );
}

/// Whether a failed start is answered as no crash of the application:
/// as not made at all, or as one that may have left a pod to stop.
fn no_crash(error: &openseat_types::error::Error) -> bool {
    openseat_exec::error::refused_before_start(error)
        || openseat_exec::error::start_failed_without_crash(error)
}

/// M2, §6 "Reasons a pod does not start": what the cluster, a node or the
/// Hub does to a start is no crash of the application, whether or not the
/// row is closed yet. An API that cannot be reached at the create call
/// leaves the row `creating` (nothing is known of the pod): the start is
/// answered as no crash that may have left a pod, and a stop ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_api_that_cannot_be_reached_at_create_is_no_crash_and_is_stopped() {
    let f = fixture!();
    let b = f.kind_with(|_| {});
    f.cluster.set_faults(Faults {
        unavailable: true,
        ..Default::default()
    });
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    let error = b.start(spec).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendRuntimeUnavailable, "{error}");
    assert!(!reason::counts_as_crash(reason::RUNTIME_UNAVAILABLE));
    assert!(
        openseat_exec::error::start_failed_without_crash(&error),
        "no crash, and a pod may be there: {error}"
    );
    assert!(
        !openseat_exec::error::refused_before_start(&error),
        "the row is open, so the instance must still be stopped: {error}"
    );
    assert_eq!(row_of(&f, &id).state, RemoteState::Creating);
    // L8: a row whose pod is not made yet is starting, not lost, for as
    // long as finding pods again would not close it.
    f.cluster.set_faults(Default::default());
    let listed = b.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].status, Status::Starting, "{listed:?}");
    let iref = openseat_exec::backend::InstanceRef::new(id.clone());
    b.stop(&iref, Duration::ZERO).await.unwrap();
    assert_eq!(row_of(&f, &id).state, RemoteState::Closed);
    assert!(f.cluster.pods().is_empty());
}

/// M2: a pod the cluster cannot place in the start's time, and a pod a
/// node refuses for its AppArmor profile, close the row with the reason
/// and are answered as not made; where the pod could not be deleted the
/// row stays open and the answer says a pod may be left. Neither is a
/// crash.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_time_out_and_an_apparmor_refusal_are_no_crash() {
    let f = fixture!();
    let b = f.kind_with(|c| c.startup_timeout = Duration::from_millis(300));
    // The time-out.
    f.cluster.set_faults(Faults {
        unschedulable: Some("0/3 nodes are available".to_owned()),
        ..Default::default()
    });
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    let error = b.start(spec).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendNoCapacity, "{error}");
    assert!(
        openseat_exec::error::refused_before_start(&error),
        "{error}"
    );
    assert_eq!(row_of(&f, &id).state, RemoteState::Closed);
    assert_eq!(row_of(&f, &id).reason.as_deref(), Some(reason::NO_CAPACITY));
    // The same, and the pod cannot be deleted: the row is not closed.
    f.cluster.set_faults(Faults {
        unschedulable: Some("0/3 nodes are available".to_owned()),
        fail_delete: true,
        ..Default::default()
    });
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    let error = b.start(spec).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendNoCapacity, "{error}");
    assert!(
        openseat_exec::error::start_failed_without_crash(&error),
        "{error}"
    );
    assert_eq!(row_of(&f, &id).state, RemoteState::Stopping);
    f.cluster.set_faults(Default::default());
    b.stop(
        &openseat_exec::backend::InstanceRef::new(id.clone()),
        Duration::ZERO,
    )
    .await
    .unwrap();
    assert_eq!(row_of(&f, &id).state, RemoteState::Closed);
    // The AppArmor profile is not loaded on the node.
    f.cluster.set_faults(Faults {
        fail_pods: Some(PodFailure::Runtime(
            "node n1: the AppArmor profile openseat-content-1 is not loaded".to_owned(),
        )),
        ..Default::default()
    });
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    let error = b.start(spec).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendRuntimeUnavailable, "{error}");
    assert!(error.message.contains("AppArmor"), "{error}");
    assert!(no_crash(&error), "{error}");
    assert_eq!(
        row_of(&f, &id).reason.as_deref(),
        Some(reason::RUNTIME_UNAVAILABLE)
    );
    f.cluster.set_faults(Default::default());
    assert!(f.cluster.pods().is_empty(), "no pod is left behind");
    // The application's own end at its start stays its crash.
    let mut spec = f.harness.spec(&[]);
    spec.command = vec!["/nonexistent/program".to_owned()];
    let error = b.start(spec).await.unwrap_err();
    assert!(!no_crash(&error), "{error}");
}

/// L8: `list` answers for every row or fails. A row that cannot be read
/// is not left out, which would say its instance is not there; and a row
/// written before its pod (§6 step 1) is starting within the time that
/// finding pods again gives it, and lost after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_fails_on_a_row_it_cannot_read_and_a_row_before_its_pod_is_starting() {
    let f = fixture!();
    let b = f.kind_with(|_| {});
    let i = started(&f, &b).await;
    f.records.fail_reads(true);
    let error = b.list().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageDatabaseUnavailable, "{error}");
    f.records.fail_reads(false);
    assert_eq!(b.list().await.unwrap().len(), 1);
    b.stop(&i, Duration::from_secs(5)).await.unwrap();

    // The Hub stops between the mark of the asking and the create call.
    b.remote().crash_at(Some(CrashPoint::AfterAsked));
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    b.start(spec).await.unwrap_err();
    b.remote().crash_at(None);
    let row = row_of(&f, &id);
    assert_eq!(row.state, RemoteState::Creating);
    assert_eq!(row.pod_uid, None);
    assert!(f.cluster.pods().is_empty());
    let iref = openseat_exec::backend::InstanceRef::new(id.clone());
    assert_eq!(b.status(&iref).await.unwrap(), Status::Starting);
    let listed = b.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].status, Status::Starting, "{listed:?}");
    // Past the time a row may be without a pod, it is lost.
    let late = f.kind_with(|c| c.no_pod_grace = Duration::ZERO);
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(
        late.status(&iref).await.unwrap(),
        Status::Exited {
            code: None,
            reason: ExitReason::Lost
        }
    );
    late.stop(&iref, Duration::ZERO).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_kubernetes_kind_refuses_a_spec_with_volumes() {
    let f = fixture!();
    volumes::a_kind_without_volumes_refuses_the_spec(&f.kind_with(|_| {}), &f.harness).await;
    assert!(f.cluster.pods().is_empty(), "no pod was asked for");
    assert!(f.records.rows().is_empty(), "nor recorded");
}
