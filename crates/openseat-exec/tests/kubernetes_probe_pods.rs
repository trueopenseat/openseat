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

fn runner(f: &Fixture) -> PodRunner {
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
        &cfg.owner_name,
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
    assert!(runner.check_pod_uids().await.unwrap().is_empty());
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
    assert!(later.check_pod_uids().await.unwrap().len() == 1);
    later.life = Duration::ZERO;
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(later.sweep().await.unwrap(), 1);
    assert!(f.cluster.pods().is_empty());
    assert!(!later.place(&pod.id).exists());
    drop(opened);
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
    fn volume_root(&self) -> PathBuf {
        PathBuf::from("/volume")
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
        Box::pin(async { Ok(0) })
    }
    fn check_pod_uids(&self) -> BoxFuture<'_, std::result::Result<BTreeSet<u32>, String>> {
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
}

fn examined(f: &Fixture, told: &Arc<Told>) -> KubernetesBackend {
    let examiner = Examiner::new(
        told.clone(),
        told.clone(),
        &kube::settings(),
        (100_000, 165_535),
        (170_000, 170_999),
        Vec::new(),
    );
    f.kind_with(|_| {}).examined_by(examiner)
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
        member_id: &'a str,
        owner_name: &'a str,
        epoch: i64,
    ) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
        self.inner.take(id, member_id, owner_name, epoch)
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
