//! The Hub socket through the agent, and per-user instances, on the
//! `kubernetes` kind over the tests' cluster of host processes (stage 6,
//! piece 6.2-B; C8, C22). The server of the Hub socket is a stand-in that
//! answers with the instance it was given and keeps what it read: the
//! Hub's own server is tried with this kind in the Hub's tests
//! (`openseat-hub`'s `remote_hub_socket`).
//!
//! What is proven here: an application reaches the server only through the
//! socket its agent offers (`OPENSEAT_HUB_SOCKET`, in the pod's shared
//! directory), on the connection the Hub opened; the instance it is served
//! for is the one that connection was made for, whatever the application
//! writes; a run's pod has its socket as an instance's does; a unit's
//! streams are served from its start on, no longer once it is lost, and
//! again when it is given its place again; a unit given no relayed place
//! has no socket; the socket is served again after a restart of the Hub;
//! and a per-user instance keeps its user and is given the user's
//! variables.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, BoxFuture, BoxStream, HubSocketPlace, RunRef};
use openseat_exec::conformance::runs::wait_ended;
use openseat_exec::conformance::{http_get, wait_ready};
use openseat_exec::kubernetes::KubernetesBackend;
use openseat_exec::remote::hub_socket::{HUB_SOCKET_FILE, HubSocketEntry, PinnedHubSocket};
use openseat_types::id::{InstanceId, SpaceId, UserId};
use openseat_types::spec::{RunEnd, RunStatus};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "support/host_pod.rs"]
mod fixture;
use fixture::Fixture;

const READY: Duration = Duration::from_secs(20);

/// Each stream served: the instance it was pinned to, and its bytes.
type Served = Vec<(InstanceId, Vec<u8>)>;

/// A stand-in for the Hub's server: it reads one request, keeps it with
/// the instance it was given, and answers `pinned=<instance>`.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Served>>, Arc<Mutex<Vec<InstanceId>>>);

impl Recorder {
    fn seen(&self) -> Vec<(InstanceId, Vec<u8>)> {
        self.0.lock().unwrap().clone()
    }

    /// The units the server was told were lost.
    fn lost(&self) -> Vec<InstanceId> {
        self.1.lock().unwrap().clone()
    }
}

impl PinnedHubSocket for Recorder {
    fn serve(&self, pinned: InstanceId, mut stream: BoxStream) -> BoxFuture<'static, ()> {
        let seen = self.0.clone();
        Box::pin(async move {
            let mut got = Vec::new();
            let mut b = [0u8; 1024];
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut b).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&b[..n]),
                }
            }
            seen.lock().unwrap().push((pinned.clone(), got));
            let body = format!("pinned={pinned}");
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
            let _ = stream.shutdown().await;
        })
    }

    fn lost(&self, unit: InstanceId) {
        self.1.lock().unwrap().push(unit);
    }
}

fn kind(f: &Fixture, entry: &HubSocketEntry) -> KubernetesBackend {
    f.kind_with(|_| {}).with_hub_sockets(entry.clone())
}

/// Percent-encodes every byte that is not a letter or a digit.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// What the application got from its Hub socket, asked through `/hub`.
async fn through_the_socket(b: &KubernetesBackend, id: &InstanceId, query: &str) -> String {
    let (status, body) = http_get(
        b,
        &openseat_exec::backend::InstanceRef::new(id.clone()),
        &format!("/hub?path=%2Fv1%2Fspace{query}"),
    )
    .await
    .expect("the application answers");
    assert_eq!(status, 200, "{body}");
    body
}

/// An instance started with a relayed Hub socket, in `space`.
async fn started_with_socket(
    f: &Fixture,
    b: &KubernetesBackend,
    space: SpaceId,
) -> (InstanceId, std::collections::BTreeMap<String, String>) {
    let spec = f.harness.spec_in(space, &[]);
    let id = spec.instance_id.clone();
    assert_eq!(
        b.hub_socket_dir(space, &id).await.unwrap(),
        HubSocketPlace::Relayed
    );
    let instance = b.start(spec).await.expect("start");
    wait_ready(b, &instance, READY).await;
    let (_, env) = http_get(b, &instance, "/env").await.unwrap();
    (id, serde_json::from_str(&env).unwrap())
}

/// [6.2-B acceptance: Stage 2b's Hub socket on a relayed stream; the
/// instance named by the connection sets the context] Two instances, in
/// two spaces: each application's request on its Hub socket is served
/// for its own instance, and the socket is the agent's, in the pod's
/// shared directory, at the place `OPENSEAT_HUB_SOCKET` names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_application_reaches_the_hub_socket_through_its_agent_as_its_own_instance() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let (a, env_a) = started_with_socket(&f, &b, SpaceId::new()).await;
    let (other, env_other) = started_with_socket(&f, &b, SpaceId::new()).await;

    for (id, env) in [(&a, &env_a), (&other, &env_other)] {
        let socket = f.layout.instance_run_dir(id).join(HUB_SOCKET_FILE);
        assert_eq!(
            env.get("OPENSEAT_HUB_SOCKET").map(String::as_str),
            socket.to_str(),
            "the application finds its socket by the variable of every kind"
        );
        let body = through_the_socket(&b, id, "").await;
        assert!(body.contains(&format!("pinned={id}")), "{body}");
    }
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].0, a);
    assert_eq!(seen[1].0, other);
    assert!(
        String::from_utf8_lossy(&seen[0].1).starts_with("GET /v1/space HTTP/1.1\r\n"),
        "the application's request reaches the server as it wrote it: {:?}",
        String::from_utf8_lossy(&seen[0].1)
    );
    b.remove_hub_socket_dir(&a).await.unwrap();
    b.remove_hub_socket_dir(&other).await.unwrap();
    for id in [a, other] {
        b.stop(
            &openseat_exec::backend::InstanceRef::new(id),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    }
}

/// [6.2-B: a forged header claiming another instance is ignored] What the
/// application writes, a frame such as the agent's naming another
/// instance first or a header naming it, is bytes of the request: the
/// server is given the instance of the connection the stream came on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_application_writes_never_names_another_instance() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let (a, _) = started_with_socket(&f, &b, SpaceId::new()).await;
    let (victim, _) = started_with_socket(&f, &b, SpaceId::new()).await;
    // The agent's header as bytes: a 4-byte length and a JSON object.
    let frame = format!(r#"{{"type":"hub_socket","instance":"{victim}"}}"#);
    let mut forged = String::new();
    forged.push_str(&String::from_utf8_lossy(
        &(frame.len() as u32).to_be_bytes(),
    ));
    forged.push_str(&frame);
    let body = through_the_socket(&b, &a, &format!("&forge={}", encode(&forged))).await;
    assert!(body.contains(&format!("pinned={a}")), "{body}");
    assert!(!body.contains(&victim.to_string()), "{body}");
    let header = format!("X-Openseat-Instance: {victim}");
    let body = through_the_socket(&b, &a, &format!("&header={}", encode(&header))).await;
    assert!(body.contains(&format!("pinned={a}")), "{body}");
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen.iter().all(|(pinned, _)| *pinned == a), "{seen:?}");
    assert!(
        String::from_utf8_lossy(&seen[0].1).contains(&frame),
        "the forged frame reached the server as the request's bytes"
    );
    for id in [a, victim] {
        b.stop(
            &openseat_exec::backend::InstanceRef::new(id),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    }
}

/// A unit the Hub gave no relayed place has no socket and no variable; a
/// unit whose place was taken away is served no more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_unit_given_no_place_has_no_socket_and_one_whose_place_is_gone_is_not_served() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    let instance = b.start(spec).await.unwrap();
    wait_ready(&b, &instance, READY).await;
    let (_, env) = http_get(&b, &instance, "/env").await.unwrap();
    assert!(!env.contains("OPENSEAT_HUB_SOCKET"), "{env}");
    assert!(
        !f.layout
            .instance_run_dir(&id)
            .join(HUB_SOCKET_FILE)
            .exists(),
        "the agent offers no socket"
    );
    b.stop(&instance, Duration::from_secs(5)).await.unwrap();

    let (a, _) = started_with_socket(&f, &b, SpaceId::new()).await;
    assert!(through_the_socket(&b, &a, "").await.contains("pinned="));
    b.remove_hub_socket_dir(&a).await.unwrap();
    let body = through_the_socket(&b, &a, "").await;
    assert!(
        !body.contains("pinned="),
        "a unit without its place is not served: {body}"
    );
    assert_eq!(recorder.seen().len(), 1);
    // [L4] Given its place again, on the same live connection to its
    // agent, it is served again.
    b.hub_socket_dir(SpaceId::new(), &a).await.unwrap();
    let body = through_the_socket(&b, &a, "").await;
    assert!(
        body.contains(&format!("pinned={a}")),
        "served again: {body}"
    );
    assert_eq!(recorder.seen().len(), 2);
    b.stop(
        &openseat_exec::backend::InstanceRef::new(a),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
}

/// After a restart of the Hub (a new object, a new member and epoch), the
/// instances it takes again are named among the units with a relayed
/// place, so that the Hub serves their sockets again as it adopts them;
/// the application's next connection is carried by the new connection.
/// A per-user instance keeps its user through it (core: the bound user
/// is in the instance's metadata, kept where the workload is) and has the
/// user's variables, which the dispatcher gives as any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_restart_the_socket_is_served_again_and_a_per_user_instance_keeps_its_user() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let space = SpaceId::new();
    let user = UserId::new();
    let mut spec = f.harness.spec_in(space, &[]);
    spec.metadata.user_id = Some(user);
    spec.env
        .insert("OPENSEAT_USER".to_owned(), "alice".to_owned());
    spec.env
        .insert("OPENSEAT_GROUPS".to_owned(), "analysts".to_owned());
    let id = spec.instance_id.clone();
    b.hub_socket_dir(space, &id).await.unwrap();
    let instance = b.start(spec).await.unwrap();
    wait_ready(&b, &instance, READY).await;
    let (_, env) = http_get(&b, &instance, "/env").await.unwrap();
    let env: std::collections::BTreeMap<String, String> = serde_json::from_str(&env).unwrap();
    assert_eq!(env.get("OPENSEAT_USER").map(String::as_str), Some("alice"));
    assert_eq!(
        env.get("OPENSEAT_GROUPS").map(String::as_str),
        Some("analysts")
    );
    let listed = b.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].metadata.as_ref().unwrap().user_id, Some(user));
    assert!(
        through_the_socket(&b, &id, "")
            .await
            .contains(&format!("pinned={id}"))
    );
    drop(b);

    let again = kind(&f, &entry);
    assert!(
        again.hub_socket_dirs().await.unwrap().is_empty(),
        "before it takes the instance again, the new Hub holds nothing"
    );
    let listed = again.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].metadata.as_ref().unwrap().user_id,
        Some(user),
        "the instance is still its user's"
    );
    assert_eq!(again.hub_socket_dirs().await.unwrap(), vec![id.clone()]);
    // What the Hub's adoption does with a unit so named.
    again.hub_socket_dir(space, &id).await.unwrap();
    let body = through_the_socket(&again, &id, "").await;
    assert!(body.contains(&format!("pinned={id}")), "{body}");
    assert_eq!(recorder.seen().len(), 2);
    again.stop(&instance, Duration::from_secs(5)).await.unwrap();
    assert!(again.list().await.unwrap().is_empty());
}

/// Waits until `f` holds, for at most ten seconds.
async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(tokio::time::Instant::now() < end, "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// [6.2-B, L1] Nothing is served for a unit, nor its row looked at, until
/// its start returned; from then on its streams are; a unit whose row is
/// closed without its place being taken away (a stop the Hub saw fail) is
/// let go, not looked for again for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_units_streams_are_served_from_its_start_on_and_not_once_it_is_lost() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let space = SpaceId::new();
    let spec = f.harness.spec_in(space, &[]);
    let id = spec.instance_id.clone();
    b.hub_socket_dir(space, &id).await.unwrap();
    assert!(b.hub_socket_relays().contains(&id));
    assert!(
        !b.hub_socket_relays().begun(&id),
        "nothing of a unit about to start is looked at before its start returns"
    );
    let instance = b.start(spec).await.unwrap();
    assert!(b.hub_socket_relays().serving(&id), "served once started");
    wait_ready(&b, &instance, READY).await;
    assert!(
        through_the_socket(&b, &id, "")
            .await
            .contains(&format!("pinned={id}"))
    );
    // Stopped beside the Hub socket's own bookkeeping: its place is kept.
    b.stop(&instance, Duration::from_secs(5)).await.unwrap();
    assert!(b.hub_socket_relays().contains(&id));
    until("a lost unit is no longer served", || {
        !b.hub_socket_relays().serving(&id)
    })
    .await;
    assert_eq!(
        recorder.lost(),
        vec![id.clone()],
        "the server is told, so that it lets go of the unit's context"
    );
}

/// A run that asks its Hub socket for `POST /v1/space/runs`, with a header
/// naming `claimed`, and prints what it was answered.
fn asking_run(f: &Fixture, claimed: &InstanceId) -> openseat_types::spec::RunSpec {
    let mut spec = f.harness.run_spec("exec /usr/bin/python3 -c \"$ASK\"");
    let ask = format!(
        r#"import os, socket
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["OPENSEAT_HUB_SOCKET"])
s.sendall(b"POST /v1/space/runs HTTP/1.1\r\nHost: hub\r\nX-Openseat-Instance: {claimed}\r\n\r\n")
got = b""
while True:
    b = s.recv(4096)
    if not b:
        break
    got += b
print("answer:", got.decode())
"#
    );
    spec.env.insert("ASK".to_owned(), ask);
    spec
}

/// [6.2-B, M1; stage 2b §5: every instance has a Hub socket, a run's
/// included] Two runs, each given a relayed place: each run's pod has the
/// socket, and what it asks is served for its own run, never for the other
/// run its request names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_runs_pod_has_its_hub_socket_and_is_served_as_its_own_run() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let other = InstanceId::new();
    let first = asking_run(&f, &other);
    let second = asking_run(&f, &first.instance_id);
    let mut runs: Vec<RunRef> = Vec::new();
    for spec in [first, second] {
        assert_eq!(
            b.hub_socket_dir(spec.space_id, &spec.instance_id)
                .await
                .unwrap(),
            HubSocketPlace::Relayed
        );
        runs.push(b.start_run(spec).await.expect("the run starts"));
    }
    for run in &runs {
        let status = wait_ended(&b, run, Duration::from_secs(60)).await;
        let log = std::fs::read_to_string(openseat_exec::runs::run_log(&f.layout, run.run_id))
            .unwrap_or_default();
        assert_eq!(
            status,
            RunStatus::Ended {
                end: RunEnd::Success,
                exit_code: Some(0)
            },
            "log: {log}"
        );
        assert!(
            log.contains(&format!("pinned={}", run.instance_id)),
            "the run is answered as itself: {log}"
        );
    }
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    for run in &runs {
        let (_, request) = seen
            .iter()
            .find(|(pinned, _)| *pinned == run.instance_id)
            .expect("each run served as itself");
        assert!(String::from_utf8_lossy(request).starts_with("POST /v1/space/runs "));
    }
    for run in &runs {
        b.finish_run(run, false).await.unwrap();
        b.remove_run(run).await.unwrap();
        assert!(!b.hub_socket_relays().contains(&run.instance_id));
    }
}

/// [6.2-B, second review M-1] A run that goes on across a restart of the
/// Hub keeps its Hub socket. The new Hub, in the order its start takes,
/// lists the units with a Hub socket before it takes up the runs (which
/// is when a run's row is taken back): the run is among them, and what it
/// asks after the restart is served as its own run, not parked with no
/// taker until it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_that_goes_on_across_a_restart_keeps_its_hub_socket() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = kind(&f, &entry);
    let spec = late_asking_run(&f, 4);
    let (id, space) = (spec.instance_id.clone(), spec.space_id);
    b.hub_socket_dir(space, &id).await.unwrap();
    let run = b.start_run(spec).await.expect("the run starts");
    drop(b);

    let again = kind(&f, &entry);
    // The adoption first: the units listed are given their place again.
    let listed = again.hub_socket_dirs().await.unwrap();
    assert!(
        listed.contains(&id),
        "the running run is listed before its row is taken back: {listed:?}"
    );
    for unit in &listed {
        again.hub_socket_dir(space, unit).await.unwrap();
    }
    // Then the runs are taken up.
    let status = wait_ended(&again, &run, Duration::from_secs(60)).await;
    let log = std::fs::read_to_string(openseat_exec::runs::run_log(&f.layout, run.run_id))
        .unwrap_or_default();
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        },
        "log: {log}"
    );
    assert!(
        log.contains(&format!("pinned={id}")),
        "the run is answered as itself after the restart: {log}"
    );
    assert_eq!(recorder.seen().len(), 1);
    again.finish_run(&run, false).await.unwrap();
    again.remove_run(&run).await.unwrap();
}

/// A run that waits `wait` seconds, then asks its Hub socket for its space
/// once and prints what it was answered; an answer that never comes ends
/// it with a timeout instead of hanging the test.
fn late_asking_run(f: &Fixture, wait: u32) -> openseat_types::spec::RunSpec {
    let mut spec = f
        .harness
        .run_spec(&format!("sleep {wait}; exec /usr/bin/python3 -c \"$ASK\""));
    let ask = r#"import os, socket
s = socket.socket(socket.AF_UNIX)
s.settimeout(15)
s.connect(os.environ["OPENSEAT_HUB_SOCKET"])
s.sendall(b"GET /v1/space HTTP/1.1\r\nHost: hub\r\n\r\n")
got = b""
try:
    while True:
        b = s.recv(4096)
        if not b:
            break
        got += b
except socket.timeout:
    print("no answer")
print("answer:", got.decode())
"#;
    spec.env.insert("ASK".to_owned(), ask.to_owned());
    spec
}

/// Holders for which the members `gone` are gone and every other lives.
/// Once armed, the first two that ask meet before either is answered:
/// two lookups of one row then both read it before either takes it.
struct Meeting {
    gone: Vec<&'static str>,
    armed: std::sync::atomic::AtomicBool,
    met: std::sync::atomic::AtomicUsize,
    barrier: tokio::sync::Barrier,
}

impl Meeting {
    fn new(gone: &[&'static str]) -> Arc<Meeting> {
        Arc::new(Meeting {
            gone: gone.to_vec(),
            armed: std::sync::atomic::AtomicBool::new(false),
            met: std::sync::atomic::AtomicUsize::new(0),
            barrier: tokio::sync::Barrier::new(2),
        })
    }

    fn arm(&self) {
        self.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl openseat_exec::remote::records::Holders for Meeting {
    fn is_gone<'a>(&'a self, member_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            use std::sync::atomic::Ordering;
            if self.armed.load(Ordering::SeqCst) && self.met.fetch_add(1, Ordering::SeqCst) < 2 {
                let _ = tokio::time::timeout(Duration::from_secs(5), self.barrier.wait()).await;
            }
            self.gone.contains(&member_id)
        })
    }
}

/// The run's log once it ended with 0, and that it was answered as itself.
async fn ended_answered(f: &Fixture, b: &KubernetesBackend, run: &RunRef) {
    let status = wait_ended(b, run, Duration::from_secs(60)).await;
    let log = std::fs::read_to_string(openseat_exec::runs::run_log(&f.layout, run.run_id))
        .unwrap_or_default();
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        },
        "log: {log}"
    );
    assert!(
        log.contains(&format!("pinned={}", run.instance_id)),
        "the run is answered as itself: {log}"
    );
}

/// [6.2-B, third review M1] Two lookups in one process of a run's row
/// that an earlier holder left race to take it: the one whose take finds
/// the row taken already reads it again and finds it its own, not lost.
/// And the run's Hub socket is served once the row is taken, though the
/// adoption did not begin it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_lookups_that_race_to_take_a_runs_row_both_find_it_held() {
    let f = fixture!();
    let (entry, recorder) = (HubSocketEntry::default(), Recorder::default());
    entry.set(Arc::new(recorder.clone()));
    let b = f
        .kind_with(|c| c.member_id = "a".to_owned())
        .with_hub_sockets(entry.clone());
    let spec = late_asking_run(&f, 5);
    let (id, space) = (spec.instance_id.clone(), spec.space_id);
    b.hub_socket_dir(space, &id).await.unwrap();
    let run = b.start_run(spec).await.expect("the run starts");
    drop(b);

    let holders = Meeting::new(&["a"]);
    let again = f
        .kind_built_held(Default::default(), holders.clone(), |c| {
            c.member_id = "b".to_owned()
        })
        .with_hub_sockets(entry.clone());
    let listed = again.hub_socket_dirs().await.unwrap();
    assert!(listed.contains(&id), "{listed:?}");
    again.hub_socket_dir(space, &id).await.unwrap();
    assert!(
        !again.hub_socket_relays().begun(&id),
        "a run's row that is not held yet is not looked up by its socket's server"
    );
    holders.arm();
    let (one, two) = tokio::join!(again.run_status(&run), again.run_status(&run));
    assert!(
        matches!(one, Ok(RunStatus::Running)) && matches!(two, Ok(RunStatus::Running)),
        "both lookups find the run: {one:?}, {two:?}"
    );
    assert!(again.hub_socket_relays().begun(&id), "begun once taken");
    ended_answered(&f, &again, &run).await;
    again.finish_run(&run, false).await.unwrap();
    again.remove_run(&run).await.unwrap();
}

/// [6.2-B, third review M2; C74, C75] Two members on two nodes. A run of
/// the member `a`, which is gone, is adopted by `b`, a live member of
/// another node, as its listing names it; `a2`, the member that succeeded
/// `a` on its node, takes the run up. The run's row is `a2`'s, and its
/// Hub socket is served by `a2`, never by `b`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_is_served_by_the_member_that_takes_it_up_not_by_another_nodes() {
    let f = fixture!();
    let (entry_a, recorder_a) = (HubSocketEntry::default(), Recorder::default());
    entry_a.set(Arc::new(recorder_a.clone()));
    let a = f
        .kind_with(|c| c.member_id = "a".to_owned())
        .with_hub_sockets(entry_a.clone());
    let spec = late_asking_run(&f, 5);
    let (id, space) = (spec.instance_id.clone(), spec.space_id);
    a.hub_socket_dir(space, &id).await.unwrap();
    let run = a.start_run(spec).await.expect("the run starts");
    drop(a);

    // `b`, of another node: its adoption lists the run (its holder is
    // gone) and gives it its place, as the Hub's adoption does.
    let (entry_b, recorder_b) = (HubSocketEntry::default(), Recorder::default());
    entry_b.set(Arc::new(recorder_b.clone()));
    let b = f
        .kind_built_held(Default::default(), Meeting::new(&["a"]), |c| {
            c.member_id = "b".to_owned()
        })
        .with_hub_sockets(entry_b.clone());
    for unit in b.hub_socket_dirs().await.unwrap() {
        b.hub_socket_dir(space, &unit).await.unwrap();
    }
    // `a2` takes the run up.
    let (entry_a2, recorder_a2) = (HubSocketEntry::default(), Recorder::default());
    entry_a2.set(Arc::new(recorder_a2.clone()));
    let a2 = f
        .kind_built_held(Default::default(), Meeting::new(&["a"]), |c| {
            c.member_id = "a2".to_owned()
        })
        .with_hub_sockets(entry_a2.clone());
    for unit in a2.hub_socket_dirs().await.unwrap() {
        a2.hub_socket_dir(space, &unit).await.unwrap();
    }
    assert!(
        matches!(a2.run_status(&run).await, Ok(RunStatus::Running)),
        "the member that takes the run up holds it"
    );
    ended_answered(&f, &a2, &run).await;
    assert!(
        !b.hub_socket_relays().begun(&id),
        "`b` never serves the run"
    );
    assert!(recorder_b.seen().is_empty());
    assert_eq!(recorder_a2.seen().len(), 1);
    assert!(recorder_a.seen().is_empty());
    a2.finish_run(&run, false).await.unwrap();
    a2.remove_run(&run).await.unwrap();
}
