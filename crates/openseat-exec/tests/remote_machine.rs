//! The remote kind's machine against the host-pod cluster: the Hub's side
//! of the agent (stage 6, piece 6.1-B): epochs and adoption, the first
//! contact and the pinned fingerprint, refusals and their back-off,
//! renewal of connections, a stop that is not acknowledged, a crash
//! between each step of §6, the cluster's faults, and the rotation.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, InstanceRef, ProbeResult};
use openseat_exec::conformance::{ready_check, wait_ready};
use openseat_exec::remote::authority::{AuthorityKey, AuthoritySet, HubCertSpec};
use openseat_exec::remote::cluster::pod_name;
use openseat_exec::remote::link::{AgentLink, LinkError, LinkParams, backoff};
use openseat_exec::remote::machine::{CrashPoint, reason};
use openseat_exec::remote::records::RemoteRecords;
use openseat_exec::remote::rotation::{
    AuthorityStore, Options, Rotation, RotationError, unconfirmed_connection, unconfirmed_trust,
};
use openseat_types::id::InstanceId;
use openseat_types::remote::{RemoteInstance, RemoteState};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "support/host_pod.rs"]
mod fixture;
use fixture::{Fixture, INSTALLATION};

const READY: Duration = Duration::from_secs(20);

async fn until<F, Fut>(limit: Duration, what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let end = Instant::now() + limit;
    loop {
        if f().await {
            return;
        }
        assert!(
            Instant::now() < end,
            "did not happen within {limit:?}: {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn started(f: &Fixture, b: &impl Backend) -> InstanceRef {
    let i = b.start(f.harness.spec(&[])).await.expect("start");
    wait_ready(b, &i, READY).await;
    i
}

fn row_of(f: &Fixture, id: &InstanceId) -> RemoteInstance {
    f.records
        .rows()
        .into_iter()
        .find(|r| r.id == *id)
        .expect("a row")
}

fn open_rows(f: &Fixture) -> Vec<RemoteInstance> {
    f.records
        .rows()
        .into_iter()
        .filter(|r| r.state != RemoteState::Closed)
        .collect()
}

// ----- the schedule of C52 ------------------------------------------------

#[test]
fn the_wait_after_a_refusal_is_5_seconds_doubled_up_to_5_minutes() {
    let (base, max) = (Duration::from_secs(5), Duration::from_secs(300));
    let waits: Vec<u64> = (1..=9).map(|n| backoff(base, max, n).as_secs()).collect();
    assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300, 300]);
    assert_eq!(backoff(base, max, 0).as_secs(), 5);
    assert_eq!(backoff(base, max, 1000).as_secs(), 300);
}

// ----- epochs and adoption --------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_higher_epoch_takes_the_instance_and_the_earlier_client_is_refused() {
    let f = fixture!();
    let a = f.backend();
    let i = started(&f, &a).await;
    let first = row_of(&f, &i.instance_id);
    let a_epoch = a.remote().epoch().await.unwrap();
    assert_eq!(first.owner_epoch, a_epoch);

    let b = f.backend();
    let listed = b.list().await.unwrap();
    assert!(listed.iter().any(|l| l.instance == i));
    wait_ready(&b, &i, READY).await;
    let taken = row_of(&f, &i.instance_id);
    assert!(
        taken.owner_epoch > a_epoch,
        "the epoch rose with the holder"
    );
    assert_eq!(taken.member_id, b.remote().config().member_id);

    // The earlier client no longer holds it...
    assert!(!a.probe(&i, &ready_check()).await.passed());
    // ...and the agent itself refuses its epoch.
    let creds = f.authorities.get();
    let identity = Arc::new(
        creds
            .signing()
            .issue(&HubCertSpec {
                member: first.member_id.clone(),
                installation: INSTALLATION.to_owned(),
                life: Duration::from_secs(3600),
            })
            .unwrap(),
    );
    let mut p = LinkParams::new(
        taken.address.as_deref().unwrap().parse().unwrap(),
        identity,
        i.instance_id.as_str(),
        a_epoch as u64,
    );
    p.pin = taken.cert_fingerprint.clone();
    match AgentLink::connect(p).await {
        Err(LinkError::Agent { code, .. }) => assert_eq!(code, "agent.epoch_lower"),
        other => panic!("the earlier epoch must be refused: {:?}", other.map(|_| ())),
    }
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_database_restored_over_a_newer_one_is_accepted_by_surviving_agents() {
    let f = fixture!();
    let a = f.backend();
    let i = started(&f, &a).await;
    let live = row_of(&f, &i.instance_id);
    drop(a);
    // The database as it was before: the row with an epoch far below the
    // agent's.
    let mut old = live.clone();
    old.owner_epoch = 1;
    old.member_id = "gone-member".to_owned();
    let restored = Arc::new(openseat_exec::remote::records::MemRecords::from_rows(vec![
        old,
    ]));
    let b = f.backend_over(
        restored.clone(),
        Arc::new(openseat_exec::remote::records::OnlyMember),
        |_| {},
    );
    let listed = b.list().await.unwrap();
    assert!(listed.iter().any(|l| l.instance == i));
    wait_ready(&b, &i, READY).await;
    let row = restored.get(&i.instance_id).await.unwrap().unwrap();
    assert!(
        row.owner_epoch > live.owner_epoch,
        "the restarted Hub's epoch is above the agent's: {} against {}",
        row.owner_epoch,
        live.owner_epoch
    );
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

// ----- the first contact, the pin -------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_fingerprint_is_recorded_after_the_first_answer_and_is_the_only_one_accepted() {
    let f = fixture!();
    let b = f.backend();
    let i = started(&f, &b).await;
    let row = row_of(&f, &i.instance_id);
    let fp = row.cert_fingerprint.clone().expect("recorded");
    assert_eq!(
        row.authority.as_deref(),
        Some(f.authorities.get().signing().fingerprint())
    );
    let identity = Arc::new(
        f.authorities
            .get()
            .signing()
            .issue(&HubCertSpec {
                member: "member-9".to_owned(),
                installation: INSTALLATION.to_owned(),
                life: Duration::from_secs(3600),
            })
            .unwrap(),
    );
    let addr = row.address.as_deref().unwrap().parse().unwrap();
    // Another fingerprint pinned: not the agent expected.
    let mut p = LinkParams::new(addr, identity.clone(), i.instance_id.as_str(), u64::MAX / 2);
    p.pin = Some("0".repeat(fp.len()));
    assert!(matches!(
        AgentLink::connect(p).await,
        Err(LinkError::Identity(_))
    ));
    // Another instance named.
    let p = LinkParams::new(addr, identity.clone(), "someoneelse12", u64::MAX / 2);
    assert!(matches!(
        AgentLink::connect(p).await,
        Err(LinkError::Identity(_))
    ));
    // A one-time value that is not the agent's.
    let mut p = LinkParams::new(addr, identity, i.instance_id.as_str(), u64::MAX / 2);
    p.nonce = Some("not-the-nonce".to_owned());
    assert!(matches!(
        AgentLink::connect(p).await,
        Err(LinkError::Identity(_))
    ));
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

// ----- refusals and their back-off ------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_connection_is_retried_after_a_wait_that_doubles_and_a_success_resets_it() {
    let f = fixture!();
    let b = f.backend_with(|c| {
        c.backoff_base = Duration::from_millis(100);
        c.backoff_max = Duration::from_millis(800);
        c.reconcile_every = Duration::from_millis(100);
    });
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    let original = f.authorities.get();
    // The Hub now signs with an authority the agent does not trust: its
    // certificate is refused after the handshake.
    let other = AuthorityKey::generate("an authority the agent lacks").unwrap();
    f.authorities.set(AuthoritySet::single(other));
    b.remote().nudge();
    let mut at = Vec::new();
    let start = Instant::now();
    let mut seen = 0;
    while seen < 4 && start.elapsed() < Duration::from_secs(10) {
        let st = b.remote().link_status(&id).unwrap();
        if st.refusals > seen {
            seen = st.refusals;
            at.push(Instant::now());
            let why = st.last_error.clone().unwrap_or_default();
            assert!(why.contains("refused by the agent"), "{why}");
            assert!(
                st.retry_in.is_some(),
                "the instance is said to be unreachable meanwhile"
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(seen >= 4, "refusals counted: {seen}");
    // 100 ms, then 200 ms, then 400 ms between the first and the fourth.
    let gap = at[3] - at[0];
    assert!(
        gap >= Duration::from_millis(650),
        "the waits doubled: {gap:?}"
    );
    assert!(gap < Duration::from_millis(3000), "and are capped: {gap:?}");
    // The old connection serves meanwhile.
    assert!(b.probe(&i, &ready_check()).await.passed());
    // The Hub signs with the right authority again: the next attempt
    // succeeds and the wait starts over.
    f.authorities.set(original);
    b.remote().nudge();
    until(Duration::from_secs(5), "accepted again", || async {
        let st = b.remote().link_status(&id).unwrap();
        st.refusals == 0 && st.connected && st.retry_in.is_none()
    })
    .await;
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

// ----- renewal ----------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_is_replaced_at_two_thirds_of_its_certificates_life_and_new_exchanges_go_to_the_new_one()
 {
    let mut f = fixture!();
    f.life = Duration::from_secs(6);
    let b = f.backend_with(|c| c.reconcile_every = Duration::from_millis(100));
    let started_at = Instant::now();
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    assert_eq!(b.remote().link_status(&id).unwrap().generation, 1);
    // An exchange on the first connection, held open.
    let mut held = b.connect(&i).await.expect("a stream");
    until(Duration::from_secs(6), "a second connection", || async {
        b.remote().link_status(&id).unwrap().generation >= 2
    })
    .await;
    let renewed = started_at.elapsed();
    assert!(
        renewed < Duration::from_secs(6),
        "replaced before the first certificate expires: {renewed:?}"
    );
    // The old connection stays while an exchange is open on it.
    assert_eq!(b.remote().link_status(&id).unwrap().open_connections, 2);
    // A new exchange goes to the new connection: it serves, and when the
    // old exchange ends, the old connection closes with the new one's still
    // in use.
    let mut fresh = b.connect(&i).await.expect("a stream");
    held.shutdown().await.ok();
    drop(held);
    until(
        Duration::from_secs(3),
        "the old connection closed",
        || async { b.remote().link_status(&id).unwrap().open_connections == 1 },
    )
    .await;
    fresh
        .write_all(b"GET / HTTP/1.0\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut text = String::new();
    fresh.read_to_string(&mut text).await.unwrap();
    assert!(
        text.starts_with("HTTP/1.0 200") || text.starts_with("HTTP/1.1 200"),
        "{text}"
    );
    // Past the first certificate's end the instance is still served.
    tokio::time::sleep(
        Duration::from_secs(6).saturating_sub(started_at.elapsed()) + Duration::from_millis(500),
    )
    .await;
    assert!(b.probe(&i, &ready_check()).await.passed());
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// C28 holds at every later connection, not only the first: a container
/// added to a pod that runs is seen when the connection is renewed, and
/// the pod is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_that_was_changed_while_it_ran_is_deleted_at_the_next_connection() {
    let mut f = fixture!();
    f.life = Duration::from_secs(3);
    let b = f.backend_with(|c| c.reconcile_every = Duration::from_millis(100));
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    f.cluster
        .inject_container(&pod_name(id.as_str()), "debugger");
    until(Duration::from_secs(10), "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    let row = row_of(&f, &id);
    assert!(
        row.reason
            .as_deref()
            .is_some_and(|r| r.starts_with(reason::POD_MUTATED)),
        "{:?}",
        row.reason
    );
    assert!(f.cluster.pods().is_empty());
}

// ----- stop ---------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_that_is_not_acknowledged_in_the_grace_plus_the_extra_ends_in_a_deleted_pod() {
    let f = fixture!();
    let b = f.backend_with(|c| c.stop_extra = Duration::from_millis(400));
    let i = started(&f, &b).await;
    let name = pod_name(i.instance_id.as_str());
    f.cluster.pause_agent(&name);
    let t = Instant::now();
    b.stop(&i, Duration::from_millis(300)).await.expect("stop");
    let took = t.elapsed();
    assert!(
        took >= Duration::from_millis(600),
        "waited the grace and the extra: {took:?}"
    );
    assert!(took < Duration::from_secs(8), "{took:?}");
    assert!(f.cluster.pods().is_empty(), "the pod is deleted");
    let row = row_of(&f, &i.instance_id);
    assert_eq!(row.state, RemoteState::Closed);
    assert_eq!(row.reason.as_deref(), Some(reason::STOPPED));
}

// ----- the cluster's faults ---------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_whose_answer_is_lost_ends_in_one_pod_and_one_row() {
    let f = fixture!();
    let b = f.backend();
    let mut faults = f.cluster.faults();
    faults.lose_next_create_answer = true;
    f.cluster.set_faults(faults);
    let i = started(&f, &b).await;
    assert_eq!(f.cluster.pods().len(), 1);
    assert_eq!(f.records.rows().len(), 1);
    assert_eq!(row_of(&f, &i.instance_id).state, RemoteState::Ready);
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_pod_closes_its_row_with_the_clusters_reason() {
    let f = fixture!();
    let b = f.backend();
    let mut faults = f.cluster.faults();
    faults.refuse_creates = Some("violates the pod security level".to_owned());
    f.cluster.set_faults(faults);
    let err = b.start(f.harness.spec(&[])).await.expect_err("refused");
    assert!(err.to_string().contains(reason::FORBIDDEN), "{err}");
    let rows = f.records.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, RemoteState::Closed);
    assert_eq!(rows[0].reason.as_deref(), Some(reason::FORBIDDEN));
    assert!(f.cluster.pods().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_that_differs_from_the_plan_is_deleted_before_anything_secret_is_sent() {
    let f = fixture!();
    let b = f.backend();
    let mut faults = f.cluster.faults();
    faults.mutate_shape = true;
    f.cluster.set_faults(faults);
    let err = b.start(f.harness.spec(&[])).await.expect_err("mutated");
    assert!(err.to_string().contains(reason::POD_MUTATED), "{err}");
    assert!(f.cluster.pods().is_empty());
    let rows = f.records.rows();
    assert_eq!(rows[0].reason.as_deref(), Some(reason::POD_MUTATED));
    // The agent never saw a connection of the Hub: no fingerprint.
    assert!(rows[0].cert_fingerprint.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_that_cannot_be_placed_ends_as_no_capacity_after_the_timeout() {
    let f = fixture!();
    let b = f.backend_with(|c| c.startup_timeout = Duration::from_millis(300));
    let mut faults = f.cluster.faults();
    faults.unschedulable = Some("0/3 nodes are available".to_owned());
    f.cluster.set_faults(faults);
    let err = b.start(f.harness.spec(&[])).await.expect_err("pending");
    assert!(err.to_string().contains(reason::NO_CAPACITY), "{err}");
    assert!(f.cluster.pods().is_empty());
    assert_eq!(
        f.records.rows()[0].reason.as_deref(),
        Some(reason::NO_CAPACITY)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreachable_api_or_a_cut_list_closes_and_deletes_nothing() {
    let f = fixture!();
    let a = f.backend();
    let i = started(&f, &a).await;
    // A pod whose row is gone, and a row whose pod is gone.
    let j = started(&f, &a).await;
    f.records.forget(&i.instance_id);
    f.cluster.vanish(&pod_name(j.instance_id.as_str()));
    let b = f.backend_with(|c| {
        c.no_pod_grace = Duration::ZERO;
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(100);
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    for faults in [
        openseat_exec::host_pod::Faults {
            incomplete_lists: true,
            ..Default::default()
        },
        openseat_exec::host_pod::Faults {
            unavailable: true,
            ..Default::default()
        },
    ] {
        f.cluster.set_faults(faults);
        b.remote().settle().await.ok();
        tokio::time::sleep(Duration::from_millis(150)).await;
        b.remote().settle().await.ok();
    }
    f.cluster.set_faults(Default::default());
    assert_eq!(
        f.cluster.pods().len(),
        1,
        "the pod with no row is still there"
    );
    assert_eq!(
        row_of(&f, &j.instance_id).state,
        RemoteState::Ready,
        "the row with no pod is open"
    );
    // Complete lists: the row with no pod is closed at once, the pod with
    // no row only after a second list some time later.
    b.remote().settle().await.unwrap();
    assert_eq!(row_of(&f, &j.instance_id).state, RemoteState::Closed);
    assert_eq!(f.cluster.pods().len(), 1, "one list is not enough");
    tokio::time::sleep(Duration::from_millis(150)).await;
    b.remote().settle().await.unwrap();
    assert!(f.cluster.pods().is_empty(), "two lists name it an orphan");
}

// ----- a crash between each step of §6 --------------------------------------------------

async fn recover_and_check(f: &Fixture, id: &InstanceId, expect_open: Option<bool>) {
    let b = f.backend_with(|c| {
        c.no_pod_grace = Duration::ZERO;
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(50);
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    for _ in 0..3 {
        b.remote().settle().await.expect("settle");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    let pods = f.cluster.pods();
    let rows: Vec<_> = f
        .records
        .rows()
        .into_iter()
        .filter(|r| r.id == *id)
        .collect();
    assert!(pods.len() <= 1, "at most one pod: {}", pods.len());
    assert_eq!(rows.len(), 1, "exactly one row");
    let open = rows[0].state != RemoteState::Closed;
    assert_eq!(
        open,
        pods.len() == 1,
        "the row is open exactly when its pod is there: {:?}",
        rows[0].state
    );
    if let Some(want) = expect_open {
        assert_eq!(open, want, "{:?}", rows[0].state);
    }
    if open {
        let i = InstanceRef::new(id.clone());
        b.stop(&i, Duration::from_secs(2)).await.expect("stop");
        assert!(f.cluster.pods().is_empty());
    }
    let row = row_of(f, id);
    assert_eq!(row.state, RemoteState::Closed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_between_each_step_of_a_start_ends_in_one_pod_and_one_row() {
    for point in [
        CrashPoint::AfterInsert,
        CrashPoint::AfterAsked,
        CrashPoint::AfterCreate,
        CrashPoint::AfterPodRecorded,
        CrashPoint::AfterConnect,
        CrashPoint::AfterEnv,
    ] {
        let f = fixture!();
        let a = f.backend();
        a.remote().crash_at(Some(point));
        let spec = f.harness.spec(&[]);
        let id = spec.instance_id.clone();
        let err = a.start(spec).await.expect_err("the Hub stopped");
        assert!(err.to_string().contains("stopped at"), "{point:?}: {err}");
        drop(a);
        recover_and_check(&f, &id, None).await;
        // The shape of what was left, point by point.
        println!("{point:?} recovered");
    }
}

/// The environment is in the memory of the Hub that starts an instance
/// and nowhere else. A Hub that finds the pod with its agent accepted and
/// no environment handed over cannot give it one: the pod is deleted and
/// the row says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_whose_hub_died_before_the_environment_is_ended_as_interrupted() {
    let f = fixture!();
    let a = f.backend();
    a.remote().crash_at(Some(CrashPoint::AfterConnect));
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    a.start(spec).await.expect_err("the Hub stopped");
    drop(a);
    assert_eq!(f.cluster.pods().len(), 1);
    assert_eq!(row_of(&f, &id).state, RemoteState::Starting);
    let b = f.backend();
    b.remote().settle().await.unwrap();
    until(READY, "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    let row = row_of(&f, &id);
    assert!(
        row.reason
            .as_deref()
            .is_some_and(|r| r.starts_with(reason::START_INTERRUPTED)),
        "{:?}",
        row.reason
    );
    assert!(f.cluster.pods().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_between_each_step_of_a_stop_ends_in_no_pod_and_a_closed_row() {
    for point in [
        CrashPoint::AfterStopping,
        CrashPoint::AfterAgentStop,
        CrashPoint::AfterExitStored,
        CrashPoint::AfterDelete,
    ] {
        let f = fixture!();
        let a = f.backend();
        let i = started(&f, &a).await;
        a.remote().crash_at(Some(point));
        let err = a
            .stop(&i, Duration::from_secs(2))
            .await
            .expect_err("the Hub stopped");
        assert!(err.to_string().contains("stopped at"), "{point:?}: {err}");
        drop(a);
        recover_and_check(&f, &i.instance_id, Some(false)).await;
    }
}

// ----- the rotation ----------------------------------------------------------------------

#[derive(Default)]
struct MemStore(Mutex<Vec<usize>>);

impl AuthorityStore for MemStore {
    fn save(&self, set: &AuthoritySet) -> Result<(), String> {
        self.0.lock().unwrap().push(set.entries().len());
        Ok(())
    }
}

fn rotating(f: &Fixture) -> openseat_exec::host_pod::HostPodBackend {
    f.backend_with(|c| {
        c.request_timeout = Duration::from_millis(500);
        c.reconcile_every = Duration::from_millis(100);
    })
}

async fn old_authority_is_refused(f: &Fixture, id: &InstanceId, old: &AuthorityKey) {
    let row = row_of(f, id);
    let identity = Arc::new(
        old.issue(&HubCertSpec {
            member: row.member_id.clone(),
            installation: INSTALLATION.to_owned(),
            life: Duration::from_secs(3600),
        })
        .unwrap(),
    );
    let mut p = LinkParams::new(
        row.address.as_deref().unwrap().parse().unwrap(),
        identity,
        id.as_str(),
        u64::MAX / 4,
    );
    p.pin = row.cert_fingerprint.clone();
    match AgentLink::connect(p).await {
        Err(LinkError::Refused(_)) => {}
        other => panic!(
            "the dropped authority must be refused: {:?}",
            other.map(|_| ())
        ),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_three_steps_rotate_the_authority_while_agents_run() {
    let f = fixture!();
    let b = rotating(&f);
    let i = started(&f, &b).await;
    let j = started(&f, &b).await;
    let old = f.authorities.get().signing().clone();
    let store = MemStore::default();
    let rot = Rotation {
        remote: b.remote(),
        store: &store,
        wait: Duration::from_millis(1500),
    };

    let one = rot.step1().await.expect("step 1");
    assert_eq!(one.confirmed.len(), 2);
    assert!(one.unanswered.is_empty());
    let new = one.authority.clone();
    assert_ne!(new, old.fingerprint());
    for r in open_rows(&f) {
        assert!(r.trusted.contains(&new) && r.trusted.contains(&old.fingerprint().to_owned()));
    }
    // Still signing with the old one.
    assert_eq!(
        f.authorities.get().signing().fingerprint(),
        old.fingerprint()
    );

    // A held exchange on a connection of the old authority.
    let mut held = b.connect(&i).await.expect("a stream");

    let two = rot.step2(Options::default()).await.expect("step 2");
    assert_eq!(two.authority, new);
    assert_eq!(f.authorities.get().signing().fingerprint(), new);
    until(
        Duration::from_secs(5),
        "connections under the new authority",
        || async { unconfirmed_connection(&open_rows(&f), &new).is_empty() },
    )
    .await;

    // Step 3 would end the held exchange: refused without --now.
    match rot.step3(Options::default()).await {
        Err(RotationError::ExchangesOpen(n)) => assert_eq!(n, 1),
        other => panic!("{:?}", other.map(|_| ())),
    }
    let three = rot
        .step3(Options {
            now: true,
            ..Options::default()
        })
        .await
        .expect("step 3");
    assert_eq!(three.ended_exchanges, 1);
    assert_eq!(f.authorities.get().entries().len(), 1);
    let mut buf = [0u8; 8];
    let ended = tokio::time::timeout(Duration::from_secs(5), held.read(&mut buf)).await;
    assert!(
        matches!(ended, Ok(Ok(0) | Err(_))),
        "the exchange ended: {ended:?}"
    );
    for id in [&i.instance_id, &j.instance_id] {
        until(
            Duration::from_secs(5),
            "the old authority dropped",
            || async { row_of(&f, id).trusted == vec![new.clone()] },
        )
        .await;
        old_authority_is_refused(&f, id, &old).await;
    }
    // Served meanwhile and after.
    assert!(b.probe(&i, &ready_check()).await.passed());
    assert!(b.probe(&j, &ready_check()).await.passed());
    assert_eq!(*store.0.lock().unwrap(), vec![2, 2, 1]);
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
    b.stop(&j, Duration::from_secs(5)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn step_2_is_refused_while_an_instance_has_not_confirmed_and_replace_deletes_its_pod() {
    let f = fixture!();
    let b = rotating(&f);
    let i = started(&f, &b).await;
    let j = started(&f, &b).await;
    f.cluster.pause_agent(&pod_name(j.instance_id.as_str()));
    let store = MemStore::default();
    let rot = Rotation {
        remote: b.remote(),
        store: &store,
        wait: Duration::from_millis(1000),
    };
    let one = rot.step1().await.expect("step 1");
    assert_eq!(one.unanswered, vec![j.instance_id.clone()]);
    let rows = open_rows(&f);
    assert_eq!(
        unconfirmed_trust(&rows, &one.authority),
        vec![j.instance_id.clone()]
    );
    match rot.step2(Options::default()).await {
        Err(RotationError::Unconfirmed { step: 2, instances }) => {
            assert_eq!(instances, vec![j.instance_id.clone()]);
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
    // Nothing changed: the old authority still signs.
    assert_ne!(f.authorities.get().signing().fingerprint(), one.authority);
    let two = rot
        .step2(Options {
            replace: true,
            ..Options::default()
        })
        .await
        .expect("step 2 with --replace");
    assert_eq!(two.replaced, vec![j.instance_id.clone()]);
    assert_eq!(f.cluster.pods().len(), 1);
    assert_eq!(row_of(&f, &j.instance_id).state, RemoteState::Closed);
    assert_eq!(f.authorities.get().signing().fingerprint(), one.authority);
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn step_3_is_refused_until_every_instance_has_a_connection_under_the_new_authority() {
    let f = fixture!();
    let b = rotating(&f);
    let i = started(&f, &b).await;
    let j = started(&f, &b).await;
    let store = MemStore::default();
    let rot = Rotation {
        remote: b.remote(),
        store: &store,
        wait: Duration::from_millis(1000),
    };
    rot.step1().await.expect("step 1");
    // The second instance's agent freezes before the Hub signs anew: it
    // confirmed the authority, but cannot take a connection under it.
    f.cluster.pause_agent(&pod_name(j.instance_id.as_str()));
    rot.step2(Options::default()).await.expect("step 2");
    match rot.step3(Options::default()).await {
        Err(RotationError::Unconfirmed { step: 3, instances }) => {
            assert_eq!(instances, vec![j.instance_id.clone()]);
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
    assert_eq!(
        f.authorities.get().entries().len(),
        2,
        "the old authority is kept"
    );
    let three = rot
        .step3(Options {
            replace: true,
            ..Options::default()
        })
        .await
        .expect("step 3 with --replace");
    assert_eq!(three.replaced, vec![j.instance_id.clone()]);
    assert_eq!(f.authorities.get().entries().len(), 1);
    assert_eq!(f.cluster.pods().len(), 1);
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compromised_runs_the_three_steps_at_once_with_replace_and_now() {
    let f = fixture!();
    let b = rotating(&f);
    let i = started(&f, &b).await;
    let j = started(&f, &b).await;
    let old = f.authorities.get().signing().clone();
    f.cluster.pause_agent(&pod_name(j.instance_id.as_str()));
    let held = b.connect(&i).await.expect("a stream");
    let store = MemStore::default();
    let rot = Rotation {
        remote: b.remote(),
        store: &store,
        wait: Duration::from_millis(1000),
    };
    let reports = rot.compromised().await.expect("compromised");
    assert_eq!(reports.len(), 3);
    assert_eq!(f.authorities.get().entries().len(), 1);
    assert_ne!(
        f.authorities.get().signing().fingerprint(),
        old.fingerprint()
    );
    assert_eq!(
        row_of(&f, &j.instance_id).state,
        RemoteState::Closed,
        "the one that did not confirm is replaced"
    );
    assert_eq!(f.cluster.pods().len(), 1);
    drop(held);
    until(
        Duration::from_secs(5),
        "the old authority dropped",
        || async {
            row_of(&f, &i.instance_id).trusted
                == vec![f.authorities.get().signing().fingerprint().to_owned()]
        },
    )
    .await;
    old_authority_is_refused(&f, &i.instance_id, &old).await;
    assert!(matches!(
        b.probe(&i, &ready_check()).await,
        ProbeResult::Passed
    ));
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}
