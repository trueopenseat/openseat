//! The remote kind's machine against the host-pod cluster: the Hub's side
//! of the agent (stage 6, piece 6.1-B): epochs and adoption, the first
//! contact and the pinned fingerprint, refusals and their back-off,
//! renewal of connections, a stop that is not acknowledged, a crash
//! between each step of §6, the cluster's faults, and the rotation.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, BoxFuture, InstanceRef, ProbeResult};
use openseat_exec::conformance::{ready_check, wait_ready};
use openseat_exec::remote::authority::{AuthorityKey, AuthoritySet, HubCertSpec};
use openseat_exec::remote::cluster::{PodFailure, Sent, pod_name};
use openseat_exec::remote::link::{AgentLink, LinkError, LinkParams, backoff, error_code};
use openseat_exec::remote::machine::{CrashPoint, RemoteConfig, RoomLimits, SweepGate, reason};
use openseat_exec::remote::records::{Holders, MemRecords, OnlyMember, RemoteRecords};
use openseat_exec::remote::rotation::{
    AuthorityStore, Options, Rotation, RotationError, not_only, unconfirmed_connection,
    unconfirmed_trust,
};
use openseat_types::error::{ErrorCode, Result as Stored};
use openseat_types::id::InstanceId;
use openseat_types::remote::{MemberPod, RemoteChange, RemoteInstance, RemoteState};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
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

/// The holders as a former Hub sees them while its successor lives: no
/// other member is gone, so it takes nothing back (6.3-A: a take goes
/// above the row's epoch, so a former Hub that took a live successor's
/// rows would win them back).
struct NoneGone;

impl Holders for NoneGone {
    fn is_gone<'a>(&'a self, _member_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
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
    let a = f.backend_over(Arc::new(f.records.clone()), Arc::new(NoneGone), |_| {});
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

/// [6.3-A, C67 (6)] A member whose process started before the holder that
/// is now gone has a lower epoch than the holder's rows: it still takes
/// them, above their epoch, and the agent accepts it. (Before, its take was
/// refused for good, and the instance was nobody's.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_started_before_the_gone_holder_takes_its_rows_above_their_epoch() {
    let f = fixture!();
    let early = f.backend();
    let early_epoch = early.remote().epoch().await.unwrap();
    let later = f.backend();
    let i = started(&f, &later).await;
    let was = row_of(&f, &i.instance_id);
    assert!(was.owner_epoch > early_epoch, "the later process's epoch");
    drop(later);

    let listed = early.list().await.unwrap();
    assert!(
        listed.iter().any(|l| l.instance == i),
        "the instance is the early member's now"
    );
    let taken = row_of(&f, &i.instance_id);
    assert_eq!(taken.member_id, early.remote().config().member_id);
    assert!(
        taken.owner_epoch > was.owner_epoch,
        "taken above the row's epoch: {} after {}",
        taken.owner_epoch,
        was.owner_epoch
    );
    assert!(early.remote().holds(&i.instance_id).await.unwrap());
    wait_ready(&early, &i, READY).await;
    early.stop(&i, Duration::from_secs(5)).await.unwrap();
    assert!(open_rows(&f).is_empty());
}

/// [6.3-A, C34] A gone member's pods are the placement's to keep or stop,
/// not whoever looks first: a live member of another node, whose
/// housekeeping and adoption read every row, takes none of them, even
/// though their holder is gone. Once the cleaning gave them to it, it takes
/// them, above their epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_member_of_another_node_takes_a_gone_members_rows_only_once_they_are_given_to_it() {
    let f = fixture!();
    let gone = f.backend();
    let i = started(&f, &gone).await;
    let was = row_of(&f, &i.instance_id);
    drop(gone);

    // Every other member is gone to it (`OnlyMember`).
    let other = f.backend_with(|c| c.owner_name = "hub-1".to_owned());
    assert!(other.list().await.unwrap().is_empty(), "nothing is its own");
    other.remote().settle().await.unwrap();
    assert!(other.remote().held_instances().await.unwrap().is_empty());
    assert!(!other.remote().holds(&i.instance_id).await.unwrap());
    assert!(!other.probe(&i, &ready_check()).await.passed());
    let now = row_of(&f, &i.instance_id);
    assert_eq!(
        (now.member_id.as_str(), now.owner_epoch),
        (was.member_id.as_str(), was.owner_epoch),
        "the row is as the gone member left it"
    );
    assert_eq!(f.cluster.pods().len(), 1, "and its pod runs on");

    // The cleaning gives it to the other member.
    let me = other.remote().config().member_id.clone();
    assert_eq!(f.records.reown_pods(&was.member_id, &me, "hub-1"), 1);
    let listed = other.list().await.unwrap();
    assert!(listed.iter().any(|l| l.instance == i));
    let taken = row_of(&f, &i.instance_id);
    assert_eq!(taken.member_id, me);
    assert!(taken.owner_epoch > was.owner_epoch);
    wait_ready(&other, &i, READY).await;
    other.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// [6.3-A, C37] Two Hub processes of one backend count its `max_instances`
/// from the rows of both: once the open rows of both reach it, a start in
/// either is refused with `node.at_capacity` and makes no pod and no row.
/// A row that closes gives its room back to whichever process starts next.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_backends_limit_counts_the_rows_of_every_hub_process() {
    let f = fixture!();
    let room = |c: &mut RemoteConfig| {
        c.room = Some(RoomLimits {
            max_instances: 2,
            max_memory: None,
        });
    };
    let a = f.backend_over(Arc::new(f.records.clone()), Arc::new(NoneGone), room);
    let b = f.backend_over(Arc::new(f.records.clone()), Arc::new(NoneGone), room);
    let first = started(&f, &a).await;
    let _second = started(&f, &b).await;
    for (who, backend) in [("a", &a), ("b", &b)] {
        let refused = backend
            .start(f.harness.spec(&[]))
            .await
            .expect_err("a third start");
        assert_eq!(refused.code, ErrorCode::NodeAtCapacity, "{who}: {refused}");
    }
    assert_eq!(open_rows(&f).len(), 2, "no row for a refused start");
    assert_eq!(f.cluster.pods().len(), 2, "and no pod");
    a.stop(&first, Duration::from_secs(5)).await.unwrap();
    until(READY, "the stopped row closes", || async {
        open_rows(&f).len() == 1
    })
    .await;
    let _third = started(&f, &b).await;
    assert_eq!(open_rows(&f).len(), 2);
}

/// [6.3-A, C32, C34] A row the cleaning gave is taken at its first use even
/// when its epoch is the one the new holder's process has (two processes
/// that first used their epochs in the same millisecond): the agent may
/// have seen that epoch from the former holder. After the take the former
/// holder, still running, can neither stop the pod nor take the row back:
/// the row names another node now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_given_row_is_taken_even_at_the_new_holders_epoch_and_the_former_holder_is_refused() {
    let f = fixture!();
    let former = f.backend();
    let i = started(&f, &former).await;
    let other = f.backend_with(|c| c.owner_name = "hub-1".to_owned());
    let epoch = other.remote().epoch().await.unwrap();
    // The former holder had the same epoch.
    let mut row = row_of(&f, &i.instance_id);
    row.owner_epoch = epoch;
    f.records.put(row.clone());
    let me = other.remote().config().member_id.clone();
    assert_eq!(f.records.reown_pods(&row.member_id, &me, "hub-1"), 1);
    let listed = other.list().await.unwrap();
    assert!(listed.iter().any(|l| l.instance == i));
    let taken = row_of(&f, &i.instance_id);
    assert_eq!(taken.member_id, me);
    assert!(
        taken.owner_epoch > epoch,
        "a given row is taken above its epoch, not held as it is"
    );
    wait_ready(&other, &i, READY).await;

    // The former holder runs on and judges every other member gone: it
    // takes nothing back and stops nothing.
    let _ = former.stop(&i, Duration::from_secs(2)).await;
    let _ = former.list().await;
    let now = row_of(&f, &i.instance_id);
    assert_eq!(
        (now.member_id.as_str(), now.owner_epoch),
        (me.as_str(), taken.owner_epoch)
    );
    assert_eq!(f.cluster.pods().len(), 1, "the pod runs on");
    assert!(other.probe(&i, &ready_check()).await.passed());
    other.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// [6.3-A, C34] Rows a cleaning gave to a member that ends before it takes
/// them are not stranded: they carry its node name, so the next member of
/// that node takes them as it takes its predecessor's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rows_given_to_a_member_that_ends_before_it_takes_them_go_to_the_next_member_of_its_node() {
    let f = fixture!();
    let gone = f.backend();
    let i = started(&f, &gone).await;
    let was = row_of(&f, &i.instance_id);
    drop(gone);
    // Given to the cleaner, which ends before its first use of the row.
    assert_eq!(f.records.reown_pods(&was.member_id, "cleaner", "hub-1"), 1);
    // The next member of the cleaner's node: every other member is gone
    // to it (`OnlyMember`).
    let next = f.backend_with(|c| c.owner_name = "hub-1".to_owned());
    let listed = next.list().await.unwrap();
    assert!(listed.iter().any(|l| l.instance == i), "{listed:?}");
    let taken = row_of(&f, &i.instance_id);
    assert_eq!(taken.member_id, next.remote().config().member_id);
    assert!(taken.owner_epoch > was.owner_epoch);
    wait_ready(&next, &i, READY).await;
    next.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// [6.1-G, C32] A successor (a new member with a higher epoch, its holder
/// gone) takes every instance at its first list and reaches every agent at
/// once; after that first contact every agent refuses the former Hub's
/// epoch, and a relay the former Hub had open, idle at the moment, is cut
/// by the agent. (The Hub's own form, with members and the cluster's proof,
/// is in the Hub's `remote_kind` tests.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_successor_reaches_every_agent_at_once_and_the_former_relays_are_cut() {
    let f = fixture!();
    let a = f.backend_over(Arc::new(f.records.clone()), Arc::new(NoneGone), |_| {});
    let first = started(&f, &a).await;
    let second = started(&f, &a).await;
    let a_epoch = a.remote().epoch().await.unwrap();
    let mut relay = a.connect(&first).await.expect("a relay of the former Hub");
    let mut byte = [0u8; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(500), relay.read(&mut byte))
            .await
            .is_err(),
        "the relay is open before the successor comes"
    );

    let b = f.backend();
    let listed = b.list().await.unwrap();
    for i in [&first, &second] {
        assert!(listed.iter().any(|l| &l.instance == i));
        wait_ready(&b, i, READY).await;
    }
    let cut = tokio::time::timeout(Duration::from_secs(10), async {
        let _ = relay
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        let mut seen = Vec::new();
        relay.read_to_end(&mut seen).await.map(|_| seen)
    })
    .await
    .expect("the former Hub's relay was not cut");
    assert!(
        cut.as_ref().map(|seen| seen.is_empty()).unwrap_or(true),
        "the cut relay carried an answer"
    );
    let creds = f.authorities.get();
    for i in [&first, &second] {
        let row = row_of(&f, &i.instance_id);
        assert!(row.owner_epoch > a_epoch);
        let identity = Arc::new(
            creds
                .signing()
                .issue(&HubCertSpec {
                    member: a.remote().config().member_id.clone(),
                    installation: INSTALLATION.to_owned(),
                    life: Duration::from_secs(3600),
                })
                .unwrap(),
        );
        let mut p = LinkParams::new(
            row.address.as_deref().unwrap().parse().unwrap(),
            identity,
            i.instance_id.as_str(),
            a_epoch as u64,
        );
        p.pin = row.cert_fingerprint.clone();
        match AgentLink::connect(p).await {
            Err(LinkError::Agent { code, .. }) => assert_eq!(code, "agent.epoch_lower"),
            other => panic!("the former epoch must be refused: {:?}", other.map(|_| ())),
        }
        assert!(!a.probe(i, &ready_check()).await.passed());
    }
    for i in [&first, &second] {
        b.stop(i, Duration::from_secs(5)).await.unwrap();
    }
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

/// Not before the first answer (C52): a connection whose handshake
/// completed on the Hub's side, where the agent's certificate was seen, and
/// which the agent then refused, records no fingerprint and no authority.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_of_the_agent_is_recorded_for_a_connection_it_did_not_answer() {
    let f = fixture!();
    let a = f.backend();
    // A Hub that stopped before its first connection: the pod runs, the
    // row has its address and no fingerprint.
    a.remote().crash_at(Some(CrashPoint::AfterPodRecorded));
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    a.start(spec).await.expect_err("the Hub stopped");
    drop(a);
    let before = row_of(&f, &id);
    assert!(before.address.is_some() && before.cert_fingerprint.is_none());
    // The next Hub signs with an authority the agent was not started with:
    // TLS 1.3 completes for the Hub, the agent refuses after it.
    let trusted = f.authorities.get();
    f.authorities.set(AuthoritySet::single(
        AuthorityKey::generate("an authority the agent lacks").unwrap(),
    ));
    let b = f.backend_with(|c| {
        c.backoff_base = Duration::from_millis(50);
        c.backoff_max = Duration::from_millis(100);
    });
    b.remote().hold(&id).await.expect("held");
    until(Duration::from_secs(10), "refused twice", || async {
        b.remote()
            .link_status(&id)
            .is_some_and(|st| st.refusals >= 2)
    })
    .await;
    let st = b.remote().link_status(&id).unwrap();
    assert!(
        st.last_error
            .as_deref()
            .is_some_and(|e| e.contains("refused by the agent")),
        "{st:?}"
    );
    let row = row_of(&f, &id);
    assert_eq!(row.cert_fingerprint, None, "not before the first answer");
    assert_eq!(row.authority, None);
    assert_eq!(row.state, RemoteState::Creating);
    // With an authority the agent trusts it answers, and only then is the
    // start seen to have been interrupted.
    f.authorities.set(trusted);
    until(READY, "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    assert_eq!(
        row_of(&f, &id).reason.as_deref(),
        Some(reason::START_INTERRUPTED)
    );
    assert!(f.cluster.pods().is_empty());
}

// ----- refusals and their back-off ------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_connection_is_retried_after_a_wait_that_doubles_and_a_success_resets_it() {
    let f = fixture!();
    let b = Arc::new(f.backend_with(|c| {
        c.backoff_base = Duration::from_millis(100);
        c.backoff_max = Duration::from_millis(800);
        c.reconcile_every = Duration::from_millis(100);
    }));
    let i = started(&f, &*b).await;
    let id = i.instance_id.clone();
    let original = f.authorities.get();
    // The Hub now signs with an authority the agent does not trust: its
    // certificate is refused after the handshake.
    let other = AuthorityKey::generate("an authority the agent lacks").unwrap();
    f.authorities.set(AuthoritySet::single(other));
    b.remote().nudge();
    // Whoever nudges meanwhile, as a rotation step does many times a
    // second: the wait after a refusal is kept.
    let nudging = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let nudger = {
        let (b, on) = (b.clone(), nudging.clone());
        tokio::spawn(async move {
            while on.load(std::sync::atomic::Ordering::Relaxed) {
                b.remote().nudge();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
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
    let attempts = b.remote().link_status(&id).unwrap().attempts;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let later = b.remote().link_status(&id).unwrap().attempts;
    assert!(
        later <= attempts + 1,
        "one attempt at most in half a capped wait, whoever nudges: {attempts} then {later}"
    );
    nudging.store(false, std::sync::atomic::Ordering::Relaxed);
    nudger.await.unwrap();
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

/// An agent that accepts the Hub's connection, answers its `hello` as a
/// good agent does and then closes: the connection was accepted, so no
/// refusal is counted for it.
async fn agent_that_accepts_and_closes(
    authority: &AuthorityKey,
    instance: &str,
    nonce: &str,
    uid: u32,
) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let identity = openseat_agent::pki::AgentIdentity::generate(instance, nonce).unwrap();
    agent_showing(authority, instance, identity, uid).await
}

/// As [`agent_that_accepts_and_closes`], with the certificate `identity`:
/// `accepted` counts the `hello`s it read, which come only after the Hub
/// accepted its certificate.
async fn agent_showing(
    authority: &AuthorityKey,
    instance: &str,
    identity: openseat_agent::pki::AgentIdentity,
    uid: u32,
) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    use openseat_agent::pki::{HubVerifier, Trust, provider};
    use openseat_agent::{mux, proto};
    let prov = provider();
    let trust = Arc::new(Trust::new(prov.clone()));
    trust.add_pem(authority.pem()).unwrap();
    let verifier = Arc::new(HubVerifier::new(
        trust,
        INSTALLATION.to_owned(),
        prov.clone(),
    ));
    let tls = rustls::ServerConfig::builder_with_provider(prov)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert.clone()], identity.private_key())
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let instance = instance.to_owned();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, count) = (acceptor.clone(), count.clone());
            let instance = instance.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let token = tokio_util::sync::CancellationToken::new();
                let mut m = mux::spawn(tls, yamux::Mode::Server, token.clone());
                let _guard = token.drop_guard();
                let Some(first) = m.inbound.recv().await else {
                    return;
                };
                let (mut rd, mut wr) = tokio::io::split(first);
                if proto::read_msg(&mut rd).await.is_err() {
                    return;
                }
                count.fetch_add(1, Ordering::SeqCst);
                let report = json!({
                    "type": "report", "id": 1, "version": proto::VERSION,
                    "instance": instance, "uid": uid, "env_handed": true,
                });
                let _ = proto::write_msg(&mut wr, &report).await;
                let _ = wr.flush().await;
                // A moment for the Hub to read the answer, and the
                // connection ends.
                tokio::time::sleep(Duration::from_millis(30)).await;
            });
        }
    });
    (addr, accepted)
}

/// From the review of 6.1-B: an agent that accepts every connection and
/// closes it again must not be connected to as fast as it accepts. The
/// first short-lived connection is followed by another at once; each
/// further one waits as a refusal does (C52).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_accepts_and_closes_is_connected_to_again_only_after_the_wait() {
    let f = fixture!();
    let b = f.backend_with(|c| {
        c.backoff_base = Duration::from_millis(200);
        c.backoff_max = Duration::from_millis(800);
        c.reconcile_every = Duration::from_millis(50);
    });
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    let before = row_of(&f, &id);
    let signing = f.authorities.get().signing().clone();
    let uid = rustix::process::getuid().as_raw();
    let (addr, accepted) =
        agent_that_accepts_and_closes(&signing, id.as_str(), &before.nonce, uid).await;
    let mut moved = before.clone();
    moved.address = Some(addr.to_string());
    moved.cert_fingerprint = None;
    f.records.put(moved);
    f.cluster.kill_agent(&pod_name(id.as_str()));
    until(Duration::from_secs(10), "accepted twice", || async {
        accepted.load(Ordering::SeqCst) >= 2
    })
    .await;
    // 200 ms, 400 ms, then 800 ms each: a handful in three seconds. An
    // agent that is reconnected at once is asked hundreds of times.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let n = accepted.load(Ordering::SeqCst);
    assert!((3..=9).contains(&n), "{n} connections");
    let st = b.remote().link_status(&id).unwrap();
    assert!(
        st.last_error
            .as_deref()
            .is_some_and(|e| e.contains("closed")),
        "{st:?}"
    );
    assert_eq!(row_of(&f, &id).state, before.state);
    f.cluster.vanish(&pod_name(id.as_str()));
}

// ----- the binding of first contact (C86, piece 6.4-C) -------------------------

/// Puts an agent built before 6.4-C in place of the running instance's:
/// its certificate carries the row's one-time value itself and no binding,
/// and the row is not pinned yet, as for a pod whose first contact is still
/// to come. `made_before` makes the row's record that of a pod made before
/// the binding (no `binds`). Returns the instance, the row before and the
/// count of `hello`s the older agent read.
async fn older_agent_in_place(
    f: &Fixture,
    b: &impl Backend,
    made_before: bool,
) -> (InstanceId, RemoteInstance, Arc<AtomicUsize>) {
    use openseat_agent::pki::{AgentIdentity, URI_NONCE};
    let i = started(f, b).await;
    let id = i.instance_id.clone();
    let before = row_of(f, &id);
    let sent = Sent::of_row(before.sent_pod.as_deref()).unwrap();
    assert!(sent.binds, "a pod made now is recorded as one that binds");
    let signing = f.authorities.get().signing().clone();
    let uid = rustix::process::getuid().as_raw();
    let value = before.nonce.clone();
    let older =
        AgentIdentity::generate_with(id.as_str(), |_| vec![format!("{URI_NONCE}{value}")]).unwrap();
    let (addr, accepted) = agent_showing(&signing, id.as_str(), older, uid).await;
    let mut moved = before.clone();
    moved.address = Some(addr.to_string());
    moved.cert_fingerprint = None;
    if made_before {
        let mut record: serde_json::Value =
            serde_json::from_str(before.sent_pod.as_deref().unwrap()).unwrap();
        record.as_object_mut().unwrap().remove("binds");
        moved.sent_pod = Some(record.to_string());
    }
    f.records.put(moved);
    f.cluster.kill_agent(&pod_name(id.as_str()));
    (id, before, accepted)
}

/// [6.4-C] C86, inside the cluster during an upgrade: the agent of a pod
/// made before the binding, an agent built before 6.4-C, is adopted, its
/// one-time value compared as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_agent_is_adopted_inside_for_a_pod_made_before_the_binding() {
    let f = fixture!();
    let b = f.backend_with(|c| c.reconcile_every = Duration::from_millis(50));
    let (id, before, accepted) = older_agent_in_place(&f, &b, true).await;
    until(
        Duration::from_secs(10),
        "the older agent is accepted",
        || async { accepted.load(Ordering::SeqCst) >= 1 },
    )
    .await;
    let row = row_of(&f, &id);
    assert_eq!(row.state, before.state, "{row:?}");
    assert_eq!(row.reason, None);
    f.cluster.vanish(&pod_name(id.as_str()));
}

/// [6.4-C] C86, inside the cluster: every pod a Hub of 6.4-C makes must
/// bind. An agent built before 6.4-C for such a pod is named in the
/// certificate check, before anything is sent to it: the pod is deleted
/// and the row closed with `backend.agent_unbound`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_agent_is_refused_inside_for_a_pod_made_since_the_binding() {
    let f = fixture!();
    let b = f.backend_with(|c| c.reconcile_every = Duration::from_millis(50));
    let (id, _, accepted) = older_agent_in_place(&f, &b, false).await;
    until(Duration::from_secs(10), "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    let row = row_of(&f, &id);
    assert_eq!(
        row.reason.as_deref(),
        Some(reason::AGENT_UNBOUND),
        "{row:?}"
    );
    let detail = row.reason_detail.unwrap_or_default();
    assert!(
        detail.contains("6.4-C") && !detail.contains(&row.nonce),
        "{detail}"
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "nothing was sent to it");
    assert!(f.cluster.pods().is_empty());
}

/// [6.4-C] C86, a Hub outside the cluster: an agent built before 6.4-C is
/// refused whatever its pod's age, before anything is sent to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_agent_is_refused_from_outside_the_cluster_whatever_its_pods_age() {
    let f = fixture!();
    let b = f.backend_with(|c| {
        c.reconcile_every = Duration::from_millis(50);
        c.outside = true;
    });
    let (id, _, accepted) = older_agent_in_place(&f, &b, true).await;
    until(Duration::from_secs(10), "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    let row = row_of(&f, &id);
    assert_eq!(
        row.reason.as_deref(),
        Some(reason::AGENT_UNBOUND),
        "{row:?}"
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "nothing was sent to it");
    assert!(f.cluster.pods().is_empty());
}

/// [6.4-C] C86, a Hub outside the cluster: the agents of this release bind,
/// and are started, reached and stopped as inside.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_binds_is_started_and_reached_from_outside_the_cluster() {
    let f = fixture!();
    let b = f.backend_with(|c| c.outside = true);
    let i = started(&f, &b).await;
    assert!(row_of(&f, &i.instance_id).cert_fingerprint.is_some());
    assert!(b.probe(&i, &ready_check()).await.passed());
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

// ----- a new connection while the cluster cannot say what the pod is ----------

/// From the review of 6.1-C: a connection is accepted only when the pod
/// was compared again with what was sent. While the cluster does not
/// answer, the comparison is unknown: no new connection is accepted, the
/// attempts wait as refusals do, and nothing is closed or deleted. When
/// the cluster answers again the connection is made.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_connection_is_accepted_while_the_cluster_cannot_say_what_the_pod_is() {
    let mut f = fixture!();
    f.life = Duration::from_secs(3);
    let b = f.backend_with(|c| {
        c.backoff_base = Duration::from_millis(100);
        c.backoff_max = Duration::from_millis(400);
        c.reconcile_every = Duration::from_millis(100);
    });
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    assert_eq!(b.remote().link_status(&id).unwrap().generation, 1);
    f.cluster.set_faults(openseat_exec::host_pod::Faults {
        unavailable: true,
        ..Default::default()
    });
    // At two thirds of the certificate's life a new connection is tried.
    until(Duration::from_secs(8), "refused twice", || async {
        b.remote().link_status(&id).unwrap().refusals >= 2
    })
    .await;
    let st = b.remote().link_status(&id).unwrap();
    assert_eq!(st.generation, 1, "no connection was accepted: {st:?}");
    assert!(st.retry_in.is_some(), "{st:?}");
    assert!(
        st.last_error
            .as_deref()
            .is_some_and(|e| e.contains("does not answer")),
        "{st:?}"
    );
    assert_eq!(row_of(&f, &id).state, RemoteState::Ready);
    assert_eq!(f.cluster.pods().len(), 1);
    f.cluster.set_faults(Default::default());
    b.remote().nudge();
    until(Duration::from_secs(5), "connected again", || async {
        let st = b.remote().link_status(&id).unwrap();
        st.generation >= 2 && st.refusals == 0 && st.connected
    })
    .await;
    assert!(b.probe(&i, &ready_check()).await.passed());
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// And when the cluster answers that there is no such pod, the agent that
/// still answers is not the instance's any more: after the grace of a row
/// without a pod the row is closed as `backend.pod_gone`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_to_a_pod_the_cluster_no_longer_has_ends_the_instance_as_gone() {
    let mut f = fixture!();
    f.life = Duration::from_secs(3);
    let b = f.backend_with(|c| {
        c.backoff_base = Duration::from_millis(100);
        c.backoff_max = Duration::from_millis(400);
        c.reconcile_every = Duration::from_millis(100);
        c.no_pod_grace = Duration::from_secs(4);
    });
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    let began = Instant::now();
    f.cluster.set_faults(openseat_exec::host_pod::Faults {
        hide_pods: true,
        ..Default::default()
    });
    until(Duration::from_secs(12), "closed as gone", || async {
        let row = row_of(&f, &id);
        row.state == RemoteState::Closed && row.reason.as_deref() == Some(reason::POD_GONE)
    })
    .await;
    assert!(
        began.elapsed() >= Duration::from_millis(1900),
        "not before a new connection was due: {:?}",
        began.elapsed()
    );
    assert_eq!(b.remote().link_status(&id).map(|s| s.generation), None);
    f.cluster.set_faults(Default::default());
    f.cluster.vanish(&pod_name(id.as_str()));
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
    // And not before two thirds of its life: the certificate was issued
    // after `started_at`, and four of its six seconds had to pass.
    assert!(
        renewed >= Duration::from_millis(3900),
        "not replaced before two thirds of the certificate's life: {renewed:?}"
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
    // The code alone, so that it compares; what was seen is beside it.
    assert_eq!(row.reason.as_deref(), Some(reason::POD_MUTATED));
    assert!(row.reason_detail.is_some(), "{row:?}");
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

/// What a pod is compared with is in its row from before the pod is made
/// (C28, §6): the Hub that finds it again compares with that, as the Hub
/// that made it does, and nothing is left out for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_found_again_is_compared_with_what_its_row_says_was_sent() {
    let mut f = fixture!();
    f.life = Duration::from_secs(3);
    let a = f.backend();
    let i = started(&f, &a).await;
    let id = i.instance_id.clone();
    let record = row_of(&f, &id)
        .sent_pod
        .expect("the row keeps what was sent");
    let sent = Sent::of_row(Some(&record)).expect("a record");
    assert_eq!(sent.expected, a.pod_plan(&f.harness.spec(&[])).expected);
    drop(a);

    // The next Hub has the row and nothing else of the start. The pod as
    // it is: left alone, and it serves.
    let b = f.backend_with(|c| c.reconcile_every = Duration::from_millis(100));
    b.remote().settle().await.expect("settle");
    wait_ready(&b, &i, READY).await;
    assert_eq!(row_of(&f, &id).member_id, b.remote().config().member_id);
    assert_eq!(row_of(&f, &id).sent_pod.as_deref(), Some(record.as_str()));
    assert_eq!(f.cluster.pods().len(), 1);

    // The pod changed: seen at the next connection, by the row alone.
    f.cluster
        .inject_container(&pod_name(id.as_str()), "debugger");
    until(Duration::from_secs(10), "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    let row = row_of(&f, &id);
    assert_eq!(row.reason.as_deref(), Some(reason::POD_MUTATED));
    assert!(
        row.reason_detail
            .as_deref()
            .is_some_and(|d| d.contains("differs from the one that was sent")),
        "{row:?}"
    );
    assert!(f.cluster.pods().is_empty());
}

/// A Hub that stops between the create call and the comparison leaves a
/// pod nobody compared. The row has held what was sent since before the
/// call, so the next Hub compares the pod it finds: one that was changed
/// at admission is named as that, and deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_changed_at_admission_is_found_as_changed_after_a_crash_before_the_comparison() {
    let f = fixture!();
    let a = f.backend();
    a.remote().crash_at(Some(CrashPoint::AfterCreate));
    let mut faults = f.cluster.faults();
    faults.mutate_shape = true;
    f.cluster.set_faults(faults);
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    let err = a.start(spec).await.expect_err("the Hub stopped");
    assert!(err.to_string().contains("stopped at"), "{err}");
    drop(a);
    // What the crash left: the changed pod, and a row that was never
    // told of it but knows what was sent.
    assert_eq!(f.cluster.pods().len(), 1);
    let row = row_of(&f, &id);
    assert_eq!(row.state, RemoteState::Creating);
    assert!(row.pod_uid.is_none() && row.sent_pod.is_some(), "{row:?}");

    let b = f.backend();
    b.remote().settle().await.expect("settle");
    until(READY, "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    let row = row_of(&f, &id);
    assert_eq!(row.reason.as_deref(), Some(reason::POD_MUTATED), "{row:?}");
    assert!(f.cluster.pods().is_empty());
}

/// A row that does not say what was sent for its pod has nothing to
/// compare the pod with: the pod is not accepted on trust.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_whose_row_does_not_say_what_was_sent_is_deleted_as_mutated() {
    let f = fixture!();
    let a = f.backend();
    let i = started(&f, &a).await;
    let id = i.instance_id.clone();
    drop(a);
    let mut row = row_of(&f, &id);
    row.sent_pod = None;
    f.records.put(row);
    let b = f.backend();
    b.remote().settle().await.expect("settle");
    until(READY, "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    let row = row_of(&f, &id);
    assert_eq!(row.reason.as_deref(), Some(reason::POD_MUTATED));
    assert!(
        row.reason_detail
            .as_deref()
            .is_some_and(|d| d.contains("holds no record of the pod that was sent")),
        "{row:?}"
    );
    assert!(f.cluster.pods().is_empty());
}

/// A pod the cluster ends as a whole before its agent answers (§6). One
/// that exceeded its own limit (a workload that fills its ephemeral
/// storage as it starts) is the instance's own end: it exited at its
/// start, which counts as its crash, and no node is blamed. An eviction
/// and a node that cannot run the pod are the cluster's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_ended_before_its_agent_answers_is_the_instances_or_the_clusters_by_its_cause() {
    let storage = "Evicted: Pod ephemeral local storage usage exceeds the total limit of \
                   containers 1Gi.";
    for (failure, code, own) in [
        (
            PodFailure::OverOwnLimit(storage.to_owned()),
            reason::STOPPED,
            true,
        ),
        (
            PodFailure::Evicted("Evicted: The node was low on resource: memory.".to_owned()),
            reason::POD_EVICTED,
            false,
        ),
        (
            PodFailure::Runtime("node-1: the AppArmor profile is not loaded".to_owned()),
            reason::RUNTIME_UNAVAILABLE,
            false,
        ),
        (
            PodFailure::Other("Failed: something else".to_owned()),
            reason::RUNTIME_UNAVAILABLE,
            false,
        ),
    ] {
        let f = fixture!();
        let b = f.backend();
        let mut faults = f.cluster.faults();
        faults.fail_pods = Some(failure.clone());
        f.cluster.set_faults(faults);
        let err = b.start(f.harness.spec(&[])).await.expect_err("ended");
        assert_eq!(
            err.code == ErrorCode::InstanceExitedAtStart,
            own,
            "{failure:?}: {err}"
        );
        assert_eq!(
            err.to_string().contains("backend."),
            !own,
            "{failure:?}: {err}"
        );
        assert!(err.to_string().contains(failure.detail()), "{err}");
        assert!(f.cluster.pods().is_empty(), "{failure:?}");
        let rows = f.records.rows();
        assert_eq!(rows[0].state, RemoteState::Closed);
        assert_eq!(rows[0].reason.as_deref(), Some(code), "{failure:?}");
        assert_eq!(rows[0].reason_detail.as_deref(), Some(failure.detail()));
        assert!(!reason::counts_as_crash(code) || own);
    }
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

/// What a list that is cut, or an API that does not answer, shows is
/// unknown, never empty (C35): no pod is deleted for having no row, and
/// no row is closed for having no pod.
///
/// What closes a row is a look that shows its pod gone, and a `get` by
/// the pod's name is such a look whatever the lists are: the connection
/// to an instance asks it when the agent cannot be reached. So the pod
/// of the row is taken away only while no `get` is answered: first under
/// lists that are answered and cut, which then lack the row's pod and
/// are all that could show it gone, then under an API that answers
/// nothing. What is claimed is looked at while the fault still holds:
/// nothing here rests on how soon a connection notices that its pod is
/// gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreachable_api_or_a_cut_list_closes_and_deletes_nothing() {
    let f = fixture!();
    let a = f.backend();
    let i = started(&f, &a).await;
    // A pod whose row is gone, and a row whose pod is gone.
    let j = started(&f, &a).await;
    // The Hub that sweeps opens its gate (C35) while every pod has a row:
    // a pod without one that it finds at its start keeps the gate shut,
    // whatever the operator said, so the row is lost only afterwards.
    let b = f.backend_with(|c| {
        c.no_pod_grace = Duration::ZERO;
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(100);
        c.sweep_orphans = true;
        c.sweep_start.clean_stop = true;
    });
    b.remote().settle().await.unwrap();
    assert_eq!(b.remote().sweep_gate(), SweepGate::Open);
    f.records.forget(&i.instance_id);
    // Two lists, further apart than the gap after which a pod without a
    // row is an orphan: they would delete it, were they taken for lists.
    let settle_twice = || async {
        b.remote().settle().await.ok();
        tokio::time::sleep(Duration::from_millis(150)).await;
        b.remote().settle().await.ok();
    };

    // Lists that are cut: the pod with no row stays, and so does the row
    // whose pod is there though no list is whole.
    f.cluster.set_faults(openseat_exec::host_pod::Faults {
        incomplete_lists: true,
        ..Default::default()
    });
    settle_twice().await;
    assert_eq!(f.cluster.pods().len(), 2, "the pod with no row is there");
    assert_eq!(row_of(&f, &j.instance_id).state, RemoteState::Ready);

    // The row's pod goes while the lists are cut and no `get` is
    // answered: the lists lack the pod now, and a cut list that lacks a
    // pod does not show it gone, so the sweep closes no row by it; and
    // it deletes nothing still.
    f.cluster.set_faults(openseat_exec::host_pod::Faults {
        incomplete_lists: true,
        fail_get: true,
        ..Default::default()
    });
    f.cluster.vanish(&pod_name(j.instance_id.as_str()));
    settle_twice().await;
    assert_eq!(
        f.cluster.pods().len(),
        1,
        "the pod with no row is still there"
    );
    assert_eq!(
        row_of(&f, &j.instance_id).state,
        RemoteState::Ready,
        "a cut list that lacks the row's pod closed the row"
    );

    // An API that does not answer: no list and no `get` shows the pod
    // gone, so the row stays open.
    f.cluster.set_faults(openseat_exec::host_pod::Faults {
        unavailable: true,
        ..Default::default()
    });
    settle_twice().await;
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
    // The same with lists that are cut as well.
    f.cluster.set_faults(openseat_exec::host_pod::Faults {
        unavailable: true,
        incomplete_lists: true,
        ..Default::default()
    });
    settle_twice().await;
    assert_eq!(f.cluster.pods().len(), 1);
    assert_eq!(row_of(&f, &j.instance_id).state, RemoteState::Ready);
    f.cluster.set_faults(Default::default());
    // Complete lists: the row with no pod is closed at once, the pod with
    // no row only after a second list some time later.
    b.remote().settle().await.unwrap();
    assert_eq!(row_of(&f, &j.instance_id).state, RemoteState::Closed);
    assert_eq!(f.cluster.pods().len(), 1, "one list is not enough");
    tokio::time::sleep(Duration::from_millis(150)).await;
    b.remote().settle().await.unwrap();
    assert!(f.cluster.pods().is_empty(), "two lists name it an orphan");
    // The sweep of pods with no row is off unless its caller turns it on
    // (C35): a Hub that did not, with a pod whose row is gone.
    let off = f.backend_with(|c| {
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(20);
    });
    assert!(!off.remote().config().sweep_orphans, "off by default");
    let k = started(&f, &off).await;
    f.records.forget(&k.instance_id);
    for _ in 0..3 {
        off.remote().settle().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(
        f.cluster.pods().len(),
        1,
        "a pod with no row is not deleted while the sweep is off"
    );
}

// ----- a crash between each step of §6 --------------------------------------------------

/// A new Hub after a crash: what it finds is brought to `pods` pods (none,
/// or the instance's one), with the row open exactly when its pod is
/// there, and stays so; an instance that is left is then stopped.
async fn recover_and_check(f: &Fixture, id: &InstanceId, pods: usize, what: &str) {
    let b = f.backend_with(|c| {
        c.no_pod_grace = Duration::ZERO;
        c.orphan_age = Duration::ZERO;
        c.orphan_gap = Duration::from_millis(50);
        c.sweep_orphans = true;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let rows_of = || {
        f.records
            .rows()
            .into_iter()
            .filter(|r| r.id == *id)
            .collect::<Vec<_>>()
    };
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        b.remote().settle().await.expect("settle");
        tokio::time::sleep(Duration::from_millis(80)).await;
        let rows = rows_of();
        assert_eq!(rows.len(), 1, "{what}: exactly one row");
        assert!(f.cluster.pods().len() <= 1, "{what}: at most one pod");
        let open = rows[0].state != RemoteState::Closed;
        if f.cluster.pods().len() == pods && open == (pods == 1) {
            break;
        }
        assert!(
            Instant::now() < end,
            "{what}: {} pod(s) and a row {:?}, where {pods} pod(s) were expected",
            f.cluster.pods().len(),
            rows[0].state
        );
    }
    // And it stays so: nothing is deleted or closed a look later.
    for _ in 0..3 {
        b.remote().settle().await.expect("settle");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    let rows = rows_of();
    assert_eq!(f.cluster.pods().len(), pods, "{what}: {:?}", rows[0].state);
    assert_eq!(
        rows[0].state != RemoteState::Closed,
        pods == 1,
        "{what}: the row is open exactly when its pod is there: {:?}",
        rows[0].state
    );
    if pods == 1 {
        // The instance that survived is the new Hub's, and serves.
        let i = InstanceRef::new(id.clone());
        wait_ready(&b, &i, READY).await;
        assert_eq!(row_of(f, id).member_id, b.remote().config().member_id);
        b.stop(&i, Duration::from_secs(2)).await.expect("stop");
        assert!(f.cluster.pods().is_empty());
    }
    let row = row_of(f, id);
    assert_eq!(row.state, RemoteState::Closed);
}

/// What each crash point of a start leaves, and what the next Hub makes of
/// it. Until the environment is handed over the start cannot be finished
/// by anyone else (the environment was in the memory of the Hub that
/// stopped): no pod is left and the row is closed with the reason. After
/// it, the instance runs and is the next Hub's: one pod, an open row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_between_each_step_of_a_start_ends_in_one_pod_and_one_row() {
    for (point, pods_left, pods_after, closed_as) in [
        (CrashPoint::AfterInsert, 0, 0, Some(reason::POD_GONE)),
        (CrashPoint::AfterAsked, 0, 0, Some(reason::POD_GONE)),
        (
            CrashPoint::AfterCreate,
            1,
            0,
            Some(reason::START_INTERRUPTED),
        ),
        (
            CrashPoint::AfterPodRecorded,
            1,
            0,
            Some(reason::START_INTERRUPTED),
        ),
        (
            CrashPoint::AfterConnect,
            1,
            0,
            Some(reason::START_INTERRUPTED),
        ),
        (CrashPoint::AfterEnv, 1, 1, None),
    ] {
        let f = fixture!();
        let a = f.backend();
        a.remote().crash_at(Some(point));
        let spec = f.harness.spec(&[]);
        let id = spec.instance_id.clone();
        let err = a.start(spec).await.expect_err("the Hub stopped");
        assert!(err.to_string().contains("stopped at"), "{point:?}: {err}");
        drop(a);
        // What the crash left.
        assert_eq!(f.cluster.pods().len(), pods_left, "{point:?}");
        assert_ne!(row_of(&f, &id).state, RemoteState::Closed, "{point:?}");
        recover_and_check(&f, &id, pods_after, &format!("{point:?}")).await;
        if let Some(code) = closed_as {
            assert_eq!(row_of(&f, &id).reason.as_deref(), Some(code), "{point:?}");
        } else {
            assert_eq!(
                row_of(&f, &id).reason.as_deref(),
                Some(reason::STOPPED),
                "{point:?}"
            );
        }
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
    assert_eq!(row.reason.as_deref(), Some(reason::START_INTERRUPTED));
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
        recover_and_check(&f, &i.instance_id, 0, &format!("{point:?}")).await;
        assert_eq!(
            row_of(&f, &i.instance_id).reason.as_deref(),
            Some(reason::STOPPED),
            "{point:?}"
        );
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
    let new = f.authorities.get().signing().fingerprint().to_owned();
    assert_ne!(new, old.fingerprint());
    assert_eq!(
        row_of(&f, &j.instance_id).state,
        RemoteState::Closed,
        "the one that did not confirm is replaced"
    );
    assert_eq!(
        row_of(&f, &j.instance_id).reason.as_deref(),
        Some(reason::AUTHORITY_ROTATED)
    );
    assert_eq!(f.cluster.pods().len(), 1);
    drop(held);
    // When the command returns the old authority is dropped already, and
    // the agent has said itself what it trusts: the new one alone.
    assert_eq!(row_of(&f, &i.instance_id).trusted, vec![new.clone()]);
    assert_eq!(
        b.remote().attested(&i.instance_id),
        Some(vec![new.clone()]),
        "shown clean by the agent's own word"
    );
    old_authority_is_refused(&f, &i.instance_id, &old).await;
    assert!(matches!(
        b.probe(&i, &ready_check()).await,
        ProbeResult::Passed
    ));
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// A connection to an instance as whoever holds a key of `authority`
/// makes it: the member, the epoch and the pin of the row.
async fn connection_with(f: &Fixture, id: &InstanceId, authority: &AuthorityKey) -> AgentLink {
    let row = row_of(f, id);
    let identity = Arc::new(
        authority
            .issue(&HubCertSpec {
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
        row.owner_epoch as u64,
    );
    p.pin = row.cert_fingerprint.clone();
    AgentLink::connect(p).await.expect("accepted")
}

/// Whoever stole the keys file has every authority in it: the second one
/// of a rotation that was under way too. `--compromised` keeps neither: it
/// makes a new one, and no agent trusts any earlier one afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compromised_during_a_rotation_drops_both_earlier_authorities() {
    for after_step_2 in [false, true] {
        let f = fixture!();
        let b = rotating(&f);
        let i = started(&f, &b).await;
        let first = f.authorities.get().signing().clone();
        let store = MemStore::default();
        let rot = Rotation {
            remote: b.remote(),
            store: &store,
            wait: Duration::from_millis(1500),
        };
        rot.step1().await.expect("step 1");
        let second = f.authorities.get().entries()[1].clone();
        if after_step_2 {
            rot.step2(Options::default()).await.expect("step 2");
            until(Duration::from_secs(5), "renewed", || async {
                unconfirmed_connection(&open_rows(&f), second.fingerprint()).is_empty()
            })
            .await;
        }
        rot.compromised().await.expect("compromised");
        let set = f.authorities.get();
        assert_eq!(set.entries().len(), 1, "after step 2: {after_step_2}");
        let new = set.signing().fingerprint().to_owned();
        assert_ne!(new, first.fingerprint(), "a new authority is made");
        assert_ne!(
            new,
            second.fingerprint(),
            "the second authority of the rotation was in the stolen file too"
        );
        assert_eq!(row_of(&f, &i.instance_id).state, RemoteState::Ready);
        assert_eq!(row_of(&f, &i.instance_id).trusted, vec![new.clone()]);
        assert_eq!(b.remote().attested(&i.instance_id), Some(vec![new]));
        for stolen in [&first, &second] {
            old_authority_is_refused(&f, &i.instance_id, stolen).await;
        }
        assert!(b.probe(&i, &ready_check()).await.passed());
        b.stop(&i, Duration::from_secs(5)).await.unwrap();
    }
}

/// A thief with the stolen key connects at the row's own epoch and gives
/// the agent an authority of his own. The Hub drops only what it knows of;
/// the agent says what it holds, and one the Hub did not give ends the
/// pod. Under `--compromised` that instance is replaced, and the others
/// are kept only on their agents' own word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authority_the_hub_did_not_give_ends_the_pod_as_mutated() {
    // At the next connection.
    let mut f = fixture!();
    f.life = Duration::from_secs(3);
    let b = f.backend_with(|c| c.reconcile_every = Duration::from_millis(100));
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    let stolen = f.authorities.get().signing().clone();
    let thiefs = AuthorityKey::generate("the thief's own authority").unwrap();
    let thief = connection_with(&f, &id, &stolen).await;
    let a = thief
        .request(
            json!({"type": "trust_add", "certificate": thiefs.pem()}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(error_code(&a), None, "the agent takes it: {a:?}");
    until(Duration::from_secs(10), "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    let row = row_of(&f, &id);
    assert_eq!(row.reason.as_deref(), Some(reason::POD_MUTATED));
    assert!(
        row.reason_detail
            .as_deref()
            .is_some_and(|d| d.contains(thiefs.fingerprint())),
        "{row:?}"
    );
    assert!(f.cluster.pods().is_empty());
    drop(thief);

    // Under `--compromised`.
    let f = fixture!();
    let b = rotating(&f);
    let i = started(&f, &b).await;
    let j = started(&f, &b).await;
    let stolen = f.authorities.get().signing().clone();
    let thiefs = AuthorityKey::generate("the thief's own authority").unwrap();
    let thief = connection_with(&f, &j.instance_id, &stolen).await;
    let a = thief
        .request(
            json!({"type": "trust_add", "certificate": thiefs.pem()}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(error_code(&a), None, "{a:?}");
    let store = MemStore::default();
    let rot = Rotation {
        remote: b.remote(),
        store: &store,
        wait: Duration::from_millis(1500),
    };
    rot.compromised().await.expect("compromised");
    let new = f.authorities.get().signing().fingerprint().to_owned();
    let gone = row_of(&f, &j.instance_id);
    assert_eq!(gone.state, RemoteState::Closed, "{gone:?}");
    assert_eq!(gone.reason.as_deref(), Some(reason::POD_MUTATED));
    // The row never names an authority the Hub did not give: were the pod
    // still there, its next connection would be judged against the row.
    assert!(
        !gone.trusted.iter().any(|t| t == thiefs.fingerprint()),
        "{gone:?}"
    );
    assert_eq!(f.cluster.pods().len(), 1, "its pod is deleted");
    assert_eq!(row_of(&f, &i.instance_id).trusted, vec![new.clone()]);
    assert_eq!(b.remote().attested(&i.instance_id), Some(vec![new]));
    // The thief's authority opens nothing any more.
    assert!(thief.is_closed() || thief.request(json!({"type": "x"}), READY).await.is_err());
    assert!(b.probe(&i, &ready_check()).await.passed());
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// Step 3 does not pass over an agent that did not confirm the drop: it
/// names it, and with `--replace` its pod is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_does_not_confirm_the_drop_is_named_and_replaced() {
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
    let new = rot.step1().await.expect("step 1").authority;
    rot.step2(Options::default()).await.expect("step 2");
    until(Duration::from_secs(5), "renewed", || async {
        unconfirmed_connection(&open_rows(&f), &new).is_empty()
    })
    .await;
    // It has its connection under the new authority, and then answers
    // nothing more.
    f.cluster.pause_agent(&pod_name(j.instance_id.as_str()));
    match rot.step3(Options::default()).await {
        Err(RotationError::NotDropped { instances }) => {
            assert_eq!(instances, vec![j.instance_id.clone()]);
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
    // The Hub's keys hold the new authority alone; the row still says
    // what that agent trusts, and the other one followed.
    assert_eq!(f.authorities.get().entries().len(), 1);
    assert!(
        row_of(&f, &j.instance_id)
            .trusted
            .contains(&old.fingerprint().to_owned())
    );
    assert_eq!(not_only(&open_rows(&f), &new), vec![j.instance_id.clone()]);
    assert_eq!(f.cluster.pods().len(), 2, "nothing is replaced unasked");
    // The step is run again for those that had not followed.
    let three = rot
        .step3(Options {
            replace: true,
            ..Options::default()
        })
        .await
        .expect("step 3 again, with --replace");
    assert_eq!(three.replaced, vec![j.instance_id.clone()]);
    assert_eq!(row_of(&f, &j.instance_id).state, RemoteState::Closed);
    assert_eq!(f.cluster.pods().len(), 1);
    // With nothing left to drop the step has nothing to act on.
    assert!(matches!(
        rot.step3(Options::default()).await,
        Err(RotationError::NotAllowed(_))
    ));
    old_authority_is_refused(&f, &i.instance_id, &old).await;
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// The authority is the installation's: an open row of another backend, or
/// of another member, that has not confirmed refuses the step, and is
/// never replaced from here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_row_of_another_backend_or_member_refuses_the_step_and_is_never_replaced() {
    let f = fixture!();
    let b = rotating(&f);
    let i = started(&f, &b).await;
    let mine = row_of(&f, &i.instance_id);
    let mut elsewhere = mine.clone();
    elsewhere.id = InstanceId::new();
    elsewhere.backend = "another-backend".to_owned();
    let mut theirs = mine.clone();
    theirs.id = InstanceId::new();
    theirs.member_id = "another-member".to_owned();
    f.records.put(elsewhere.clone());
    f.records.put(theirs.clone());
    let others = {
        let mut ids = vec![elsewhere.id.clone(), theirs.id.clone()];
        ids.sort_by_key(ToString::to_string);
        ids
    };
    let sorted = |mut ids: Vec<InstanceId>| {
        ids.sort_by_key(ToString::to_string);
        ids
    };
    let store = MemStore::default();
    let rot = Rotation {
        remote: b.remote(),
        store: &store,
        wait: Duration::from_millis(300),
    };
    let one = rot.step1().await.expect("step 1");
    assert_eq!(one.confirmed, vec![i.instance_id.clone()]);
    for replace in [false, true] {
        match rot
            .step2(Options {
                replace,
                ..Options::default()
            })
            .await
        {
            Err(RotationError::Unconfirmed { step: 2, instances }) => {
                assert_eq!(sorted(instances), others, "--replace: {replace}");
            }
            other => panic!("--replace {replace}: {:?}", other.map(|_| ())),
        }
    }
    assert_eq!(
        f.authorities.get().signing_index(),
        0,
        "the old authority still signs"
    );
    // Neither row was touched, and this backend's own instance runs.
    for row in [&elsewhere, &theirs] {
        assert_eq!(&row_of(&f, &row.id), row);
    }
    assert_eq!(f.cluster.pods().len(), 1);
    // Their holders confirm: the steps go on, to the end.
    for row in [&elsewhere, &theirs] {
        let mut r = row.clone();
        r.trusted.push(one.authority.clone());
        r.authority = Some(one.authority.clone());
        f.records.put(r);
    }
    rot.step2(Options::default()).await.expect("step 2");
    match rot
        .step3(Options {
            replace: true,
            now: true,
            ..Options::default()
        })
        .await
    {
        Err(RotationError::NotDropped { instances }) => {
            assert_eq!(sorted(instances), others);
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
    for row in [&elsewhere, &theirs] {
        assert_ne!(row_of(&f, &row.id).state, RemoteState::Closed);
    }
    assert_eq!(row_of(&f, &i.instance_id).trusted, vec![one.authority]);
    assert!(b.probe(&i, &ready_check()).await.passed());
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

// ----- the review's cases -------------------------------------------------------------

/// C28 before the environment: a container added to the pod between its
/// admission and the hand-over is seen, no environment is sent, and the pod
/// is deleted as mutated. With a cluster that does not delete just then,
/// the row says what is to be done and the next look at the pods does it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_container_added_while_the_pod_was_waited_for_means_no_environment_is_sent() {
    let f = fixture!();
    let b = f.backend();
    f.cluster.set_faults(openseat_exec::host_pod::Faults {
        add_container_after_admission: true,
        fail_delete: true,
        ..Default::default()
    });
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    let err = b.start(spec).await.expect_err("mutated");
    assert!(err.to_string().contains(reason::POD_MUTATED), "{err}");
    // The pod could not be deleted: the row says that it is being ended,
    // and why, and the connection's task is over.
    let row = row_of(&f, &id);
    assert_eq!(row.state, RemoteState::Stopping, "{row:?}");
    assert_eq!(row.reason.as_deref(), Some(reason::POD_MUTATED));
    assert_eq!(f.cluster.pods().len(), 1);
    // The agent had answered, and was handed nothing.
    assert!(row.cert_fingerprint.is_some(), "the agent was reached");
    let asked = connection_with(&f, &id, f.authorities.get().signing()).await;
    assert_eq!(
        asked.report()["env_handed"],
        json!(false),
        "no environment was sent"
    );
    drop(asked);
    // The cluster answers again: finding pods again finishes it.
    f.cluster.set_faults(Default::default());
    b.remote().settle().await.unwrap();
    assert!(f.cluster.pods().is_empty());
    let row = row_of(&f, &id);
    assert_eq!(row.state, RemoteState::Closed);
    assert_eq!(row.reason.as_deref(), Some(reason::POD_MUTATED));
}

/// An instance that is ended for a reason while the cluster does not
/// delete: its row says `stopping` and why before the pod is touched, its
/// connection's task ends, and the pod is deleted by the next look at the
/// pods instead of running until the Hub restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_that_cannot_be_deleted_when_it_fails_is_deleted_at_the_next_look() {
    let mut f = fixture!();
    f.life = Duration::from_secs(3);
    let b = f.backend_with(|c| c.reconcile_every = Duration::from_millis(100));
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    f.cluster.set_faults(openseat_exec::host_pod::Faults {
        fail_delete: true,
        ..Default::default()
    });
    f.cluster
        .inject_container(&pod_name(id.as_str()), "debugger");
    until(Duration::from_secs(10), "the row says why", || async {
        row_of(&f, &id).reason.is_some()
    })
    .await;
    let row = row_of(&f, &id);
    assert_eq!(row.state, RemoteState::Stopping, "{row:?}");
    assert_eq!(row.reason.as_deref(), Some(reason::POD_MUTATED));
    assert_eq!(f.cluster.pods().len(), 1, "the delete failed");
    // Nothing is relayed to a pod that is being ended.
    assert!(!b.probe(&i, &ready_check()).await.passed());
    // A look while the cluster still fails changes nothing.
    b.remote().settle().await.ok();
    assert_eq!(row_of(&f, &id).state, RemoteState::Stopping);
    f.cluster.set_faults(Default::default());
    b.remote().settle().await.unwrap();
    assert!(f.cluster.pods().is_empty(), "deleted without a restart");
    let row = row_of(&f, &id);
    assert_eq!(row.state, RemoteState::Closed);
    assert_eq!(
        row.reason.as_deref(),
        Some(reason::POD_MUTATED),
        "closed with the reason it was ended for"
    );
}

/// A stop that runs beside a start: whenever it comes, the row it closed
/// stays closed and no pod is left for it. An instance the stop came too
/// early for is started, and stopped afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_beside_a_start_leaves_a_closed_row_and_no_pod() {
    let f = fixture!();
    let mut stopped_early = 0;
    for delay_ms in [0u64, 1, 3, 6, 10, 15, 25, 40, 60, 90, 130, 200] {
        let b = Arc::new(f.backend_with(|c| c.connect_wait = Duration::from_millis(200)));
        let spec = f.harness.spec(&[]);
        let id = spec.instance_id.clone();
        let i = InstanceRef::new(id.clone());
        let starting = {
            let b = b.clone();
            tokio::spawn(async move { b.start(spec).await })
        };
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        // The stop sees the row or does not; when it does, the instance is
        // stopped when it returns.
        let seen = f.records.rows().iter().any(|r| r.id == id);
        b.stop(&i, Duration::from_millis(200)).await.expect("stop");
        if seen {
            assert_eq!(
                row_of(&f, &id).state,
                RemoteState::Closed,
                "after {delay_ms} ms: a stop that returned closed the row"
            );
        }
        let started = starting.await.unwrap();
        if seen {
            stopped_early += 1;
            let row = row_of(&f, &id);
            assert_eq!(
                row.state,
                RemoteState::Closed,
                "after {delay_ms} ms: the start did not open the row again ({started:?})"
            );
            // Whatever the start still made is deleted when it returns.
            assert!(
                f.cluster.pods().is_empty(),
                "after {delay_ms} ms: a closed row has no pod ({started:?})"
            );
        } else if started.is_ok() {
            wait_ready(&*b, &i, READY).await;
            b.stop(&i, Duration::from_secs(2)).await.expect("stop");
        }
        assert_eq!(row_of(&f, &id).state, RemoteState::Closed, "{delay_ms} ms");
        assert!(f.cluster.pods().is_empty(), "{delay_ms} ms");
        // And nothing opens it later.
        b.remote().settle().await.unwrap();
        assert_eq!(row_of(&f, &id).state, RemoteState::Closed, "{delay_ms} ms");
    }
    assert!(
        stopped_early >= 3,
        "the stop met a start under way {stopped_early} time(s)"
    );
}

/// A stored reason is a code and nothing else, and the error of a failed
/// start follows from the code: a wrong architecture at first contact is
/// an unusable image, with what was seen kept beside the code.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_architecture_at_first_contact_is_the_wrong_platform() {
    let f = fixture!();
    let b = f.backend();
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    let mut plan = b.pod_plan(&spec);
    plan.expected.architecture = Some("an-architecture-no-node-has".to_owned());
    let err = b.remote().start(&spec, plan).await.expect_err("refused");
    assert_eq!(err.code, ErrorCode::BackendImageWrongPlatform, "{err}");
    assert!(
        err.to_string().contains(reason::IMAGE_WRONG_PLATFORM),
        "{err}"
    );
    let row = row_of(&f, &id);
    assert_eq!(row.state, RemoteState::Closed);
    assert_eq!(row.reason.as_deref(), Some(reason::IMAGE_WRONG_PLATFORM));
    assert_eq!(
        row.reason_detail.as_deref(),
        Some("the agent runs on another architecture")
    );
    assert!(f.cluster.pods().is_empty());
}

/// `agent.epoch_lower` while the row is still this Hub's (C32): no holder
/// the database knows showed the agent that epoch. One that a restored
/// database or a wrong clock explains is gone above, and the instance
/// stays; one beyond that ends the instance, instead of leaving an open
/// row and a pod nobody can ask anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_ahead_of_its_holders_epoch_is_gone_above_or_ended() {
    let f = fixture!();
    let b = f.backend_with(|c| {
        c.backoff_base = Duration::from_millis(50);
        c.backoff_max = Duration::from_millis(200);
        c.reconcile_every = Duration::from_millis(100);
    });
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    let before = row_of(&f, &id);
    let shows = |epoch: u64| {
        let row = row_of(&f, &id);
        let identity = Arc::new(
            f.authorities
                .get()
                .signing()
                .issue(&HubCertSpec {
                    member: "someone-else".to_owned(),
                    installation: INSTALLATION.to_owned(),
                    life: Duration::from_secs(3600),
                })
                .unwrap(),
        );
        let mut p = LinkParams::new(
            row.address.as_deref().unwrap().parse().unwrap(),
            identity,
            id.as_str(),
            epoch,
        );
        p.pin = row.cert_fingerprint.clone();
        p
    };
    // Someone shows the agent an epoch a minute ahead: the agent drops the
    // Hub's connection and refuses its epoch.
    let ahead = before.owner_epoch as u64 + 60_000;
    let other = AgentLink::connect(shows(ahead)).await.expect("accepted");
    drop(other);
    until(Duration::from_secs(10), "taken again above it", || async {
        row_of(&f, &id).owner_epoch as u64 > ahead
            && b.remote().link_status(&id).is_some_and(|s| s.connected)
    })
    .await;
    let raised = row_of(&f, &id);
    assert_eq!(raised.member_id, before.member_id);
    assert_eq!(raised.state, RemoteState::Ready);
    let st = b.remote().link_status(&id).unwrap();
    assert!(!st.superseded, "{st:?}");
    assert!(b.probe(&i, &ready_check()).await.passed());
    assert_eq!(f.cluster.pods().len(), 1);

    // An epoch no clock explains: the Hub cannot follow, and does not
    // leave the pod running unheld.
    let other = AgentLink::connect(shows(u64::MAX / 2))
        .await
        .expect("accepted");
    drop(other);
    until(Duration::from_secs(10), "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    let row = row_of(&f, &id);
    assert_eq!(row.reason.as_deref(), Some(reason::EPOCH_AHEAD));
    assert!(f.cluster.pods().is_empty());
}

// ----- what happens beside a change to a row ------------------------------------

type Beside = Arc<dyn Fn(InstanceId, RemoteChange) -> BoxFuture<'static, ()> + Send + Sync>;

/// The rows in memory, with something that happens just before a change
/// is written: what another holder, or someone at the agent, does between
/// two steps of this Hub.
struct Hooked {
    inner: MemRecords,
    beside: Mutex<Option<Beside>>,
}

impl Hooked {
    fn over(f: &Fixture) -> Arc<Hooked> {
        Arc::new(Hooked {
            inner: f.records.clone(),
            beside: Mutex::new(None),
        })
    }

    fn beside(
        &self,
        hook: impl Fn(InstanceId, RemoteChange) -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) {
        *self.beside.lock().unwrap() = Some(Arc::new(hook));
    }
}

impl RemoteRecords for Hooked {
    fn insert<'a>(&'a self, row: &'a RemoteInstance) -> BoxFuture<'a, Stored<bool>> {
        self.inner.insert(row)
    }
    fn get<'a>(&'a self, id: &'a InstanceId) -> BoxFuture<'a, Stored<Option<RemoteInstance>>> {
        self.inner.get(id)
    }
    fn list<'a>(
        &'a self,
        backend: Option<&'a str>,
        open_only: bool,
    ) -> BoxFuture<'a, Stored<Vec<RemoteInstance>>> {
        self.inner.list(backend, open_only)
    }
    fn change<'a>(
        &'a self,
        id: &'a InstanceId,
        member_id: &'a str,
        epoch: i64,
        change: &'a RemoteChange,
    ) -> BoxFuture<'a, Stored<bool>> {
        Box::pin(async move {
            let hook = self.beside.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook(id.clone(), change.clone()).await;
            }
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
    ) -> BoxFuture<'a, Stored<Option<RemoteInstance>>> {
        self.inner.take(id, from, member_id, owner_name, epoch)
    }
    fn highest_epoch(&self) -> BoxFuture<'_, Stored<i64>> {
        self.inner.highest_epoch()
    }
    fn delete_ended(&self, ended_before: i64) -> BoxFuture<'_, Stored<u64>> {
        self.inner.delete_ended(ended_before)
    }
    fn set_member_pod<'a>(&'a self, row: &'a MemberPod) -> BoxFuture<'a, Stored<()>> {
        self.inner.set_member_pod(row)
    }
    fn member_pod<'a>(&'a self, member_id: &'a str) -> BoxFuture<'a, Stored<Option<MemberPod>>> {
        self.inner.member_pod(member_id)
    }
}

/// The answer to `trust_drop` says what the agent held when it dropped.
/// Whoever can still reach the agent may add an authority right after it:
/// the rotation after a theft asks each agent once more, over a connection
/// made when everything else is done, and an instance whose agent then
/// holds anything but the new authority is replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authority_added_after_the_drop_was_answered_is_seen_and_the_pod_replaced() {
    let f = fixture!();
    let records = Hooked::over(&f);
    let b = f.backend_over(records.clone(), Arc::new(OnlyMember), |c| {
        c.request_timeout = Duration::from_millis(500);
        c.reconcile_every = Duration::from_millis(100);
    });
    let i = started(&f, &b).await;
    let j = started(&f, &b).await;
    let late = AuthorityKey::generate("an authority added late").unwrap();
    let added = Arc::new(Mutex::new(None::<serde_json::Value>));
    {
        let (rows, authorities) = (f.records.clone(), f.authorities.clone());
        let (victim, pem, added) = (j.instance_id.clone(), late.pem().to_owned(), added.clone());
        records.beside(move |id, change| {
            let (rows, authorities) = (rows.clone(), authorities.clone());
            let (victim, pem, added) = (victim.clone(), pem.clone(), added.clone());
            Box::pin(async move {
                // The Hub is about to write that this agent holds the one
                // authority the Hub has: the drop has been answered.
                let set = authorities.get();
                let dropped = matches!(
                    &change,
                    RemoteChange::Trusted { trusted }
                        if set.entries().len() == 1 && *trusted == set.fingerprints()
                );
                if id != victim || !dropped || added.lock().unwrap().is_some() {
                    return;
                }
                let row = rows.get(&id).await.unwrap().unwrap();
                let link = connect_as(&row, set.signing()).await;
                let a = link
                    .request(
                        json!({"type": "trust_add", "certificate": pem}),
                        Duration::from_secs(5),
                    )
                    .await
                    .unwrap();
                *added.lock().unwrap() = Some(serde_json::Value::Object(a));
            })
        });
    }
    let store = MemStore::default();
    let rot = Rotation {
        remote: b.remote(),
        store: &store,
        wait: Duration::from_millis(1500),
    };
    let reports = rot.compromised().await.expect("compromised");
    let new = f.authorities.get().signing().fingerprint().to_owned();
    let a = added.lock().unwrap().clone().expect("the add was made");
    assert_eq!(a["type"], "ok", "the agent took it: {a}");
    let mut both = vec![new.clone(), late.fingerprint().to_owned()];
    both.sort();
    assert_eq!(a["authorities"], json!(both), "{a}");
    // The answer to the drop named the new authority alone, and the row
    // says so; the agent asked afresh says otherwise.
    let gone = row_of(&f, &j.instance_id);
    assert_eq!(gone.trusted, vec![new.clone()], "{gone:?}");
    assert_eq!(gone.state, RemoteState::Closed, "{gone:?}");
    assert_eq!(gone.reason.as_deref(), Some(reason::AUTHORITY_ROTATED));
    assert!(reports[2].replaced.contains(&j.instance_id), "{reports:?}");
    assert_eq!(f.cluster.pods().len(), 1, "its pod is deleted");
    // The other one is kept, on its agent's own word.
    assert_eq!(row_of(&f, &i.instance_id).state, RemoteState::Ready);
    assert_eq!(b.remote().attested(&i.instance_id), Some(vec![new.clone()]));
    assert_eq!(
        b.remote().attest(&i.instance_id).await.unwrap(),
        Some(vec![new])
    );
    assert!(b.probe(&i, &ready_check()).await.passed());
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// A connection to the agent of `row` as whoever holds a key of
/// `authority` makes it.
async fn connect_as(row: &RemoteInstance, authority: &AuthorityKey) -> AgentLink {
    let identity = Arc::new(
        authority
            .issue(&HubCertSpec {
                member: row.member_id.clone(),
                installation: INSTALLATION.to_owned(),
                life: Duration::from_secs(3600),
            })
            .unwrap(),
    );
    let mut p = LinkParams::new(
        row.address.as_deref().unwrap().parse().unwrap(),
        identity,
        row.id.as_str(),
        row.owner_epoch as u64,
    );
    p.pin = row.cert_fingerprint.clone();
    AgentLink::connect(p).await.expect("accepted")
}

/// A row that another holder took between this Hub's look at it and the
/// end it decided on is that holder's, and so is its pod: nothing is
/// written and nothing is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_whose_row_another_holder_took_meanwhile_is_not_deleted() {
    let mut f = fixture!();
    f.life = Duration::from_secs(3);
    let records = Hooked::over(&f);
    let b = f.backend_over(records.clone(), Arc::new(OnlyMember), |c| {
        c.reconcile_every = Duration::from_millis(100);
    });
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    {
        let rows = f.records.clone();
        records.beside(move |id, change| {
            let rows = rows.clone();
            Box::pin(async move {
                // This Hub is about to write that it ends the instance.
                if matches!(
                    change,
                    RemoteChange::Stopping {
                        reason: Some(_),
                        ..
                    }
                ) {
                    let row = rows.get(&id).await.unwrap().unwrap();
                    if row.member_id != "member-elsewhere" {
                        let next = row.owner_epoch + 1;
                        rows.take(
                            &id,
                            (&row.member_id, row.owner_epoch),
                            "member-elsewhere",
                            "elsewhere",
                            next,
                        )
                        .await
                        .unwrap()
                        .expect("taken");
                    }
                }
            })
        });
    }
    // The pod differs from its plan: seen when the connection is renewed.
    f.cluster
        .inject_container(&pod_name(id.as_str()), "debugger");
    until(Duration::from_secs(10), "the row is taken", || async {
        row_of(&f, &id).member_id == "member-elsewhere"
    })
    .await;
    until(Duration::from_secs(5), "this Hub stood down", || async {
        b.remote().link_status(&id).is_none_or(|s| !s.connected)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let row = row_of(&f, &id);
    assert_ne!(row.state, RemoteState::Closed, "{row:?}");
    assert_eq!(
        row.reason, None,
        "nothing of this Hub's is written: {row:?}"
    );
    assert_eq!(f.cluster.pods().len(), 1, "the pod is its holder's");
    f.cluster.vanish(&pod_name(id.as_str()));
}

// ----- an agent that always says `agent.epoch_lower` -----------------------------

/// An agent that refuses every `hello` with `agent.epoch_lower` and names
/// the epoch it was just shown as the highest it has seen.
async fn agent_that_is_always_ahead(
    authority: &AuthorityKey,
    instance: &str,
    nonce: &str,
) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    use openseat_agent::pki::{AgentIdentity, HubVerifier, Trust, provider};
    use openseat_agent::{mux, proto};
    let prov = provider();
    let trust = Arc::new(Trust::new(prov.clone()));
    trust.add_pem(authority.pem()).unwrap();
    let identity = AgentIdentity::generate(instance, nonce).unwrap();
    let verifier = Arc::new(HubVerifier::new(
        trust,
        INSTALLATION.to_owned(),
        prov.clone(),
    ));
    let tls = rustls::ServerConfig::builder_with_provider(prov)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert.clone()], identity.private_key())
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let refused = Arc::new(AtomicUsize::new(0));
    let count = refused.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, count) = (acceptor.clone(), count.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let token = tokio_util::sync::CancellationToken::new();
                let mut m = mux::spawn(tls, yamux::Mode::Server, token.clone());
                let _guard = token.drop_guard();
                let Some(first) = m.inbound.recv().await else {
                    return;
                };
                let (mut rd, mut wr) = tokio::io::split(first);
                let Ok(hello) = proto::read_msg(&mut rd).await else {
                    return;
                };
                let mut v =
                    proto::error_msg("agent.epoch_lower", "a higher epoch was seen", Some(1));
                v["id"] = json!(1);
                v["highest_epoch"] = hello["epoch"].clone();
                count.fetch_add(1, Ordering::SeqCst);
                let _ = proto::write_msg(&mut wr, &v).await;
                let _ = wr.flush().await;
                // The Hub closes when it has read the refusal.
                let mut rest = [0u8; 64];
                let _ = tokio::time::timeout(Duration::from_secs(2), rd.read(&mut rest)).await;
            });
        }
    });
    (addr, refused)
}

/// An agent that answers every epoch with `agent.epoch_lower`, naming the
/// epoch it was shown, cannot make the Hub connect, issue a certificate
/// and write its row as fast as it answers: the first raise is followed at
/// once, and every later one waits as a refusal does (C52).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_is_always_ahead_is_asked_again_only_after_the_wait() {
    let f = fixture!();
    let b = f.backend_with(|c| {
        c.backoff_base = Duration::from_millis(200);
        c.backoff_max = Duration::from_millis(800);
        c.reconcile_every = Duration::from_millis(100);
    });
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    let before = row_of(&f, &id);
    let signing = f.authorities.get().signing().clone();
    let (addr, refused) = agent_that_is_always_ahead(&signing, id.as_str(), &before.nonce).await;
    // The instance's agent is now that one: its row leads there, and the
    // connection to the agent it had ends.
    let mut moved = before.clone();
    moved.address = Some(addr.to_string());
    moved.cert_fingerprint = None;
    f.records.put(moved);
    f.cluster.kill_agent(&pod_name(id.as_str()));
    // The first raise was followed at once; from the second on the wait is
    // 400 ms, then 800 ms each: a handful in three seconds, not as many as
    // the agent can answer.
    until(
        Duration::from_secs(10),
        "refused twice, and waiting",
        || async {
            b.remote()
                .link_status(&id)
                .is_some_and(|s| s.refusals >= 2 && s.retry_in.is_some())
        },
    )
    .await;
    let st = b.remote().link_status(&id).unwrap();
    assert!(
        st.last_error
            .as_deref()
            .is_some_and(|e| e.contains("epoch")),
        "{st:?}"
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    let n = refused.load(Ordering::SeqCst);
    assert!((4..=8).contains(&n), "{n} connections");
    let row = row_of(&f, &id);
    assert_eq!(row.state, before.state, "{row:?}");
    let raised = (row.owner_epoch - before.owner_epoch) as usize;
    assert!(raised >= 2 && raised <= n, "{raised} raises, {n} refusals");
    f.cluster.vanish(&pod_name(id.as_str()));
}

const IMAGE_A: &str = "sha256:b116e1f5a0c9d4e2a7b3c8d6e5f40112233445566778899aabbccddeeff00112";
const IMAGE_B: &str = "sha256:c227e1f5a0c9d4e2a7b3c8d6e5f40112233445566778899aabbccddeeff00112";

fn name_image(f: &Fixture, id: Option<&str>) {
    let mut faults = f.cluster.faults();
    faults.image_id = id.map(str::to_owned);
    f.cluster.set_faults(faults);
}

/// [C58] A start whose plan expects an image id waits until the node
/// names the image its application runs, and sends the environment only
/// then; a node that names another image is `backend.image_changed`, and
/// one that never names any is no start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_waits_for_the_image_id_and_refuses_another_image() {
    let f = fixture!();
    let a = f.backend_with(|c| c.startup_timeout = Duration::from_secs(20));
    let planned = |spec: &openseat_types::spec::InstanceSpec| {
        let mut plan = a.pod_plan(spec);
        plan.expected.image_id = Some(IMAGE_A.to_owned());
        plan
    };

    // The node names the image a while after the pod runs.
    let wait = Duration::from_millis(600);
    let cluster = f.cluster.clone();
    let named = tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        let mut faults = cluster.faults();
        faults.image_id = Some(IMAGE_A.to_owned());
        cluster.set_faults(faults);
    });
    let spec = f.harness.spec(&[]);
    let began = Instant::now();
    a.remote()
        .start(&spec, planned(&spec))
        .await
        .expect("it starts once the image is named");
    assert!(began.elapsed() >= wait, "it waited for the image's id");
    named.await.unwrap();
    let first = InstanceRef::new(spec.instance_id.clone());
    wait_ready(&a, &first, READY).await;

    // Another image under the same reference: stopped before the
    // environment, and no crash of the application.
    name_image(&f, Some(IMAGE_B));
    let spec = f.harness.spec(&[]);
    let error = a.remote().start(&spec, planned(&spec)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendImageChanged, "{error}");
    assert!(error.message.contains("sha256:c227"), "{error}");
    assert!(!reason::counts_as_crash(reason::IMAGE_CHANGED));
    let row = row_of(&f, &spec.instance_id);
    assert_eq!(row.reason.as_deref(), Some(reason::IMAGE_CHANGED));
    assert_eq!(
        f.cluster.pods().len(),
        1,
        "the pod of the other image is deleted"
    );

    // A node that never names the image: not started, and not trusted.
    name_image(&f, None);
    let hurried = f.backend_with(|c| c.startup_timeout = Duration::from_secs(2));
    let spec = f.harness.spec(&[]);
    let error = hurried
        .remote()
        .start(&spec, planned(&spec))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendRuntimeUnavailable, "{error}");
    assert!(error.message.contains("did not say which image"), "{error}");
    name_image(&f, Some(IMAGE_A));
    a.stop(&first, Duration::from_secs(5)).await.unwrap();
}

/// [C58] On a reconnection the pod is compared again, its image too: a
/// status that names no image is no answer, so the connection is not
/// used and the pod is asked again; when the node then names another
/// image, the instance is ended as `backend.image_changed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reconnection_waits_for_the_image_id_too() {
    let f = fixture!();
    let a = f.backend();
    name_image(&f, Some(IMAGE_A));
    let spec = f.harness.spec(&[]);
    let mut plan = a.pod_plan(&spec);
    plan.expected.image_id = Some(IMAGE_A.to_owned());
    a.remote().start(&spec, plan).await.expect("start");
    let id = spec.instance_id.clone();
    wait_ready(&a, &InstanceRef::new(id.clone()), READY).await;
    drop(a);

    // The Hub starts again while the node names no image for the pod.
    name_image(&f, None);
    let b = f.backend();
    b.remote().settle().await.expect("settle");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let row = row_of(&f, &id);
    assert_ne!(
        row.state,
        RemoteState::Closed,
        "nothing was decided: {row:?}"
    );
    assert_eq!(f.cluster.pods().len(), 1);
    // The node names another image: the pod is not the one examined.
    name_image(&f, Some(IMAGE_B));
    until(READY, "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    let row = row_of(&f, &id);
    assert_eq!(
        row.reason.as_deref(),
        Some(reason::IMAGE_CHANGED),
        "{row:?}"
    );
    assert!(f.cluster.pods().is_empty());
}

/// The listed reference of the tests' image, by its digest, and the tag
/// another namespace's pod pulled it by.
const LISTED_DIGEST: &str =
    "sha256:18a04cd1393d775eef9deed761c9440b8c1106cbed88b315d68dcb7249286623";
const PULLED_TAG: &str = "registry.example.com/content/python:3.13";

/// The node names the application's image by a tag, with `imageID`
/// beside it (`<repository>@<digest>`), and no id.
fn name_by_tag(f: &Fixture, digest: &str) {
    let mut faults = f.cluster.faults();
    faults.image_id = None;
    faults.image_tag = Some(PULLED_TAG.to_owned());
    faults.image_digest_ref = Some(format!("registry.example.com/content/python@{digest}"));
    f.cluster.set_faults(faults);
}

/// [C58, review of 6.1-H] A running instance survives a tag of its image
/// that another namespace's pod pulled later: at the Hub's restart the
/// node's status names the tag, the pod's spec still names the image sent
/// by digest, and the instance is kept with a warning, not ended as
/// `backend.image_changed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_instance_survives_a_tag_pulled_later_by_another_pod() {
    let f = fixture!();
    let a = f.backend();
    name_image(&f, Some(IMAGE_A));
    let spec = f.harness.spec(&[]);
    let mut plan = a.pod_plan(&spec);
    plan.expected.image_id = Some(IMAGE_A.to_owned());
    plan.expected.image_digests = vec![LISTED_DIGEST.to_owned()];
    a.remote().start(&spec, plan).await.expect("start");
    let id = spec.instance_id.clone();
    let instance = InstanceRef::new(id.clone());
    wait_ready(&a, &instance, READY).await;
    assert_eq!(a.remote().link_status(&id).unwrap().image_warning, None);
    drop(a);

    // Another namespace pulls a tag of the image; the Hub starts again.
    // A digest that is none of the image's is no matter here: the spec
    // is as it was sent.
    name_by_tag(&f, &IMAGE_B.replace("c227", "d338"));
    let b = f.backend();
    b.remote().settle().await.expect("settle");
    until(READY, "the connection is accepted", || async {
        b.remote().link_status(&id).is_some_and(|s| s.connected)
    })
    .await;
    let st = b.remote().link_status(&id).unwrap();
    let warning = st.image_warning.expect("a warning");
    assert!(
        warning.contains("names the image by a tag")
            && warning.contains(PULLED_TAG)
            && warning.contains("still runs the image sent by digest"),
        "{warning}"
    );
    let row = row_of(&f, &id);
    assert_eq!(row.state, RemoteState::Ready, "{row:?}");
    assert_eq!(row.reason, None, "{row:?}");
    assert_eq!(f.cluster.pods().len(), 1);
    b.stop(&instance, Duration::from_secs(5)).await.unwrap();
}

/// [C58, review of 6.1-H] At a start the node may name the image by a tag
/// already: the instance starts, with the warning, when the status's
/// `imageID` names a digest the image was examined by, and is
/// `backend.image_changed` with the tag named as the cause when it names
/// none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_takes_a_tag_only_with_a_digest_the_image_was_examined_by() {
    let f = fixture!();
    let a = f.backend_with(|c| c.startup_timeout = Duration::from_secs(20));
    let planned = |spec: &openseat_types::spec::InstanceSpec| {
        let mut plan = a.pod_plan(spec);
        plan.expected.image_id = Some(IMAGE_A.to_owned());
        plan.expected.image_digests = vec![LISTED_DIGEST.to_owned()];
        plan
    };
    name_by_tag(&f, LISTED_DIGEST);
    let spec = f.harness.spec(&[]);
    a.remote()
        .start(&spec, planned(&spec))
        .await
        .expect("the examined image, by the digest it is listed by");
    let first = spec.instance_id.clone();
    wait_ready(&a, &InstanceRef::new(first.clone()), READY).await;
    let warning = a.remote().link_status(&first).unwrap().image_warning;
    assert!(
        warning
            .as_deref()
            .is_some_and(|w| w.contains("names the image by a tag")),
        "{warning:?}"
    );

    name_by_tag(&f, &IMAGE_B.replace("c227", "d338"));
    let spec = f.harness.spec(&[]);
    let error = a.remote().start(&spec, planned(&spec)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendImageChanged, "{error}");
    assert!(
        error.message.contains("names the image by a tag")
            && error.message.contains("names none of the digests"),
        "{error}"
    );
    name_image(&f, Some(IMAGE_A));
    a.stop(&InstanceRef::new(first), Duration::from_secs(5))
        .await
        .unwrap();
}

/// [C58] A reconnection does not wait for ever: a running pod whose node
/// never names the image is asked again for as long as a start waits for
/// the image's id, and is then ended with the reason a start would give,
/// `backend.runtime_unavailable`, and its pod deleted. (Before, it was
/// asked at the back-off without end.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reconnection_to_a_pod_that_never_names_its_image_ends() {
    let f = fixture!();
    let a = f.backend();
    name_image(&f, Some(IMAGE_A));
    let spec = f.harness.spec(&[]);
    let mut plan = a.pod_plan(&spec);
    plan.expected.image_id = Some(IMAGE_A.to_owned());
    a.remote().start(&spec, plan).await.expect("start");
    let id = spec.instance_id.clone();
    wait_ready(&a, &InstanceRef::new(id.clone()), READY).await;
    drop(a);

    name_image(&f, None);
    let bound = Duration::from_secs(2);
    let b = f.backend_with(|c| {
        c.startup_timeout = bound;
        c.backoff_base = Duration::from_millis(100);
        c.backoff_max = Duration::from_millis(300);
    });
    let began = Instant::now();
    b.remote().settle().await.expect("settle");
    tokio::time::sleep(bound / 2).await;
    let row = row_of(&f, &id);
    assert_ne!(
        row.state,
        RemoteState::Closed,
        "within the bound nothing is decided: {row:?}"
    );
    until(READY, "the row is closed", || async {
        row_of(&f, &id).state == RemoteState::Closed
    })
    .await;
    assert!(began.elapsed() >= bound, "{:?}", began.elapsed());
    let row = row_of(&f, &id);
    assert_eq!(
        row.reason.as_deref(),
        Some(reason::RUNTIME_UNAVAILABLE),
        "{row:?}"
    );
    assert!(
        row.reason_detail
            .as_deref()
            .unwrap_or("")
            .contains("did not say which image"),
        "{row:?}"
    );
    assert!(f.cluster.pods().is_empty(), "the pod is deleted");
}

// ----- standing down where copies of the database can exist (6.4-D, C96) -----

/// `agent.epoch_lower` for a row this Hub holds, on a Hub outside the
/// cluster or one whose `hub.lock` is exclusive: another copy of the
/// database may have shown the agent its epoch. The Hub stands down: it
/// raises no epoch, ends nothing and deletes nothing, the instance is
/// unknown to it, it makes and deletes no pod on the backend any more,
/// and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_saw_a_higher_epoch_makes_a_hub_that_may_have_a_copy_stand_down() {
    let f = fixture!();
    let b = f.backend_with(|c| {
        c.backoff_base = Duration::from_millis(50);
        c.backoff_max = Duration::from_millis(200);
        c.reconcile_every = Duration::from_millis(100);
        c.stand_down = true;
    });
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    let before = row_of(&f, &id);
    assert_eq!(b.remote().stood_down(), None);
    // Another copy's Hub shows the agent an epoch a minute ahead: the
    // agent drops this Hub's connection and refuses its epoch.
    let row = row_of(&f, &id);
    let identity = Arc::new(
        f.authorities
            .get()
            .signing()
            .issue(&HubCertSpec {
                member: "another-copy".to_owned(),
                installation: INSTALLATION.to_owned(),
                life: Duration::from_secs(3600),
            })
            .unwrap(),
    );
    let mut p = LinkParams::new(
        row.address.as_deref().unwrap().parse().unwrap(),
        identity,
        id.as_str(),
        before.owner_epoch as u64 + 60_000,
    );
    p.pin = row.cert_fingerprint.clone();
    let other = AgentLink::connect(p).await.expect("accepted");
    until(Duration::from_secs(10), "stood down", || async {
        b.remote().stood_down().is_some()
    })
    .await;
    // Some time for anything it would still do.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let after = row_of(&f, &id);
    assert_eq!(after.owner_epoch, before.owner_epoch, "no epoch was raised");
    assert_eq!(after.member_id, before.member_id);
    assert_eq!(after.state, before.state, "nothing was ended: {after:?}");
    assert_eq!(after.reason, None);
    assert_eq!(f.cluster.pods().len(), 1, "the pod was not deleted");
    let st = b.remote().link_status(&id).unwrap();
    assert!(st.superseded && !st.connected, "{st:?}");
    let why = b.remote().stood_down().unwrap();
    assert!(
        why.contains("another Hub has spoken to pods of this installation with a higher epoch"),
        "{why}"
    );
    // Creates and deletes on the backend stop: a new instance is refused
    // before any row is written, and a stop deletes no pod.
    let rows = f.records.rows().len();
    let refused = b.start(f.harness.spec(&[])).await.unwrap_err();
    assert!(refused.message.contains("stood down"), "{refused:?}");
    assert_eq!(f.records.rows().len(), rows);
    assert_eq!(f.cluster.pods().len(), 1);
    let _ = b.stop(&i, Duration::from_millis(100)).await;
    assert_eq!(
        f.cluster.pods().len(),
        1,
        "the pod is left to the other Hub"
    );
    drop(other);
    f.cluster.vanish(&pod_name(id.as_str()));
}

/// The gate of `hub.lock` (C89) before `env` and `stop`: once the last
/// confirmation that succeeded was issued 20 s ago, no environment is
/// handed over and no stop is asked. A start then ends without its
/// environment; a stop does nothing and is asked again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_environment_and_no_stop_go_to_an_agent_while_the_gate_is_shut() {
    let at = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
    let read = Arc::clone(&at);
    let fence = openseat_types::fence::Fence::new(
        "hub.lock",
        Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst))),
    );
    fence.confirmed(fence.now());
    let f = fixture!();
    let gate = fence.clone();
    let b = f.backend_with(move |c| c.fence = Some(gate));
    let i = started(&f, &b).await;
    let id = i.instance_id.clone();
    // The gate shuts.
    at.fetch_add(20_000, Ordering::SeqCst);
    let refused = b.stop(&i, Duration::from_secs(1)).await.unwrap_err();
    assert!(refused.message.contains("hub.lock"), "{refused:?}");
    assert_eq!(f.cluster.pods().len(), 1, "nothing of the stop was done");
    assert!(
        b.probe(&i, &ready_check()).await.passed(),
        "the workload runs"
    );
    let refused = b.start(f.harness.spec(&[])).await.unwrap_err();
    assert!(refused.message.contains("hub.lock"), "{refused:?}");
    let second = f
        .records
        .rows()
        .into_iter()
        .find(|r| r.id != id)
        .expect("the second start's row");
    assert_eq!(second.state, RemoteState::Closed);
    assert_eq!(second.reason.as_deref(), Some(reason::RUNTIME_UNAVAILABLE));
    // Confirmed again: the stop is asked and done.
    fence.confirmed(fence.now());
    b.stop(&i, Duration::from_secs(1)).await.unwrap();
    assert!(f.cluster.pods().is_empty());
}

/// C89: the gate is asked again right before the `stop` is written, after
/// the wait for the connection that the machine makes before it. Here the
/// gate is open when the stop begins and shut when its bytes would be
/// written: the stop is not sent, and is asked again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_is_not_written_when_the_gate_shut_while_it_waited_for_the_connection() {
    use std::sync::atomic::AtomicI64;
    // Reads of the clock that still say the gate is open.
    let open_reads = Arc::new(AtomicI64::new(i64::MAX / 2));
    let reads = Arc::clone(&open_reads);
    let fence = openseat_types::fence::Fence::new(
        "hub.lock",
        Arc::new(move || {
            let left = reads.fetch_sub(1, Ordering::SeqCst);
            Duration::from_millis(if left > 0 { 1_000_000 } else { 1_020_000 })
        }),
    );
    fence.confirmed(fence.now());
    let f = fixture!();
    let gate = fence.clone();
    let b = f.backend_with(move |c| c.fence = Some(gate));
    let i = started(&f, &b).await;
    // One more read says open (the check at the start of the stop); the
    // next, right before the write, says shut.
    open_reads.store(1, Ordering::SeqCst);
    let refused = b.stop(&i, Duration::from_secs(1)).await.unwrap_err();
    assert!(
        refused.message.contains("nothing was sent to the agent"),
        "{refused:?}"
    );
    assert_eq!(f.cluster.pods().len(), 1, "nothing of the stop was done");
    assert!(
        b.probe(&i, &ready_check()).await.passed(),
        "the workload runs: the agent was not asked to stop it"
    );
    open_reads.store(i64::MAX / 2, Ordering::SeqCst);
    b.stop(&i, Duration::from_secs(1)).await.unwrap();
    assert!(f.cluster.pods().is_empty());
}

/// C89: no authority is given to an agent (`trust_add`), and none taken
/// from it, while the gate of `hub.lock` is shut: the first step of a
/// rotation answers that the agent did not answer, and the row says what
/// the agent still trusts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_authority_is_given_to_an_agent_while_the_gate_is_shut() {
    let at = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
    let read = Arc::clone(&at);
    let fence = openseat_types::fence::Fence::new(
        "hub.lock",
        Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst))),
    );
    fence.confirmed(fence.now());
    let f = fixture!();
    let gate = fence.clone();
    let b = f.backend_with(move |c| {
        c.request_timeout = Duration::from_millis(500);
        c.reconcile_every = Duration::from_millis(100);
        c.fence = Some(gate);
    });
    let i = started(&f, &b).await;
    let before = row_of(&f, &i.instance_id).trusted;
    let store = MemStore::default();
    let rot = Rotation {
        remote: b.remote(),
        store: &store,
        wait: Duration::from_millis(500),
    };
    at.fetch_add(20_000, Ordering::SeqCst);
    let shut = rot.step1().await.expect("step 1 answers");
    assert!(shut.confirmed.is_empty(), "{shut:?}");
    assert_eq!(shut.unanswered, vec![i.instance_id.clone()], "{shut:?}");
    assert_eq!(row_of(&f, &i.instance_id).trusted, before);
    // Confirmed again, the same step reaches the agent.
    fence.confirmed(fence.now());
    let done = rot.step1().await.expect("step 1");
    assert_eq!(done.confirmed, vec![i.instance_id.clone()], "{done:?}");
    assert_eq!(row_of(&f, &i.instance_id).trusted.len(), before.len() + 1);
}
