//! Probe pods and what the protections do to a start (stage 6, piece
//! 6.1-D2; C28, C46, C49), over the tests' cluster, whose pods are an
//! agent and a launcher as processes of this host. The launcher is the
//! real one, so its answers are its own; what a cluster's kernel and its
//! rules answer is `tests/cluster/kubernetes/protections-tests.sh`'s.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, BoxFuture};
use openseat_exec::host_pod::Faults;
use openseat_exec::kubernetes::KubernetesBackend;
use openseat_exec::kubernetes::probes::{
    MARKER, Opened, PodProbes, PodRunner, ProbeFault, ProbePod, ProbeRun, Shape, Work, is_check_pod,
};
use openseat_exec::kubernetes::protect::{DryRun, Examiner, Facts};
use openseat_exec::kubernetes::uids::UidClaims;
use openseat_exec::remote::authority::HubCredentials;
use openseat_exec::remote::machine::reason;
use openseat_exec::remote::records::{MemRecords, OnlyMember, RemoteRecords};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::ProbeOutcome;
use openseat_types::id::InstanceId;
use openseat_types::remote::{MemberPod, RemoteChange, RemoteInstance};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

#[path = "support/host_pod.rs"]
mod fixture;
use fixture::Fixture;
#[path = "support/kube.rs"]
mod kube;
#[path = "support/kube_api.rs"]
mod kube_api;
#[path = "support/stand_in.rs"]
mod stand_in;

fn runner(f: &Fixture) -> PodRunner {
    let owner = f.config().owner_name;
    runner_of(f, &owner)
}

/// A runner of the Hub named `owner`: each call of the fixture's
/// configuration is another Hub.
fn runner_of(f: &Fixture, owner: &str) -> PodRunner {
    let cfg = f.config();
    let creds = HubCredentials::new(
        f.authorities.clone(),
        &cfg.member_id,
        fixture::INSTALLATION,
        f.life,
    );
    let mut runner = PodRunner::new(
        f.cluster.clone(),
        creds,
        f.layout.clone(),
        fixture::BACKEND,
        fixture::INSTALLATION,
        owner,
        Shape::Host {
            launcher: f.cluster.shim().to_path_buf(),
        },
    );
    runner.startup = Duration::from_secs(20);
    runner.poll = Duration::from_millis(20);
    runner
}

fn text(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

/// A probe pod is a pod with the label `check`; its workload is the
/// launcher's probes, whose answers the Hub reads from the pod's log; it
/// is deleted when it is done, with the directories made for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_probe_pod_answers_each_probe_and_is_deleted() {
    let f = fixture!();
    let runner = runner(&f);
    let mut pod = ProbePod::new("instances-a", 170_000, Work::Probes(Vec::new()));
    pod.own_dir = true;
    let place = runner.place(&pod.id);
    let marker = place.join(MARKER).to_string_lossy().into_owned();
    pod.work = Work::Probes(vec![
        vec!["ids".to_owned(), place.to_string_lossy().into_owned()],
        text(&["procs"]),
        vec![
            "open".to_owned(),
            marker.clone(),
            "/nonexistent/marker".to_owned(),
        ],
        text(&["signal"]),
    ]);
    let opened = runner.open(&pod).await.expect("the pod opens");
    assert!(opened.address.is_some());
    assert!(opened.report.get("uid").is_some(), "{}", opened.report);
    let pods = f.cluster.pods();
    assert_eq!(pods.len(), 1);
    assert!(is_check_pod(&pods[0]), "{:?}", pods[0].labels);
    assert!(place.join(MARKER).is_file());
    // Its workload has not started: the launcher waits for the (empty)
    // environment.
    let run = runner.finish(&pod, opened).await;
    assert!(run.fault.is_none(), "{:?}", run.fault);
    assert_eq!(run.answers.len(), 4, "{:?}", run.answers);
    let own = u64::from(rustix::process::getuid().as_raw());
    assert_eq!(run.answer("ids", 0).unwrap()["uid"], json!(own));
    assert!(run.answer("procs", 0).unwrap()["count"].as_u64().unwrap() >= 1);
    let open = run.answer("open", 0).unwrap()["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(open[0]["target"], json!(marker));
    assert_eq!(open[0]["ok"], json!(true), "its own marker is read");
    assert_eq!(open[1]["ok"], json!(false));
    // C49 (6): a workload signals its own child.
    let signal = run.answer("signal", 0).unwrap();
    assert_eq!(signal["term"]["ok"], json!(true), "{signal}");
    assert_eq!(signal["ended_by"], json!(15), "{signal}");
    assert_eq!(run.ended, Some((Some(0), None)));
    assert!(run.gone);
    assert!(f.cluster.pods().is_empty(), "the pod is deleted");
    assert!(!place.exists(), "and its directory removed");
    assert!(runner.pod_uids().await.unwrap().is_empty());
    // No row was written for it.
    assert!(f.records.rows().is_empty());
}

/// C49 (6): the launcher ends a workload that does not act on `TERM`,
/// and the agent's answer to the stop says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workload_that_ignores_term_is_ended_by_the_launcher() {
    let f = fixture!();
    let runner = runner(&f);
    let mut pod = ProbePod::new(
        "instances-b",
        170_001,
        Work::Probes(vec![text(&["stay", "30"])]),
    );
    pod.stop = true;
    let opened = runner.open(&pod).await.expect("the pod opens");
    let began = std::time::Instant::now();
    let run = runner.finish(&pod, opened).await;
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "not the 30 s of the workload"
    );
    assert_eq!(run.answer("stay", 0).unwrap()["term_blocked"], json!(true));
    let stop = run.stop.expect("the stop was answered");
    assert_eq!(stop["ended"], json!(true), "{stop}");
    assert_eq!(stop["kill_sent"], json!(true), "{stop}");
    assert_eq!(stop["refused"], json!([]), "{stop}");
    assert!(run.signal_refused.is_empty());
    assert!(f.cluster.pods().is_empty());
}

/// What a cluster showed: a container that goes over its memory is ended
/// as a whole, its launcher too, so no word of the end comes from the
/// agent. The pod's status shows the end, and the probe is not waited for
/// until its time limit (which made an establishment take two minutes).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_container_the_cluster_ended_is_not_waited_for_to_the_time_limit() {
    let f = fixture!();
    let runner = runner(&f);
    let mut pod = ProbePod::new(
        "instances-a",
        170_002,
        Work::Probes(vec![text(&["stay", "60"])]),
    );
    pod.time_limit = Duration::from_secs(60);
    let opened = runner.open(&pod).await.expect("the pod opens");
    let name = f.cluster.pods()[0].name.clone();
    let cluster = f.cluster.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        cluster.set_terminated(&name, 137, "OOMKilled");
    });
    let began = std::time::Instant::now();
    let run = runner.finish(&pod, opened).await;
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "waited {:?}, as long as the time limit",
        began.elapsed()
    );
    assert!(run.fault.is_none(), "{:?}", run.fault);
    assert_eq!(run.ended, None, "the launcher said nothing");
    assert_eq!(
        run.terminated.as_ref().map(|t| t.reason.as_str()),
        Some("OOMKilled")
    );
    assert!(f.cluster.pods().is_empty());
}

/// [6.1-H] The flake of the memory probe ("the probe gave no answer" at
/// three establishments of fifteen, on a busy node): a container the
/// cluster ended for its memory ends with its launcher, so no word of
/// the end comes, and the kubelet may write that end into the pod's
/// status only after the wait for the workload gave up. The status is
/// then still waited for, as it is after a launcher's word, and the end
/// it shows is kept: before, the first look after the wait was taken as
/// the last whenever the launcher had said nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_end_the_kubelet_writes_after_the_wait_is_still_seen() {
    let f = fixture!();
    let runner = runner(&f);
    let mut pod = ProbePod::new(
        "instances-a",
        170_004,
        // The second probe never answers: the first stays.
        Work::Probes(vec![text(&["stay", "60"]), text(&["procs"])]),
    );
    pod.time_limit = Duration::from_secs(2);
    let opened = runner.open(&pod).await.expect("the pod opens");
    let name = f.cluster.pods()[0].name.clone();
    let cluster = f.cluster.clone();
    tokio::spawn(async move {
        // Past the workload's time limit (2 s) and the three seconds
        // its output is waited for after it.
        tokio::time::sleep(Duration::from_secs(8)).await;
        cluster.set_terminated(&name, 137, "OOMKilled");
    });
    let began = std::time::Instant::now();
    let run = runner.finish(&pod, opened).await;
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(run.ended, None, "the launcher said nothing");
    assert_eq!(run.answers.len(), 1, "cut short: {:?}", run.answers);
    assert_eq!(
        run.terminated.as_ref().map(|t| t.reason.as_str()),
        Some("OOMKilled"),
        "the end the kubelet wrote late is kept"
    );
}

/// [Proof, C28] A probe pod that the cluster changed gives no answer:
/// it is deleted before its workload is started, whether the change
/// shows at admission or only afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mutated_probe_pod_is_deleted_and_gives_no_answer() {
    let f = fixture!();
    let runner = runner(&f);
    for faults in [
        Faults {
            mutate_shape: true,
            ..Default::default()
        },
        Faults {
            add_container_after_admission: true,
            ..Default::default()
        },
    ] {
        f.cluster.set_faults(faults);
        let mut pod = ProbePod::new("builds-a", 170_002, Work::Probes(vec![text(&["procs"])]));
        pod.own_dir = true;
        let fault = runner.open(&pod).await.unwrap_err();
        assert_eq!(fault.reason, reason::POD_MUTATED, "{fault}");
        assert!(f.cluster.pods().is_empty(), "the pod is deleted");
        assert!(!runner.place(&pod.id).exists());
    }
    f.cluster.set_faults(Faults::default());
    // A cluster that refuses the pod, and one that cannot be reached.
    f.cluster.set_faults(Faults {
        refuse_creates: Some("denied by a policy".to_owned()),
        ..Default::default()
    });
    let pod = ProbePod::new("runs-a", 170_003, Work::Probes(vec![text(&["procs"])]));
    let fault = runner.open(&pod).await.unwrap_err();
    assert_eq!(fault.reason, reason::FORBIDDEN, "{fault}");
    // The API refused the pod: it made none, so its directory goes at
    // once, also when a look at the pod would not be answered (as a
    // stand-in that answers a bare 404 is not).
    f.cluster.set_faults(Faults {
        refuse_creates: Some("denied by a policy".to_owned()),
        fail_get: true,
        ..Default::default()
    });
    let mut pod = ProbePod::new("runs-b", 170_004, Work::Probes(vec![text(&["procs"])]));
    pod.own_dir = true;
    let fault = runner.open(&pod).await.unwrap_err();
    assert_eq!(fault.reason, reason::FORBIDDEN, "{fault}");
    assert!(
        !runner.place(&pod.id).exists(),
        "the directory of a pod the API refused is left for later"
    );
    f.cluster.set_faults(Faults::default());
}

/// A check pod is no orphan of the sweep of pods without a row, which
/// leaves it alone; the probes' own sweep deletes one that is past its
/// time, and one that is being probed with is never past it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_check_pod_is_left_by_the_orphan_sweep_and_deleted_past_its_time() {
    let f = fixture!();
    let b = f.kind_with(|c| {
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(20);
        c.sweep_start.clean_stop = true;
    });
    let first = runner(&f);
    let mut pod = ProbePod::new("instances-a", 170_000, Work::Probes(vec![text(&["procs"])]));
    pod.own_dir = true;
    let opened = first.open(&pod).await.expect("the pod opens");
    for _ in 0..3 {
        b.housekeeping().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(
        b.remote().sweep_gate(),
        openseat_exec::remote::machine::SweepGate::Open,
        "a check pod does not shut the gate"
    );
    assert_eq!(f.cluster.pods().len(), 1, "the check pod is left");
    // Its own runner: it is being probed with.
    let mut hurried = first;
    hurried.life = Duration::ZERO;
    assert_eq!(hurried.sweep().await.unwrap(), 0);
    assert_eq!(f.cluster.pods().len(), 1);
    // A Hub that started anew knows nothing of it: young, it is left;
    // past its time, it is deleted with its directory.
    let mut later = runner(&f);
    assert_eq!(later.sweep().await.unwrap(), 0);
    assert!(later.pod_uids().await.unwrap().len() == 1);
    later.life = Duration::ZERO;
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(later.sweep().await.unwrap(), 1);
    assert!(f.cluster.pods().is_empty());
    assert!(!later.place(&pod.id).exists());
    drop(opened);
}

/// What the first cluster showed: a Hub whose start was interrupted left
/// its probe pods, and the next start made its own beside them. At its
/// first establishment a Hub deletes the check pods that carry its own
/// name and that it is not probing with, young as they are; another
/// Hub's young pod, and one of its own that it is using, are left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_deletes_the_check_pods_an_interrupted_start_of_the_same_hub_left() {
    let f = fixture!();
    let before = runner_of(&f, "hub-0");
    let mut pod = ProbePod::new("instances-a", 170_000, Work::Probes(vec![text(&["procs"])]));
    pod.own_dir = true;
    let left = before.open(&pod).await.expect("the pod opens");
    // The same process: it is probing with the pod.
    assert_eq!(before.sweep_own().await.unwrap(), 0);
    assert_eq!(f.cluster.pods().len(), 1);
    // The process after it, of another Hub: not its pod, and young.
    let other = runner_of(&f, "hub-1");
    assert_eq!(other.sweep_own().await.unwrap(), 0);
    assert_eq!(f.cluster.pods().len(), 1);
    // The process after it, of the same Hub: the housekeeping's sweep
    // leaves a young pod, the start's deletes it with its directory.
    let after = runner_of(&f, "hub-0");
    assert_eq!(after.sweep().await.unwrap(), 0);
    assert_eq!(f.cluster.pods().len(), 1);
    assert_eq!(after.sweep_own().await.unwrap(), 1);
    assert!(f.cluster.pods().is_empty());
    assert!(!after.place(&pod.id).exists());
    drop(left);
}

/// L2 (review of 6.1-H): two runs of `openseat-hub check` at once. Each
/// has an owner name of its own, so the start of the one does not delete
/// the probe pods the other is probing with, young as they are; a run
/// that died leaves pods that go by their age.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_runs_of_check_at_once_leave_each_other_s_pods_alone() {
    use openseat_exec::kubernetes::probes::{CHECK_OWNER_PREFIX, check_run_owner};
    let f = fixture!();
    let (one, two) = (check_run_owner(), check_run_owner());
    assert_ne!(one, two);
    for owner in [&one, &two] {
        // A label's value: at most 63 letters, digits and `-`.
        assert!(
            owner.starts_with(CHECK_OWNER_PREFIX) && owner.len() <= 63,
            "{owner}"
        );
        assert!(
            owner
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        );
    }
    let first = runner_of(&f, &one);
    let second = runner_of(&f, &two);
    let pod_of = |name: &str| {
        let mut pod = ProbePod::new(name, 170_000, Work::Probes(vec![text(&["procs"])]));
        pod.own_dir = true;
        pod
    };
    let (a, b) = (pod_of("instances-a"), pod_of("instances-b"));
    let (opened_a, opened_b) = tokio::join!(first.open(&a), second.open(&b));
    let (opened_a, opened_b) = (opened_a.expect("a opens"), opened_b.expect("b opens"));
    // Both starts sweep what they take for their own leftovers, at once.
    let (swept_one, swept_two) = tokio::join!(first.sweep_own(), second.sweep_own());
    assert_eq!((swept_one.unwrap(), swept_two.unwrap()), (0, 0));
    assert_eq!(f.cluster.pods().len(), 2, "each run's pod is left");
    assert!(first.place(&a.id).exists() && second.place(&b.id).exists());
    // The second run dies; a third run leaves its young pod, and deletes
    // it once it is past its time, as any other's.
    drop(opened_b);
    drop(second);
    let mut third = runner_of(&f, &check_run_owner());
    assert_eq!(third.sweep_own().await.unwrap(), 0);
    assert_eq!(f.cluster.pods().len(), 2);
    third.life = Duration::ZERO;
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(third.sweep().await.unwrap(), 2);
    drop(opened_a);
}

/// The answers of an examiner whose cluster is not there: what the kind
/// does with them is what is tried here.
#[derive(Default)]
struct Told {
    /// The workload of `instances-a` cannot signal its child.
    signals_refused: AtomicBool,
    /// The application sees the agent's processes.
    agent_visible: AtomicBool,
    opened: AtomicUsize,
    /// How often the check pods past their time were looked for.
    swept: AtomicUsize,
}

impl Told {
    fn answer(&self, pod: &ProbePod, probe: &[String]) -> Value {
        let no = |t: &str| json!({"target": t, "ok": false, "errno_name": "EACCES"});
        let own = self
            .place(&pod.id)
            .join(MARKER)
            .to_string_lossy()
            .into_owned();
        let mut answer = match probe[0].as_str() {
            "ids" => json!({"uid": pod.uid}),
            "procs" if self.agent_visible.load(Ordering::Relaxed) => json!({"count": 2,
                "processes": [{"pid": 1, "name": "openseat-launcher"}, {"pid": 9, "name": "openseat-agent"}]}),
            "procs" => json!({"count": 1, "processes": [{"pid": 1, "name": "openseat-launcher"}]}),
            "userns" => json!({"results": [no("unshare(CLONE_NEWUSER)")]}),
            "open" | "write" => json!({"results": probe[1..].iter().map(|t| {
                if *t == own { json!({"target": t, "ok": true}) } else { no(t) }
            }).collect::<Vec<_>>()}),
            "speak" => json!({"results": probe[1..].iter().map(|t| {
                json!({"target": t, "ok": false, "errno_name": "ETIMEDOUT"})
            }).collect::<Vec<_>>()}),
            "cpu" => json!({"cpu_max": "50000 100000"}),
            "stay" => json!({"term_blocked": true}),
            "signal" if self.signals_refused.load(Ordering::Relaxed) => {
                json!({"term": {"ok": false, "errno_name": "EACCES"}})
            }
            "signal" => json!({"term": {"ok": true}, "ended_by": 15}),
            "net" => json!({"results": probe[1..].iter().map(|t| {
                let reached = pod.network_open && t.ends_with(":53");
                json!({"target": t, "ok": reached, "errno_name": "ETIMEDOUT"})
            }).collect::<Vec<_>>()}),
            "fork" => json!({"asked": 256, "started": 256}),
            "memory" => json!({"asked_mib": 512, "reached_mib": 250,
                "oom_kill_before": 0, "oom_kill_after": 1}),
            _ => json!({}),
        };
        answer["probe"] = json!(probe[0]);
        answer
    }
}

impl PodProbes for Told {
    fn place(&self, id: &InstanceId) -> PathBuf {
        PathBuf::from(format!("/volume/envs/check-{id}"))
    }
    fn root_marker(&self) -> PathBuf {
        PathBuf::from("/volume/.openseat-check")
    }
    fn open<'a>(
        &'a self,
        pod: &'a ProbePod,
    ) -> BoxFuture<'a, std::result::Result<Opened, ProbeFault>> {
        Box::pin(async move {
            let n = self.opened.fetch_add(1, Ordering::Relaxed) as u16;
            let address: SocketAddr = format!("127.0.0.1:{}", 7001 + n).parse().unwrap();
            let report = json!({"apparmor": "openseat-content-1", "apparmor_mode": "enforce"});
            Ok(Opened::scripted(&pod.id, Some(address), report))
        })
    }
    fn finish<'a>(&'a self, pod: &'a ProbePod, _opened: Opened) -> BoxFuture<'a, ProbeRun> {
        Box::pin(async move {
            let mut run = ProbeRun {
                gone: true,
                image_id: Some(format!("sha256:{}", "a".repeat(64))),
                ..ProbeRun::default()
            };
            if let Work::Probes(probes) = &pod.work {
                run.answers = probes.iter().map(|p| self.answer(pod, p)).collect();
            }
            if pod.stop {
                run.stop = Some(json!({"ended": true, "refused": []}));
            }
            run
        })
    }
    fn offer_wrong_agent<'a>(
        &'a self,
        _of: &'a Opened,
        _to: SocketAddr,
    ) -> BoxFuture<'a, (ProbeOutcome, String)> {
        Box::pin(async { (ProbeOutcome::Refused, "another instance's".to_owned()) })
    }
    fn sweep(&self) -> BoxFuture<'_, std::result::Result<usize, String>> {
        self.swept.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(0) })
    }
    fn pod_uids(&self) -> BoxFuture<'_, std::result::Result<BTreeSet<u32>, String>> {
        Box::pin(async { Ok(BTreeSet::new()) })
    }
}

impl Facts for Told {
    fn version(&self) -> BoxFuture<'_, std::result::Result<String, String>> {
        Box::pin(async { Ok("v1.37.0".to_owned()) })
    }
    fn good_pod(&self, _uid: u32) -> std::result::Result<Value, String> {
        openseat_exec::kubernetes::build(
            &kube::settings(),
            &kube::plan(openseat_exec::kubernetes::PodKind::Check),
        )
        .map_err(|e| e.0)
    }
    fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun> {
        Box::pin(async move {
            if Ok(pod) == self.good_pod(0).as_ref() {
                DryRun::Admitted(pod.clone())
            } else {
                DryRun::Refused("denied".to_owned())
            }
        })
    }
    fn network_policies(&self) -> BoxFuture<'_, std::result::Result<Vec<Value>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn name_service(&self) -> Option<SocketAddr> {
        "127.0.0.1:53".parse().ok()
    }
    fn api_server(&self) -> Option<SocketAddr> {
        None
    }
    fn reaches(&self, _target: SocketAddr) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
    }
}

/// The claims of `build_uids` of the fixture's backend, where the kind
/// keeps them: a handle is a Hub process.
fn claims(f: &Fixture) -> Arc<UidClaims> {
    Arc::new(UidClaims::new(
        f.layout
            .data_dir()
            .join(openseat_exec::kubernetes::build::RECORDS_DIR),
        (170_000, 170_999),
    ))
}

fn examined(f: &Fixture, told: &Arc<Told>) -> KubernetesBackend {
    let examiner = Examiner::new(
        told.clone(),
        told.clone(),
        &kube::settings(),
        (100_000, 165_535),
        claims(f),
        Vec::new(),
    );
    f.kind_with(|_| {}).examined_by(examiner)
}

/// The examiner's part of the housekeeping (C46) is done also in a round
/// in which the part of the pods and the builds fails, and the round
/// answers that failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_examiners_housekeeping_is_done_when_the_rest_of_it_fails() {
    let f = fixture!();
    let told = Arc::new(Told::default());
    let b = examined(&f, &told);
    b.housekeeping().await.expect("housekeeping");
    assert_eq!(told.swept.load(Ordering::Relaxed), 1);
    f.records.fail_lists(true);
    let error = b.housekeeping().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageDatabaseUnavailable, "{error}");
    assert_eq!(
        told.swept.load(Ordering::Relaxed),
        2,
        "the check pods past their time were not looked for"
    );
    f.records.fail_lists(false);
    b.housekeeping().await.expect("housekeeping");
    assert_eq!(told.swept.load(Ordering::Relaxed), 3);
}

/// [Proof] The refusal is lifted by establishing: before `establish` the
/// kind starts no content; once every protection of the instances'
/// column is established it starts it, and declares what was
/// established. Under a profile that refuses a signal a content pod
/// needs (C49 (6)), or when a negative case passes, it starts none, makes
/// no pod and writes no row, and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn content_is_started_only_once_the_protections_are_established() {
    use openseat_exec::backend::{Established, Protection};
    let f = fixture!();
    let told = Arc::new(Told::default());
    let b = examined(&f, &told);
    let nothing_made = |f: &Fixture| f.cluster.pods().is_empty() && f.records.rows().is_empty();

    let before = b.start(f.harness.spec(&[])).await.unwrap_err();
    assert_eq!(
        before.code,
        ErrorCode::IsolationProtectionMissing,
        "{before}"
    );
    assert!(before.message.contains("not established"), "{before}");
    assert!(openseat_exec::error::refused_before_start(&before));
    assert!(nothing_made(&f));
    assert!(b.attempts().is_none());
    assert!(b.establish_needed(None).await);

    // C49 (6), a positive case that fails.
    told.signals_refused.store(true, Ordering::Relaxed);
    b.establish().await.unwrap();
    let refused = b.start(f.harness.spec(&[])).await.unwrap_err();
    assert_eq!(
        refused.code,
        ErrorCode::BackendRuntimeUnavailable,
        "{refused}"
    );
    assert!(
        refused.message.contains("backend.runtime_unavailable")
            && refused.message.contains("cannot signal its own child"),
        "{refused}"
    );
    assert!(openseat_exec::error::refused_before_start(&refused));
    assert!(nothing_made(&f));
    told.signals_refused.store(false, Ordering::Relaxed);

    // A negative case that passes.
    told.agent_visible.store(true, Ordering::Relaxed);
    b.establish().await.unwrap();
    let refused = b.start(f.harness.spec(&[])).await.unwrap_err();
    assert_eq!(
        refused.code,
        ErrorCode::IsolationProtectionMissing,
        "{refused}"
    );
    assert!(
        refused
            .message
            .contains("the agent's processes are visible"),
        "{refused}"
    );
    assert!(nothing_made(&f));
    told.agent_visible.store(false, Ordering::Relaxed);

    let caps = b.establish().await.unwrap();
    for protection in [
        Protection::FsIsolation,
        Protection::DistinctIdentity,
        Protection::PeerIsolation,
        Protection::NetworkPolicy,
    ] {
        let report = caps.report(protection).unwrap();
        assert_eq!(report.instances, Established::Tested, "{report:?}");
        assert_eq!(report.builds, Established::Tested, "{report:?}");
        assert_eq!(report.runs, Established::Tested, "{report:?}");
    }
    assert!(matches!(
        caps.report(Protection::ResourceLimits).unwrap().instances,
        Established::Partial { .. }
    ));
    assert_eq!(b.capabilities().protections, caps.protections);
    assert!(b.kind_version().starts_with("kubernetes v1.37.0; inputs "));
    assert!(b.attempts().is_some_and(|a| a.len() > 40));
    let i = b.start(f.harness.spec(&[])).await.expect("content starts");
    openseat_exec::conformance::wait_ready(&b, &i, Duration::from_secs(20)).await;
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// [Proof, C49 (5)] A pod whose agent reports another AppArmor label
/// than the expected one is `backend.pod_mutated`: it is deleted before
/// the environment, which holds the secrets, is sent, and the start
/// counts as no crash of the application.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_that_reports_another_apparmor_label_is_mutated() {
    let f = fixture!();
    let b = f.backend();
    let mut env = std::collections::BTreeMap::new();
    env.insert("SECRET_TOKEN".to_owned(), "never-sent".to_owned());
    let mut spec = f.harness.spec(&[]);
    spec.env.extend(env);
    let mut plan = b.pod_plan(&spec);
    // A process of this host reports the host's label, whatever it is:
    // never this profile's.
    plan.expected.apparmor = Some("openseat-content-1".to_owned());
    plan.expected.apparmor_stacked = true;
    plan.expected.apparmor_mode = Some("enforce".to_owned());
    let error = b.remote().start(&spec, plan).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendPodMutated, "{error}");
    assert!(error.message.contains("AppArmor"), "{error}");
    assert!(!reason::counts_as_crash(reason::POD_MUTATED));
    assert!(f.cluster.pods().is_empty(), "the pod is deleted");
    // The launcher never got the environment: nothing of the instance
    // ran, so nothing was written to its log.
    let log = openseat_exec::host_pod::log_dir(&f.layout, &spec.instance_id).join("instance.log");
    let written = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(!written.contains("never-sent"), "{written}");
    let row = f
        .records
        .rows()
        .into_iter()
        .find(|r| r.id == spec.instance_id)
        .unwrap();
    assert_eq!(row.reason.as_deref(), Some(reason::POD_MUTATED));
}

/// The rows, with a database that fails when told to.
struct Failing {
    inner: MemRecords,
    fail: AtomicBool,
}

impl Failing {
    fn check<T>(&self) -> Result<Option<T>> {
        if self.fail.load(Ordering::Relaxed) {
            Err(Error::new(
                ErrorCode::StorageDatabaseUnavailable,
                "the database did not answer",
            ))
        } else {
            Ok(None)
        }
    }
}

impl RemoteRecords for Failing {
    fn insert<'a>(&'a self, row: &'a RemoteInstance) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            self.check::<()>()?;
            self.inner.insert(row).await
        })
    }
    fn get<'a>(&'a self, id: &'a InstanceId) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
        self.inner.get(id)
    }
    fn list<'a>(
        &'a self,
        backend: Option<&'a str>,
        open_only: bool,
    ) -> BoxFuture<'a, Result<Vec<RemoteInstance>>> {
        self.inner.list(backend, open_only)
    }
    fn change<'a>(
        &'a self,
        id: &'a InstanceId,
        member_id: &'a str,
        epoch: i64,
        change: &'a RemoteChange,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            self.check::<()>()?;
            self.inner.change(id, member_id, epoch, change).await
        })
    }
    fn take<'a>(
        &'a self,
        id: &'a InstanceId,
        from: (&'a str, i64),
        member_id: &'a str,
        owner_name: &'a str,
        epoch: i64,
    ) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
        self.inner.take(id, from, member_id, owner_name, epoch)
    }
    fn highest_epoch(&self) -> BoxFuture<'_, Result<i64>> {
        self.inner.highest_epoch()
    }
    fn delete_ended(&self, ended_before: i64) -> BoxFuture<'_, Result<u64>> {
        self.inner.delete_ended(ended_before)
    }
    fn set_member_pod<'a>(&'a self, row: &'a MemberPod) -> BoxFuture<'a, Result<()>> {
        self.inner.set_member_pod(row)
    }
    fn member_pod<'a>(&'a self, member_id: &'a str) -> BoxFuture<'a, Result<Option<MemberPod>>> {
        self.inner.member_pod(member_id)
    }
}

/// A database that fails during a start is no crash of the application
/// (the review of piece 6.1-D1): before the row is written nothing was
/// made, and the start is answered as not made; afterwards the answer
/// says that a pod may be left, and counts no crash either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_database_error_during_a_start_is_no_crash_of_the_application() {
    let f = fixture!();
    let records = Arc::new(Failing {
        inner: f.records.clone(),
        fail: AtomicBool::new(true),
    });
    let cfg = f.config();
    let creds = HubCredentials::new(
        f.authorities.clone(),
        &cfg.member_id,
        fixture::INSTALLATION,
        f.life,
    );
    let b = KubernetesBackend::over_host_pods(
        f.layout.clone(),
        openseat_exec::env::BuildSettings::default(),
        f.cluster.clone(),
        records.clone(),
        Arc::new(OnlyMember),
        creds,
        cfg,
    );
    // The row cannot be written: nothing is made.
    let spec = f.harness.spec(&[]);
    let error = b.start(spec.clone()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageDatabaseUnavailable, "{error}");
    assert!(
        openseat_exec::error::refused_before_start(&error),
        "{error:?}"
    );
    assert!(f.cluster.pods().is_empty());

    // The row is written, and the database fails at the next change.
    records.fail.store(false, Ordering::Relaxed);
    let later = records.clone();
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    let watch = f.records.clone();
    let flip = tokio::spawn(async move {
        loop {
            if watch.rows().iter().any(|r| r.id == id) {
                later.fail.store(true, Ordering::Relaxed);
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let error = b.start(spec.clone()).await.unwrap_err();
    flip.await.unwrap();
    assert_eq!(error.code, ErrorCode::StorageDatabaseUnavailable, "{error}");
    assert!(
        openseat_exec::error::start_failed_without_crash(&error)
            || openseat_exec::error::refused_before_start(&error),
        "a database error is not the application's crash: {error:?}"
    );
    records.fail.store(false, Ordering::Relaxed);
    let _ = b
        .stop(
            &openseat_exec::backend::InstanceRef::new(spec.instance_id),
            Duration::from_secs(2),
        )
        .await;
}

fn results(run: &ProbeRun, mode: &str) -> Vec<Value> {
    run.answer(mode, 0)
        .and_then(|a| a["results"].as_array().cloned())
        .unwrap_or_default()
}

/// [C20] Through the real launcher: a directory opens (`open` is
/// `O_RDONLY`), so the directory at the volume's root, which every pod
/// has as the parent of its mounts, is no target of a probe. What is
/// probed is the file the Hub writes at the root before the pod is made:
/// a process that has the whole volume, as a host pod has, opens it, and
/// a file that is not there is the kernel's `ENOENT`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_real_launcher_opens_a_directory_and_the_roots_marker_where_it_is() {
    let f = fixture!();
    let runner = runner(&f);
    let mut pod = ProbePod::new("instances-a", 170_000, Work::Probes(Vec::new()));
    pod.own_dir = true;
    let place = runner.place(&pod.id);
    let root = runner.root_marker();
    assert_eq!(root.parent(), Some(f.layout.data_dir()));
    let text = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let absent = f.layout.data_dir().join(".openseat-check-absent");
    pod.work = Work::Probes(vec![vec![
        "open".to_owned(),
        text(f.layout.data_dir()),
        text(place.parent().unwrap()),
        text(&root),
        text(&absent),
    ]]);
    let opened = runner.open(&pod).await.expect("the pod opens");
    assert!(
        root.is_file(),
        "the Hub wrote the marker before the pod was made"
    );
    let run = runner.finish(&pod, opened).await;
    let open = results(&run, "open");
    assert_eq!(open.len(), 4, "{:?}", run.answers);
    for directory in &open[..2] {
        assert_eq!(directory["ok"], json!(true), "{directory}");
        assert_eq!(directory["kind"], json!("directory"), "{directory}");
    }
    assert_eq!(
        open[2]["ok"],
        json!(true),
        "the whole volume is a host pod's"
    );
    assert_eq!(open[2]["kind"], json!("file"), "{}", open[2]);
    assert_eq!(open[3]["ok"], json!(false));
    assert_eq!(open[3]["errno_name"], json!("ENOENT"), "{}", open[3]);
    // The marker stays for the next probe; the pod's own directory goes.
    assert!(root.is_file() && !place.exists());
}

/// [C47, §3 P2] Through the real launcher and a real agent: a connection
/// to a listener is made; one to a port where nothing listens is refused
/// by the kernel with or without any rule, which is a refusal only
/// beside a control; and an agent answers nothing to a peer that speaks
/// without the Hub's certificate, where a listener without one answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_real_launchers_connections_are_judged_beside_their_controls() {
    use openseat_exec::kubernetes::protect::{Control, net_verdict, speak_verdict};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let f = fixture!();
    let runner = runner(&f);
    // The first pod: its agent is what the second speaks to.
    let first = ProbePod::new("instances-a", 170_000, Work::Probes(vec![text(&["procs"])]));
    let first_opened = runner.open(&first).await.expect("the first pod opens");
    let agent = first_opened.address.expect("its agent's address");
    // A listener that answers anyone, and a port where nothing listens.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open_port = listener.local_addr().unwrap();
    let closed_port = {
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        gone.local_addr().unwrap()
    };
    let answering = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut line = [0u8; 64];
                if matches!(stream.read(&mut line).await, Ok(n) if n > 0) {
                    let _ = stream.write_all(b"{\"type\":\"welcome\"}\n").await;
                }
            });
        }
    });
    let second = ProbePod::new(
        "instances-b",
        170_001,
        Work::Probes(vec![
            vec![
                "net".to_owned(),
                open_port.to_string(),
                closed_port.to_string(),
                agent.to_string(),
            ],
            vec!["speak".to_owned(), agent.to_string(), open_port.to_string()],
        ]),
    );
    let opened = runner.open(&second).await.expect("the second pod opens");
    let run = runner.finish(&second, opened).await;
    assert!(run.fault.is_none(), "{:?}", run.fault);
    let net = results(&run, "net");
    let spoken = results(&run, "speak");
    assert_eq!((net.len(), spoken.len()), (3, 2), "{:?}", run.answers);
    let shown: Control = Ok("the Hub itself".to_owned());
    let not_shown: Control = Err("nothing is known to listen there".to_owned());

    // A host has no rules: the listener and the agent's port are reached.
    for reached in [&net[0], &net[2]] {
        assert_eq!(
            net_verdict(Some(reached), &shown, "a connection").0,
            ProbeOutcome::Allowed,
            "{reached}"
        );
    }
    // Nothing listens: `ECONNREFUSED`, which is what a rule that rejects
    // gives too. Only the control tells them apart.
    assert_eq!(net[1]["errno_name"], json!("ECONNREFUSED"), "{}", net[1]);
    assert_eq!(
        net_verdict(Some(&net[1]), &not_shown, "a connection").0,
        ProbeOutcome::Unknown
    );
    assert_eq!(
        net_verdict(Some(&net[1]), &shown, "a connection").0,
        ProbeOutcome::Refused
    );

    // The agent: connected to, and no answer but a TLS alert, if any.
    assert_eq!(spoken[0]["ok"], json!(true), "{}", spoken[0]);
    let first_byte = spoken[0]["first"].as_str().unwrap_or("");
    assert!(
        spoken[0]["received"] == json!(0) || first_byte.starts_with("15"),
        "{}",
        spoken[0]
    );
    let (outcome, detail) = speak_verdict(Some(&spoken[0]), &shown);
    assert_eq!(outcome, ProbeOutcome::Refused, "{detail}");
    // A listener that answers a peer without a certificate is seen.
    let (outcome, detail) = speak_verdict(Some(&spoken[1]), &shown);
    assert_eq!(outcome, ProbeOutcome::Allowed, "{detail}: {}", spoken[1]);
    answering.abort();

    // The agent serves the Hub afterwards as before.
    let run = runner.finish(&first, first_opened).await;
    assert!(run.fault.is_none(), "{:?}", run.fault);
    assert!(run.answer("procs", 0).is_some());
    assert!(f.cluster.pods().is_empty());
}

/// Whoever gives up between `open` and `finish` (an establishment whose
/// future is dropped) leaves a pod that nobody is probing with: its id
/// leaves the set the sweep spares, and the sweep deletes the pod when it
/// is past its time, with its directories. Until then the cluster's list
/// shows the user id it runs as, which no other check pod is given.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_probe_pod_that_was_given_up_is_swept() {
    let f = fixture!();
    let mut runner = runner(&f);
    let mut pod = ProbePod::new("instances-a", 170_000, Work::Probes(vec![text(&["procs"])]));
    pod.own_dir = true;
    let opened = runner.open(&pod).await.expect("the pod opens");
    // While it is being probed with it is spared, whatever its age.
    runner.life = Duration::ZERO;
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(runner.sweep().await.unwrap(), 0);
    drop(opened);
    assert_eq!(
        f.cluster.pods().len(),
        1,
        "dropping deletes nothing by itself"
    );
    assert_eq!(runner.pod_uids().await.unwrap().len(), 1);
    assert_eq!(runner.sweep().await.unwrap(), 1);
    assert!(f.cluster.pods().is_empty());
    assert!(!runner.place(&pod.id).exists());
    assert!(runner.pod_uids().await.unwrap().is_empty());

    // A future dropped inside `open` itself.
    f.cluster.set_faults(Faults {
        unschedulable: Some("no node fits".to_owned()),
        ..Default::default()
    });
    let pod = ProbePod::new("builds-a", 170_001, Work::Probes(vec![text(&["procs"])]));
    let opening = tokio::time::timeout(Duration::from_millis(300), runner.open(&pod)).await;
    assert!(opening.is_err(), "it was still waiting for the pod");
    f.cluster.set_faults(Faults::default());
    assert_eq!(f.cluster.pods().len(), 1);
    assert_eq!(runner.sweep().await.unwrap(), 1);
    assert!(f.cluster.pods().is_empty());
}

/// [C58 (c)] `finish` names a workload the launcher could not execute
/// for its format as `backend.image_wrong_platform`: what an image of
/// another architecture gives. The launcher is the real one; the program
/// it is told to run is no program of this machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workload_of_another_format_is_the_wrong_platform() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture!();
    let cfg = f.config();
    let creds = HubCredentials::new(
        f.authorities.clone(),
        &cfg.member_id,
        fixture::INSTALLATION,
        f.life,
    );
    // Executable, and neither a program of this architecture nor a
    // script: the kernel answers `ENOEXEC`.
    let foreign = f.layout.data_dir().join("foreign-program");
    std::fs::create_dir_all(f.layout.data_dir()).unwrap();
    std::fs::write(&foreign, [0x7f, b'E', b'L', b'F', 0, 0, 0, 0]).unwrap();
    std::fs::set_permissions(&foreign, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut runner = PodRunner::new(
        f.cluster.clone(),
        creds,
        f.layout.clone(),
        fixture::BACKEND,
        fixture::INSTALLATION,
        &cfg.owner_name,
        Shape::Host { launcher: foreign },
    );
    runner.startup = Duration::from_secs(20);
    runner.poll = Duration::from_millis(20);
    let pod = ProbePod::new("image", 170_000, Work::Launcher(text(&["selftest"])));
    let opened = runner.open(&pod).await.expect("the pod opens");
    let run = runner.finish(&pod, opened).await;
    assert_eq!(run.exec_failed.as_deref(), Some("ENOEXEC"), "{run:?}");
    let fault = run.fault.expect("a fault");
    assert_eq!(fault.reason, reason::IMAGE_WRONG_PLATFORM, "{fault}");
    assert!(run.answers.is_empty());
    assert!(run.gone && f.cluster.pods().is_empty());
}

/// Probe pods that are pods of the tests' cluster, with the answers of
/// [`Told`]: each is made, compared and deleted by the kind's own runner
/// under the user id that was claimed for it, and its workload is one
/// harmless probe. A test stops it before a pod is made, or before one
/// is finished.
struct Staged {
    real: PodRunner,
    told: Arc<Told>,
    /// The pods that are open: the pod as it was made, and its link.
    open: std::sync::Mutex<Vec<(ProbePod, Opened)>>,
    /// Every pod that was made, by its name and the user id it was
    /// given.
    made: std::sync::Mutex<Vec<(String, u32)>>,
    hold_open: AtomicBool,
    at_open: AtomicBool,
    hold_finish: AtomicBool,
    at_finish: AtomicBool,
}

impl Staged {
    fn new(real: PodRunner, told: Arc<Told>) -> Staged {
        Staged {
            real,
            told,
            open: std::sync::Mutex::default(),
            made: std::sync::Mutex::default(),
            hold_open: AtomicBool::new(false),
            at_open: AtomicBool::new(false),
            hold_finish: AtomicBool::new(false),
            at_finish: AtomicBool::new(false),
        }
    }

    async fn held(hold: &AtomicBool, at: &AtomicBool) {
        while hold.load(Ordering::SeqCst) {
            at.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl PodProbes for Staged {
    // As the scripted answers name them; the pods' own are the
    // runner's.
    fn place(&self, id: &InstanceId) -> PathBuf {
        self.told.place(id)
    }
    fn root_marker(&self) -> PathBuf {
        self.told.root_marker()
    }
    fn open<'a>(
        &'a self,
        pod: &'a ProbePod,
    ) -> BoxFuture<'a, std::result::Result<Opened, ProbeFault>> {
        Box::pin(async move {
            Staged::held(&self.hold_open, &self.at_open).await;
            let mut harmless = pod.clone();
            harmless.work = Work::Probes(vec![text(&["procs"])]);
            harmless.stop = false;
            let opened = self.real.open(&harmless).await?;
            self.made.lock().unwrap().push((pod.name.clone(), pod.uid));
            let report = json!({"apparmor": "openseat-content-1", "apparmor_mode": "enforce"});
            let scripted = Opened::scripted(&pod.id, opened.address, report);
            self.open.lock().unwrap().push((harmless, opened));
            Ok(scripted)
        })
    }
    fn finish<'a>(&'a self, pod: &'a ProbePod, opened: Opened) -> BoxFuture<'a, ProbeRun> {
        Box::pin(async move {
            Staged::held(&self.hold_finish, &self.at_finish).await;
            let found = {
                let mut open = self.open.lock().unwrap();
                let at = open.iter().position(|(p, _)| p.id == pod.id);
                at.map(|at| open.remove(at))
            };
            let mut run = self.told.finish(pod, opened).await;
            run.gone = match found {
                Some((harmless, real)) => self.real.finish(&harmless, real).await.gone,
                None => false,
            };
            run
        })
    }
    fn offer_wrong_agent<'a>(
        &'a self,
        of: &'a Opened,
        to: SocketAddr,
    ) -> BoxFuture<'a, (ProbeOutcome, String)> {
        self.told.offer_wrong_agent(of, to)
    }
    fn sweep(&self) -> BoxFuture<'_, std::result::Result<usize, String>> {
        self.real.sweep()
    }
    fn pod_uids(&self) -> BoxFuture<'_, std::result::Result<BTreeSet<u32>, String>> {
        self.real.pod_uids()
    }
}

/// [Proof, C18; pieces 6.1-D2 and 6.1-D3 joined] One store of claims
/// holds the user ids of `build_uids` for builds, probe pods and check
/// pods alike:
///
/// * a build and a check that run at once never run as the same id,
///   whichever was first;
/// * the housekeeping frees no claim of a check that is running, also
///   before its pods are made;
/// * a probe that was given up part way keeps its ids until its pods
///   are shown gone (a pod that is being deleted is not gone), and the
///   housekeeping frees them then;
/// * the claim of a check of another Hub process is left for as long as
///   a check pod may live, and collected after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_and_a_check_never_share_a_user_id() {
    use openseat_exec::backend::LogSink;
    use stand_in::{builds, bundle, planned, stand_in_uv, until};
    const RANGE: (u32, u32) = (170_000, 170_005);
    let f = fixture!();
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let told = Arc::new(Told::default());
    let mut real = runner(&f);
    // A check pod nobody probes with is past its time at once.
    real.life = Duration::ZERO;
    let staged = Arc::new(Staged::new(real, told.clone()));
    let dir = f
        .layout
        .data_dir()
        .join(openseat_exec::kubernetes::build::RECORDS_DIR);
    let image: openseat_types::config::ImageConfig = toml::from_str(
        "name = \"py\"\nreference = \"registry.example/py@sha256:1111\"\n\
         python = [{ version = \"3.12\", path = \"/usr/bin/python3\" }]",
    )
    .unwrap();
    let examiner = Examiner::new(
        told.clone(),
        staged.clone(),
        &kube::settings(),
        (100_000, 165_535),
        Arc::new(UidClaims::new(&dir, RANGE)),
        vec![image],
    );
    let backend = f
        .kind_built(builds(stand_in_uv(gate.path())), |_| {})
        .examined_by(examiner);
    backend
        .work()
        .set_waits(|w| w.claim_settle = Duration::ZERO);
    let claims = backend.examiner().unwrap().claims().clone();
    let claimed = || async {
        let mut all: Vec<(u32, String)> = claims
            .claims()
            .await
            .unwrap()
            .into_iter()
            .map(|c| (c.uid, c.holder))
            .collect();
        all.sort();
        all
    };
    let within = |uid: u32| (RANGE.0..=RANGE.1).contains(&uid);
    let kind_of = |pod: &openseat_exec::remote::cluster::Pod| {
        pod.labels
            .get(openseat_exec::kubernetes::pod::LABEL_KIND)
            .cloned()
            .unwrap_or_default()
    };

    // The first establishment: the image's check pod and the five probe
    // pods, each a pod of the cluster under a claimed id; every id is
    // given back once its pod is shown gone.
    backend.establish().await.expect("establish");
    let made = staged.made.lock().unwrap().clone();
    assert_eq!(made.len(), 6, "{made:?}");
    assert_eq!(made[0].0, "image");
    assert!(made.iter().all(|(_, uid)| within(*uid)), "{made:?}");
    assert!(f.cluster.pods().is_empty());
    assert!(claimed().await.is_empty(), "{:?}", claimed().await);

    // A build runs, under the lowest id.
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let inside = gate.path().join("inside");
    let spec = planned(&backend, &bundle(&f), "uv.lock");
    let build = backend.prepare(spec.clone(), LogSink::discard());
    tokio::pin!(build);
    tokio::select! {
        ended = &mut build => panic!("the build ended: {ended:?}"),
        () = until("the build's command", || inside.exists()) => {}
    }
    let of_build = (RANGE.0, spec.key.clone());
    assert_eq!(claimed().await, vec![of_build.clone()]);

    // An establishment beside it, stopped before any of its pods is
    // made: its four ids are claimed, none the build's, and the
    // housekeeping leaves them though no pod runs as them yet.
    staged.hold_open.store(true, Ordering::SeqCst);
    let mut establishing = Box::pin(backend.establish());
    tokio::select! {
        ended = &mut establishing => panic!("the establishment ended: {ended:?}"),
        ended = &mut build => panic!("the build ended: {ended:?}"),
        () = until("the probes' ids", || staged.at_open.load(Ordering::SeqCst)) => {}
    }
    let during = claimed().await;
    assert_eq!(during.len(), 5, "{during:?}");
    let of_probes: Vec<(u32, String)> =
        during.iter().filter(|c| *c != &of_build).cloned().collect();
    assert!(
        of_probes
            .iter()
            .all(|(uid, holder)| *uid != of_build.0 && claims.is_own_check(holder)),
        "{of_probes:?}"
    );
    assert!(of_probes.iter().all(|(uid, _)| claims.is_being_taken(*uid)));
    backend.housekeeping().await.expect("housekeeping");
    assert_eq!(claimed().await, during, "a running check lost a claim");

    // Its pods are made and stay open: beside the build's pod, and none
    // of them under the build's id.
    staged.hold_finish.store(true, Ordering::SeqCst);
    staged.hold_open.store(false, Ordering::SeqCst);
    tokio::select! {
        ended = &mut establishing => panic!("the establishment ended: {ended:?}"),
        ended = &mut build => panic!("the build ended: {ended:?}"),
        () = until("the probe pods", || staged.at_finish.load(Ordering::SeqCst)) => {}
    }
    let pods = f.cluster.pods();
    // (A host pod of a build has no label of its kind.)
    let of = |check: bool| -> BTreeSet<u32> {
        pods.iter()
            .filter(|p| (kind_of(p) == "check") == check)
            .map(|p| p.shape.uid)
            .collect()
    };
    let (builds_ids, checks_ids) = (of(false), of(true));
    assert_eq!(builds_ids, [of_build.0].into(), "{pods:?}");
    assert!(!checks_ids.is_empty());
    assert!(checks_ids.is_disjoint(&builds_ids), "{pods:?}");
    let probes_ids: BTreeSet<u32> = of_probes.iter().map(|(uid, _)| *uid).collect();
    assert!(checks_ids.is_subset(&probes_ids), "{checks_ids:?}");
    backend.housekeeping().await.expect("housekeeping");
    assert_eq!(claimed().await, during, "a running check lost a claim");

    // The establishment is given up part way. Its pods are there, and
    // its ids are nobody's to take: a second build is given another.
    drop(establishing);
    // (What the future owned of its open pods is kept here by the
    // stand-in, and goes with it.)
    staged.open.lock().unwrap().clear();
    assert!(
        of_probes
            .iter()
            .all(|(uid, _)| !claims.is_being_taken(*uid))
    );
    assert!(f.cluster.pods().iter().any(|p| kind_of(p) == "check"));
    let other = UidClaims::new(&dir, RANGE);
    let second = other
        .take(&"cd".repeat(32), &BTreeSet::new())
        .await
        .unwrap()
        .expect("the one id left");
    assert_eq!(second.uid(), RANGE.1);
    assert!(other.give(RANGE.1, &"cd".repeat(32)).await.unwrap());
    drop(second);

    // The housekeeping deletes the pods nobody probes with, and the
    // cluster keeps them for a while (a pod in its grace): the ids stay
    // claimed, however often it looks.
    f.cluster.set_faults(Faults {
        linger_deleted: Some(Duration::from_secs(600)),
        ..Faults::default()
    });
    for _ in 0..3 {
        backend.housekeeping().await.expect("housekeeping");
        assert_eq!(
            claimed().await,
            during,
            "an id was given back while a pod ran as it"
        );
    }
    let left: Vec<_> = f
        .cluster
        .pods()
        .into_iter()
        .filter(|p| kind_of(p) == "check")
        .collect();
    assert!(
        !left.is_empty() && left.iter().all(|p| p.deleting),
        "{left:?}"
    );
    // The pods are shown gone: the next housekeeping gives the ids
    // back, and removes what the pods had mounted.
    f.cluster.set_faults(Faults::default());
    for pod in &left {
        f.cluster.vanish(&pod.name);
    }
    backend.housekeeping().await.expect("housekeeping");
    assert_eq!(claimed().await, vec![of_build.clone()]);
    backend.housekeeping().await.expect("housekeeping");
    let checks_left: Vec<_> = std::fs::read_dir(f.layout.data_dir().join("envs"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("check-"))
        .collect();
    assert!(checks_left.is_empty(), "{checks_left:?}");
    assert!(
        f.layout.data_dir().join(".openseat-check").is_file(),
        "the probes' marker at the volume's root is no stray"
    );

    // The build ends, untouched by all of it, and gives its id back.
    staged.hold_finish.store(false, Ordering::SeqCst);
    std::fs::remove_file(gate.path().join("hold")).unwrap();
    let built = build.await.expect("the build");
    assert!(built.path.join("lib/site/mod.py").is_file());
    assert!(claimed().await.is_empty());
    assert!(f.cluster.pods().is_empty());

    // A check of another Hub process that has no pod may be between two
    // of its pods: its claim is left for as long as a check pod may
    // live, and collected after.
    let elsewhere = other
        .take_for_check("probes", &BTreeSet::new())
        .await
        .unwrap()
        .unwrap();
    let of_other = vec![(elsewhere.uid(), elsewhere.holder().to_owned())];
    other.give_check(elsewhere, false).await;
    backend.housekeeping().await.expect("housekeeping");
    assert_eq!(claimed().await, of_other);
    backend.work().set_waits(|w| w.check_life = Duration::ZERO);
    backend.housekeeping().await.expect("housekeeping");
    assert!(claimed().await.is_empty());
}

/// [Proof, 6.1-F] The kind answers `check_report` through the trait
/// after an `establish`: the parts of the report are there, with what
/// the establishment saw, and nothing was written for it: no row of the
/// remote kind's records. A backend without an examiner has nothing to
/// say.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_kind_reports_to_check_and_writes_no_row() {
    use openseat_exec::backend::{DynBackend, ReportLevel};
    let f = fixture!();
    let told = Arc::new(Told::default());
    let b = examined(&f, &told);
    DynBackend::establish(&b).await.expect("establish");
    let report = DynBackend::check_report(&b).await;
    let titles: Vec<&str> = report.sections.iter().map(|s| s.title.as_str()).collect();
    for part in [
        "the cluster",
        "the Hub's account",
        "the admission rules",
        "the content namespace's own labels",
        "the AppArmor profile",
        "the shared volume",
        "the user ids",
        "the network rules",
    ] {
        assert!(
            titles.iter().any(|t| t.starts_with(part)),
            "no part `{part}` in {titles:?}"
        );
    }
    assert_eq!(
        report.attempts_made_by,
        "the Hub, with dry runs and probe pods,"
    );
    let all: Vec<(ReportLevel, &str)> = report
        .sections
        .iter()
        .flat_map(|s| s.lines.iter())
        .map(|l| (l.level, l.text.as_str()))
        .collect();
    // The cluster told here has no network policy: the control run.
    assert!(
        all.iter()
            .any(|(level, text)| *level == ReportLevel::Warning
                && text.contains("this run is the control run")),
        "{all:#?}"
    );
    assert!(
        all.iter()
            .any(|(_, text)| text.contains("`build_uids` 170000-170999"))
    );
    assert!(f.records.rows().is_empty(), "check stores nothing");

    let bare = f.kind_with(|_| {});
    assert!(DynBackend::check_report(&bare).await.sections.is_empty());
}

/// C96 (2): a backend that stood down makes and deletes no pod at all,
/// the probe pods and the check pods of its examiner among them: they go
/// through the machine's cluster, which stands down with it, not through
/// the raw one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stood_down_backend_makes_and_deletes_no_probe_or_check_pod() {
    use kube_api::{Api, Reply};
    use openseat_exec::kubernetes::kind::OnCluster;
    use openseat_exec::kubernetes::{ApiClient, ApiConfig, KubeCluster};
    use openseat_exec::remote::authority::{
        Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE,
    };
    use openseat_exec::remote::machine::RemoteConfig;
    use openseat_exec::remote::records::{MemRecords, OnlyMember};

    // The API lists one check pod, long past its time.
    let mut old = kube::member(1);
    old["metadata"]["labels"][openseat_exec::kubernetes::pod::LABEL_KIND] = json!("check");
    old["metadata"]["labels"]["openseat.io/installation"] = json!("inst-1");
    old["metadata"]["labels"]["openseat.io/backend"] = json!("k8s");
    let page = kube::pod_page(&[old], "7", None, None);
    let api = Api::plain(move |asked, _| match asked.method.as_str() {
        "GET" if asked.path().ends_with("/pods") => Reply::Json(200, page.to_string()),
        "DELETE" => Reply::Json(
            200,
            json!({"kind": "Status", "status": "Success"}).to_string(),
        ),
        _ => Reply::Json(200, json!({"kind": "Status"}).to_string()),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let layout =
        openseat_types::paths::Layout::new(dir.path().join("data"), dir.path().join("run"));
    std::fs::create_dir_all(layout.data_dir()).unwrap();
    let cfg = ApiConfig::plain("127.0.0.1", api.addr.port(), "openseat-content");
    let cluster = Arc::new(KubeCluster::new(
        Arc::new(ApiClient::new(cfg)),
        kube::settings(),
    ));
    let member = RemoteConfig::new("k8s", "inst-1", "member-0", "hub-0");
    let creds = HubCredentials::new(
        Authorities::new(AuthoritySet::single(
            AuthorityKey::generate("test authority").unwrap(),
        )),
        "member-0",
        "inst-1",
        DEFAULT_CERT_LIFE,
    );
    let backend = KubernetesBackend::new(
        layout,
        OnCluster {
            cluster,
            records: Arc::new(openseat_exec::set::MemoryRecords::default()),
            space_uids: (100_000, 165_535),
            build_uids: (170_000, 170_999),
            images: Vec::new(),
            hub_uid: rustix::process::getuid().as_raw(),
        },
        Arc::new(MemRecords::new()),
        Arc::new(OnlyMember),
        creds,
        member,
        false,
    );
    let deletes = |api: &Api| {
        api.asked()
            .iter()
            .filter(|a| {
                a.method == "DELETE" || (a.method == "POST" && !a.target.contains("dryRun"))
            })
            .count()
    };
    // Before it stood down, the check pod past its time is deleted.
    backend.housekeeping().await.ok();
    assert!(deletes(&api) >= 1, "the check pod past its time is deleted");
    let before = deletes(&api);
    backend.remote().stand_down_now("stood down for the test");
    backend.housekeeping().await.ok();
    backend.housekeeping().await.ok();
    assert_eq!(
        deletes(&api),
        before,
        "a stood-down backend deleted or made a pod: {:?}",
        api.asked()
            .iter()
            .map(|a| format!("{} {}", a.method, a.target))
            .collect::<Vec<_>>()
    );
}
