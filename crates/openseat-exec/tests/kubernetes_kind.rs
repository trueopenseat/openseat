//! The `kubernetes` kind for services (stage 6, piece 6.1-D1) over the
//! tests' cluster, whose pods are an agent and a launcher as processes of
//! this host: the neutral cases, the answers of §1, the sweep's gate
//! (C35) and the refusal of a directory the Hub did not make (C55). A
//! real cluster is piece 6.1-H's.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, ExitReason, HubSocketPlace, Status};
use openseat_exec::conformance::{lifecycle, wait_ready};
use openseat_exec::error::Error as BackendError;
use openseat_exec::host_pod::Faults;
use openseat_exec::kubernetes::KubernetesBackend;
use openseat_exec::remote::cluster::{
    ExpectedMount, LABEL_BACKEND, LABEL_INSTALLATION, LABEL_INSTANCE, pod_name,
};
use openseat_exec::remote::machine::{SweepGate, reason};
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

/// Every case of `lifecycle::run_all` but `never_connects_through_a_link`
/// (a host pod shares the host's file system; see `host_pod.rs`), and the
/// answer of C39: the kind moves no space.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_kind_passes_the_lifecycle_cases_and_moves_no_space() {
    let f = fixture!();
    let backend = f.kind_with(|_| {});
    let h = &f.harness;
    lifecycle::starts_and_serves(&backend, h).await;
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
    assert!(!caps.moving_deadline && !caps.testing_only);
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
        c.sweep_start.allowed = true;
    });
    let i = started(&f, &b).await;
    let j = started(&f, &b).await;
    // A pod whose row is gone.
    let k = started(&f, &b).await;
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
    assert_eq!(
        b.remote().sweep_gate(),
        SweepGate::Waiting,
        "nothing is judged"
    );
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
    // without a row goes after a second list (the operator allowed it).
    f.cluster.set_faults(Default::default());
    b.housekeeping().await.unwrap();
    assert_eq!(row_of(&f, &j.instance_id).state, RemoteState::Closed);
    assert_eq!(f.cluster.pods().len(), 2, "one list is not enough");
    tokio::time::sleep(Duration::from_millis(40)).await;
    b.housekeeping().await.unwrap();
    assert_eq!(f.cluster.pods().len(), 1, "the pod without a row is gone");
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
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

    // The operator said to stop what is unknown: two complete lists
    // later it is deleted, and the known instance is untouched.
    let b = f.kind_with(|c| {
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(20);
        c.sweep_start.allowed = true;
    });
    for _ in 0..4 {
        b.housekeeping().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(b.remote().sweep_gate(), SweepGate::Open);
    let pods = f.cluster.pods();
    assert_eq!(pods.len(), 1, "{pods:?}");
    assert_eq!(pods[0].name, pod_name(kept.instance_id.as_str()));
    b.stop(&kept, Duration::from_secs(5)).await.unwrap();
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
