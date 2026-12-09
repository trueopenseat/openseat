//! The janitor (stage 5, piece 5.2a3): a pass that declares a member
//! whose heartbeat stopped and cleans after it, the rule of the janitor's
//! own heartbeats, the lease it works under, and the second wait counted
//! again by a holder that lost the lease.
//!
//! A pass that declares needs two members that are not ended at once,
//! which only a database that several Hubs share has: those tests run on
//! PostgreSQL (`OPENSEAT_TEST_POSTGRES`), and on SQLite say that they are
//! skipped. The decision of a pass is tested by itself in the module.

mod common;

use common::*;
use openseat_deploy::janitor::{self, Janitor, MemberView, Times};
use openseat_store::model::{DeploymentState, MemberState, NodeId};
use openseat_store::repo::{DeploymentRepo, EventRepo, LeaseRepo, MemberRepo};
use openseat_store::testing_postgres::StoreAt;
use openseat_types::error::ErrorCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// The member a test's janitor works as, with its rule of heartbeats and
/// whether it may work set by the test.
struct View {
    id: NodeId,
    on_time: AtomicBool,
    works: AtomicBool,
}

impl MemberView for View {
    fn id(&self) -> NodeId {
        self.id.clone()
    }
    fn beats_on_time(&self) -> bool {
        self.on_time.load(Ordering::SeqCst)
    }
    fn can_work(&self) -> bool {
        self.works.load(Ordering::SeqCst)
    }
}

fn view() -> Arc<View> {
    Arc::new(View {
        id: NodeId(config().node_id),
        on_time: AtomicBool::new(true),
        works: AtomicBool::new(true),
    })
}

/// A node timeout a test can wait out.
const TIMEOUT: Duration = Duration::from_millis(1500);

fn times() -> Times {
    Times {
        node_timeout: TIMEOUT,
        run_grace: Duration::from_secs(120),
    }
}

/// The janitor's own clock, moved by the test.
fn own_clock() -> (Arc<AtomicU64>, janitor::OwnClock) {
    let at = Arc::new(AtomicU64::new(10_000_000));
    let read = Arc::clone(&at);
    (
        at,
        Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst))),
    )
}

/// Whether the test runs: on Postgres only, with a line otherwise.
fn several_members(hub: &Hub, test: &str) -> bool {
    if matches!(&*hub.host.at, StoreAt::Sqlite(_)) {
        eprintln!("SKIPPED on SQLite (two members that are not ended at once): {test}");
        return false;
    }
    true
}

/// A deployment of the member `node`, left unfinished as a node that
/// stopped answering leaves it.
async fn left_unfinished(hub: &Hub, node: &str, space: &str) -> openseat_types::id::DeploymentId {
    let as_node = Hub::on(
        hub.host.clone(),
        openseat_deploy::DeployConfig {
            node_id: node.into(),
            ..config()
        },
    );
    let project = project(space, "");
    let space = as_node.space(space).await;
    let done = as_node
        .deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let mut row = hub.store.deployment(done.id).await.unwrap().unwrap();
    row.state = DeploymentState::Restoring;
    row.finished_at = None;
    row.version_id = None;
    hub.store
        .update_deployment(&row, DeploymentState::Succeeded)
        .await
        .unwrap();
    // The log as the node that drove it never wrote its end: here none.
    let _ = std::fs::remove_file(
        hub.layout
            .deployment_logs()
            .join(format!("{}.log", done.id)),
    );
    done.id
}

async fn gone_events(hub: &Hub) -> usize {
    hub.store
        .list_events(None, None, 500)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "node.gone")
        .count()
}

/// [5.2a3, G-2, G-6] A pass end to end, with two other members and a
/// short node timeout: no pass judges while the janitor's own heartbeats
/// were late; then the silent member is declared and cleaned in the same
/// pass, `node.gone` is recorded once, its deployment fails with
/// `deploy.interrupted` and gets the last line of its log and the event
/// `deployment.failed` (C118(4)); a member with a fresh heartbeat is not
/// touched, nor is the janitor's own member.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_member_is_declared_then_cleaned_and_its_deployment_fails_interrupted() {
    let hub = Hub::new().await;
    if !several_members(&hub, "a_silent_member_is_declared_then_cleaned") {
        return;
    }
    let store = &hub.store.inner;
    join_member_as(store, "silent-1", "silent", false).await;
    join_member_as(store, "fresh-1", "fresh", false).await;
    let deployment = left_unfinished(&hub, "silent-1", "sales").await;
    tokio::time::sleep(TIMEOUT + Duration::from_millis(200)).await;
    let fresh = NodeId("fresh-1".into());
    let silent = NodeId("silent-1".into());
    store.beat(&fresh, None).await.unwrap();

    let me = view();
    let as_view: Arc<dyn MemberView> = me.clone();
    let (_, clock) = own_clock();
    let mut janitor = Janitor::with_clock(&hub.deployer, &as_view, times(), clock);

    // Its own heartbeats were late: it holds the lease and judges nobody.
    me.on_time.store(false, Ordering::SeqCst);
    let report = janitor.pass().await;
    assert!(report.held, "{report:?}");
    assert!(!report.judged);
    assert!(report.declared.is_empty());
    let row = store.member(&silent).await.unwrap().unwrap();
    assert!(!row.state.is_ended(), "{row:?}");

    // On time: declared, and cleaned in the same pass.
    me.on_time.store(true, Ordering::SeqCst);
    store.beat(&fresh, None).await.unwrap();
    let report = janitor.pass().await;
    assert!(report.judged);
    assert_eq!(report.declared, vec![silent.clone()], "{report:?}");
    assert_eq!(report.cleaned.len(), 1, "{report:?}");
    assert_eq!(report.cleaned[0].0, silent);
    assert_eq!(report.cleaned[0].1.deployments, vec![deployment]);
    let row = store.member(&silent).await.unwrap().unwrap();
    assert_eq!(row.state, MemberState::Gone);
    assert!(row.cleaned_at.is_some());
    assert!(
        janitor.waits().counts(&silent),
        "its second wait is counted"
    );
    let failed = hub.store.deployment(deployment).await.unwrap().unwrap();
    assert_eq!(failed.state, DeploymentState::Failed);
    assert_eq!(failed.error_code, Some(ErrorCode::DeployInterrupted));
    let result = hub
        .deployer
        .logs()
        .result(deployment)
        .expect("the log's last line");
    assert_eq!(
        result.error.map(|error| error.code),
        Some(ErrorCode::DeployInterrupted)
    );
    let event = hub
        .events
        .last("deployment.failed")
        .expect("the event deployment.failed");
    assert_eq!(event.detail["deployment"], deployment.to_string());
    assert_eq!(gone_events(&hub).await, 1);
    // The fresh member and the janitor's own are untouched.
    for id in [&fresh, &me.id] {
        let row = store.member(id).await.unwrap().unwrap();
        assert!(!row.state.is_ended(), "{row:?}");
    }

    // A later pass cleans nothing again.
    store.beat(&fresh, None).await.unwrap();
    let report = janitor.pass().await;
    assert!(
        report.declared.is_empty() && report.cleaned.is_empty(),
        "{report:?}"
    );
    assert_eq!(gone_events(&hub).await, 1);
}

/// [5.2a3, C5, C118(2)] Nothing commits once the lease is another
/// member's, and every count of the second wait starts again: after the
/// lease moved, and after a renewal that came later than 20 s on the
/// janitor's own clock. A node that may not work holds no lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_janitor_without_its_lease_writes_nothing_and_counts_again() {
    let hub = Hub::new().await;
    if !several_members(&hub, "a_janitor_without_its_lease_writes_nothing") {
        return;
    }
    let store = &hub.store.inner;
    join_member_as(store, "other-1", "other", false).await;
    join_member_as(store, "silent-1", "silent", false).await;
    let other = NodeId("other-1".into());
    let silent = NodeId("silent-1".into());
    let me = view();
    let as_view: Arc<dyn MemberView> = me.clone();
    let (clock, own) = own_clock();
    let mut janitor = Janitor::with_clock(&hub.deployer, &as_view, times(), own);

    // The first pass declares the silent member, and counts its wait.
    tokio::time::sleep(TIMEOUT + Duration::from_millis(200)).await;
    store.beat(&other, None).await.unwrap();
    let report = janitor.pass().await;
    assert_eq!(report.declared, vec![silent.clone()]);
    let first = janitor.waits().seen_at(&silent).unwrap();
    clock.fetch_add(5_000, Ordering::SeqCst);
    janitor.pass().await;
    assert_eq!(janitor.waits().seen_at(&silent), Some(first));

    // A renewal more than 20 s after the last one: counted again.
    clock.fetch_add(21_000, Ordering::SeqCst);
    let report = janitor.pass().await;
    assert!(report.held);
    assert_eq!(
        janitor.waits().seen_for(&silent),
        Some(Duration::ZERO),
        "the count started again"
    );

    // The lease moves to another member: this janitor holds nothing,
    // declares nothing, and forgets its counts.
    let lease = janitor.lease().unwrap().clone();
    store.drop_lease(&lease).await.unwrap();
    let taken = store
        .hold_lease(janitor::LEASE, &other, Duration::from_secs(60))
        .await
        .unwrap();
    assert!(matches!(
        taken,
        openseat_store::model::Leased::Held(ref held) if held.holder == other
    ));
    join_member_as(store, "silent-2", "silent2", false).await;
    tokio::time::sleep(TIMEOUT + Duration::from_millis(200)).await;
    let report = janitor.pass().await;
    assert!(!report.held, "{report:?}");
    assert!(report.declared.is_empty());
    assert!(janitor.waits().is_empty());
    let row = store
        .member(&NodeId("silent-2".into()))
        .await
        .unwrap()
        .unwrap();
    assert!(!row.state.is_ended(), "nothing was declared: {row:?}");
    // A write with the lease it held is refused.
    assert!(
        !store
            .declare_gone(&NodeId("silent-2".into()), 0, &lease)
            .await
            .unwrap()
    );

    // A node that may not work takes no lease.
    if let openseat_store::model::Leased::Held(held) = taken {
        store.drop_lease(&held).await.unwrap();
    }
    me.works.store(false, Ordering::SeqCst);
    let report = janitor.pass().await;
    assert!(!report.held);
    assert!(
        matches!(
            store
                .hold_lease(janitor::LEASE, &other, Duration::from_secs(60))
                .await
                .unwrap(),
            openseat_store::model::Leased::Held(ref held) if held.holder == other
        ),
        "the lease is free for another"
    );
}

/// [5.2a3, C90, C106] With one member on its database the janitor holds
/// its lease and finds nothing to declare or clean: on SQLite a join
/// cleans every other row itself, and on PostgreSQL a build that admits
/// one member lets no second one in. Its own member is never judged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_one_member_a_pass_declares_and_cleans_nothing() {
    let hub = Hub::new().await;
    let me = view();
    let as_view: Arc<dyn MemberView> = me.clone();
    let (_, own) = own_clock();
    let mut janitor = Janitor::with_clock(
        &hub.deployer,
        &as_view,
        Times {
            node_timeout: Duration::ZERO,
            ..times()
        },
        own,
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    let report = janitor.pass().await;
    assert!(report.held, "{report:?}");
    assert!(report.judged);
    assert!(report.declared.is_empty(), "{report:?}");
    assert!(report.cleaned.is_empty(), "{report:?}");
    let row = hub.store.member(&me.id).await.unwrap().unwrap();
    assert_eq!(row.state, MemberState::Active);
    // Once nothing else holds the member, the janitor does nothing.
    drop(as_view);
    drop(me);
    assert!(!janitor.pass().await.held);
}
