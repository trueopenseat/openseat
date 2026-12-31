//! The janitor (stage 5, piece 5.2a3): a pass that declares a member
//! whose heartbeat stopped and cleans after it, the rule of the janitor's
//! own heartbeats, the lease it works under, and the second wait counted
//! again by a holder that lost the lease; and the ends that are owed
//! to the deployments a cleaning failed, written by the one writer of
//! such ends, once, whoever cleaned and wherever the log is (C125(2)).
//!
//! A pass that declares needs two members that are not ended at once,
//! which only a database that several Hubs share has: those tests run on
//! PostgreSQL (`OPENSEAT_TEST_POSTGRES`), and on SQLite say that they are
//! skipped. The decision of a pass is tested by itself in the module.

mod common;

use common::*;
use openseat_deploy::janitor::{self, Janitor, MemberView, Times};
use openseat_store::model::{DeploymentState, MemberState, NodeId};
use openseat_store::repo::{DeploymentRepo, EventRepo, LeaseRepo, MemberRepo, PlacementRepo};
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
    /// A clock that is moved on by `jump` ms when the janitor asks
    /// about the heartbeats: between its renewal and its acts.
    clock: std::sync::Mutex<Option<Arc<AtomicU64>>>,
    jump: AtomicU64,
}

impl MemberView for View {
    fn id(&self) -> NodeId {
        self.id.clone()
    }
    fn beats_on_time(&self, _database_now: i64) -> bool {
        if let Some(clock) = self.clock.lock().unwrap().as_ref() {
            clock.fetch_add(self.jump.load(Ordering::SeqCst), Ordering::SeqCst);
        }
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
        clock: std::sync::Mutex::new(None),
        jump: AtomicU64::new(0),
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
    // The log as the node that drove it left it: cut while the
    // environment was restored, with no end.
    let path = hub.deployer.logs().path(done.id);
    let text = std::fs::read_to_string(&path).unwrap();
    let cut = text
        .lines()
        .position(|line| line.contains("\"restore\"") && line.contains("\"started\""))
        .expect("the log has the phase restore");
    let kept: Vec<&str> = text.lines().take(cut + 1).collect();
    std::fs::write(&path, kept.join("\n") + "\n").unwrap();
    hub.deployer.logs().close(done.id);
    done.id
}

/// How many events `deployment.failed` that name the deployment the
/// database holds: what every node reads.
async fn stored_failures_of(hub: &Hub, id: openseat_types::id::DeploymentId) -> usize {
    hub.store
        .list_events(None, None, 1000)
        .await
        .unwrap()
        .iter()
        .filter(|event| {
            event.kind == "deployment.failed" && event.detail["deployment"] == id.to_string()
        })
        .count()
}

/// How many events `deployment.failed` that name the deployment this
/// process recorded.
fn failures_of(hub: &Hub, id: openseat_types::id::DeploymentId) -> usize {
    hub.events
        .all()
        .iter()
        .filter(|event| {
            event.kind == "deployment.failed" && event.detail["deployment"] == id.to_string()
        })
        .count()
}

/// The lines of a deployment's log file.
fn log_lines(hub: &Hub, id: openseat_types::id::DeploymentId) -> Vec<String> {
    std::fs::read_to_string(hub.deployer.logs().path(id))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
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

/// [6.3-A, C34] A pass that cleans a member tells what was given to tell
/// it (the Hub, which takes up the pods the cleaning gave this member),
/// with the members it cleaned, once; a pass that cleans nobody tells
/// nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_that_cleans_a_member_tells_whom_it_cleaned() {
    let hub = Hub::new().await;
    if !several_members(&hub, "a_pass_that_cleans_a_member_tells_whom_it_cleaned") {
        return;
    }
    let store = &hub.store.inner;
    join_member_as(store, "silent-1", "silent", false).await;
    tokio::time::sleep(TIMEOUT + Duration::from_millis(200)).await;
    let me = view();
    let as_view: Arc<dyn MemberView> = me.clone();
    let (_, clock) = own_clock();
    type Told = Vec<(NodeId, Vec<openseat_types::id::InstanceId>)>;
    let told: Arc<std::sync::Mutex<Vec<Told>>> = Arc::default();
    let mut janitor = Janitor::with_clock(&hub.deployer, &as_view, times(), clock).after_clean({
        let told = Arc::clone(&told);
        Arc::new(move |cleaned: Told| told.lock().unwrap().push(cleaned))
    });
    let report = janitor.pass().await;
    assert_eq!(report.cleaned.len(), 1, "{report:?}");
    assert_eq!(
        *told.lock().unwrap(),
        vec![vec![(NodeId("silent-1".into()), Vec::new())]],
        "with the rows it gave: none here"
    );
    let report = janitor.pass().await;
    assert!(report.cleaned.is_empty(), "{report:?}");
    assert_eq!(told.lock().unwrap().len(), 1, "told once");
}

/// [5.2a3, G-2, G-6] A pass end to end, with two other members and a
/// short node timeout: no pass judges while the janitor's own heartbeats
/// were late; then the silent member is declared and cleaned in the same
/// pass, `node.gone` is recorded once, its deployment fails with
/// `deploy.interrupted` and gets what any other interrupted deployment
/// gets (C118(4), C125(2)): the event `deployment.failed`, once, and in
/// its log, which is in this node's directory, the phase that failed,
/// the mark and the result with that phase. A member with a fresh
/// heartbeat is not touched, nor is the janitor's own member.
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
    assert_eq!(report.ends, vec![deployment], "{report:?}");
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
    let error = result.error.expect("the result's error");
    assert_eq!(error.code, ErrorCode::DeployInterrupted);
    assert_eq!(error.phase, Some(openseat_types::api::Phase::Restore));
    // The phase that failed, the mark, the result: the last three.
    let lines = log_lines(&hub, deployment);
    let last: Vec<&str> = lines[lines.len() - 3..]
        .iter()
        .map(String::as_str)
        .collect();
    assert!(
        last[0].contains("\"restore\"") && last[0].contains("\"failed\""),
        "{last:?}"
    );
    assert!(
        last[1].contains(openseat_deploy::deploy_log::END_BEGUN),
        "{last:?}"
    );
    assert!(last[2].contains("\"result\""), "{last:?}");
    let event = hub
        .events
        .last("deployment.failed")
        .expect("the event deployment.failed");
    assert_eq!(event.detail["deployment"], deployment.to_string());
    assert!(event.detail.get("written_late").is_none(), "{event:?}");
    assert_eq!(failures_of(&hub, deployment), 1);
    assert_eq!(stored_failures_of(&hub, deployment).await, 1);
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
        report.declared.is_empty() && report.cleaned.is_empty() && report.ends.is_empty(),
        "{report:?}"
    );
    assert_eq!(gone_events(&hub).await, 1);
    // Nor does another janitor, which looks at every cleaned member
    // again: the end is written.
    let (_, clock) = own_clock();
    let mut next = Janitor::with_clock(&hub.deployer, &as_view, times(), clock);
    store.beat(&fresh, None).await.unwrap();
    let report = next.pass().await;
    assert!(report.held && report.ends.is_empty(), "{report:?}");
    assert_eq!(stored_failures_of(&hub, deployment).await, 1);
    assert_eq!(log_lines(&hub, deployment), lines);
}

/// The member `silent-1` with a deployment left unfinished, and its
/// heartbeat stale; the member `fresh-1` beside it.
async fn a_silent_member_with_a_deployment(hub: &Hub) -> openseat_types::id::DeploymentId {
    let store = &hub.store.inner;
    join_member_as(store, "silent-1", "silent", false).await;
    join_member_as(store, "fresh-1", "fresh", false).await;
    let deployment = left_unfinished(hub, "silent-1", "sales").await;
    tokio::time::sleep(TIMEOUT + Duration::from_millis(200)).await;
    store.beat(&NodeId("fresh-1".into()), None).await.unwrap();
    deployment
}

/// A deployment that the cleaning after a declared-gone member failed has
/// no row for the space's notification yet: the writer of the owed end
/// writes it, once, in this pass and not again in a later one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_ended_by_the_cleaning_of_a_gone_member_tells_the_notification_once() {
    use openseat_store::repo::NotifyRepo;
    let hub = Hub::new().await;
    if !several_members(
        &hub,
        "a_deployment_ended_by_the_cleaning_tells_the_notification",
    ) {
        return;
    }
    hub.notifications_on();
    let deployment = a_silent_member_with_a_deployment(&hub).await;
    let space = hub
        .store
        .deployment(deployment)
        .await
        .unwrap()
        .unwrap()
        .space_id;
    hub.notify_always(space).await;
    let me = view();
    let as_view: Arc<dyn MemberView> = me.clone();
    let (_, clock) = own_clock();
    let mut janitor = Janitor::with_clock(&hub.deployer, &as_view, times(), clock);
    let report = janitor.pass().await;
    assert_eq!(report.ends, vec![deployment], "{report:?}");
    let rows = hub.store.notify_rows(space).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].event, "deployment.ended");
    hub.store
        .inner
        .beat(&NodeId("fresh-1".into()), None)
        .await
        .unwrap();
    janitor.pass().await;
    assert_eq!(hub.store.notify_rows(space).await.unwrap().len(), 1);
}

/// [C125(2)] Without a shared data directory the janitor's node has no
/// log of the other node's deployment. It writes what is in the
/// database, the event `deployment.failed`, and makes no log file. The
/// node that drove the deployment has the log: at its next start its
/// recovery finds the log without a result and the event stored, and
/// writes the failed phase and the result into the log and no second
/// event. A second recovery, and later passes, write nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_log_the_janitor_writes_the_event_and_the_node_s_next_start_only_its_log() {
    let hub = Hub::new().await;
    if !several_members(&hub, "without_the_log_the_janitor_writes_the_event") {
        return;
    }
    let store = &hub.store.inner;
    let deployment = a_silent_member_with_a_deployment(&hub).await;
    // The log is on the other node: not in this node's directory.
    let path = hub.deployer.logs().path(deployment);
    let on_the_other_node = path.with_extension("elsewhere");
    std::fs::rename(&path, &on_the_other_node).unwrap();

    let me = view();
    let as_view: Arc<dyn MemberView> = me.clone();
    let (clock, own) = own_clock();
    let mut janitor = Janitor::with_clock(&hub.deployer, &as_view, times(), own);
    let report = janitor.pass().await;
    assert_eq!(report.cleaned.len(), 1, "{report:?}");
    assert_eq!(report.ends, vec![deployment], "{report:?}");
    assert_eq!(failures_of(&hub, deployment), 1);
    assert_eq!(stored_failures_of(&hub, deployment).await, 1);
    assert!(!path.exists(), "the janitor made a log file");
    // Later passes, and another janitor, write nothing more.
    for _ in 0..2 {
        clock.fetch_add(70_000, Ordering::SeqCst);
        store.beat(&NodeId("fresh-1".into()), None).await.unwrap();
        assert!(janitor.pass().await.ends.is_empty());
    }
    let (_, own) = own_clock();
    let mut second = Janitor::with_clock(&hub.deployer, &as_view, times(), own);
    assert!(second.pass().await.ends.is_empty());
    assert_eq!(stored_failures_of(&hub, deployment).await, 1);
    assert!(!path.exists());

    // The node that drove the deployment starts again, as a new member
    // of its name, with its own log directory.
    std::fs::rename(&on_the_other_node, &path).unwrap();
    let before = log_lines(&hub, deployment);
    join_member_as(store, "silent-2", "silent", false).await;
    let again = Hub::on(
        hub.host.clone(),
        openseat_deploy::DeployConfig {
            node_id: "silent-2".into(),
            one_member: false,
            ..config()
        },
    );
    let recovered = again.deployer.recover().await.unwrap();
    assert_eq!(recovered.deployments, vec![]);
    assert_eq!(recovered.ends, vec![deployment]);
    assert_eq!(failures_of(&again, deployment), 0, "a second event");
    assert_eq!(stored_failures_of(&hub, deployment).await, 1);
    let lines = log_lines(&again, deployment);
    assert_eq!(lines.len(), before.len() + 2, "{lines:?}");
    assert!(
        lines[before.len()].contains("\"restore\"") && lines[before.len()].contains("\"failed\""),
        "{lines:?}"
    );
    assert!(lines[before.len() + 1].contains("\"result\""), "{lines:?}");
    let error = again
        .deployer
        .logs()
        .result(deployment)
        .unwrap()
        .error
        .unwrap();
    assert_eq!(error.code, ErrorCode::DeployInterrupted);
    assert_eq!(error.phase, Some(openseat_types::api::Phase::Restore));
    assert_eq!(again.deployer.recover().await.unwrap().ends, vec![]);
    assert!(second.pass().await.ends.is_empty());
    assert_eq!(stored_failures_of(&hub, deployment).await, 1);
    assert_eq!(log_lines(&again, deployment), lines);
}

/// [C125(2)] The end does not depend on one pass's memory. A janitor
/// declares and cleans, and is killed after the cleaning committed: the
/// deployment is failed in the database and nothing else of its end is
/// written. The next pass of a janitor cleans nothing, asks the rows of
/// the cleaned member, and writes the end, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_janitor_killed_after_its_cleaning_leaves_no_end_unwritten() {
    let hub = Hub::new().await;
    if !several_members(&hub, "a_janitor_killed_after_its_cleaning") {
        return;
    }
    let store = &hub.store.inner;
    let deployment = a_silent_member_with_a_deployment(&hub).await;
    let silent = NodeId("silent-1".into());
    let me = view();
    // What the killed janitor committed.
    let openseat_store::model::Leased::Held(lease) = store
        .hold_lease(janitor::LEASE, &me.id, janitor::LEASE_TTL)
        .await
        .unwrap()
    else {
        panic!("this member takes the lease");
    };
    let seen = store
        .members()
        .await
        .unwrap()
        .into_iter()
        .find(|(member, _)| member.id == silent)
        .and_then(|(_, beat)| beat)
        .expect("the heartbeat of the silent member")
        .beat_at;
    assert!(store.declare_gone(&silent, seen, &lease).await.unwrap());
    let gone = store.clean_member(&silent, &lease).await.unwrap().unwrap();
    assert_eq!(gone.deployments, vec![deployment]);
    assert_eq!(stored_failures_of(&hub, deployment).await, 0);
    assert!(hub.deployer.logs().result(deployment).is_none());

    let as_view: Arc<dyn MemberView> = me.clone();
    let (_, own) = own_clock();
    let mut janitor = Janitor::with_clock(&hub.deployer, &as_view, times(), own);
    let report = janitor.pass().await;
    assert!(report.held, "{report:?}");
    assert!(report.cleaned.is_empty(), "{report:?}");
    assert_eq!(report.ends, vec![deployment], "{report:?}");
    assert_eq!(stored_failures_of(&hub, deployment).await, 1);
    assert!(hub.deployer.logs().result(deployment).is_some());
    store.beat(&NodeId("fresh-1".into()), None).await.unwrap();
    assert!(janitor.pass().await.ends.is_empty());
    assert_eq!(stored_failures_of(&hub, deployment).await, 1);
}

/// [C125(2)] An end that could not be written is tried again by the
/// same holder, after a while and not at every pass. The log takes no
/// write: nothing is written, no event either. The next pass does not
/// try. A pass a minute later does, and the log takes the write now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_the_janitor_could_not_write_is_tried_again_after_a_while() {
    let hub = Hub::new().await;
    if !several_members(&hub, "an_end_the_janitor_could_not_write") {
        return;
    }
    let store = &hub.store.inner;
    let deployment = a_silent_member_with_a_deployment(&hub).await;
    let fresh = NodeId("fresh-1".into());
    let full = std::fs::OpenOptions::new()
        .append(true)
        .open("/dev/full")
        .unwrap();
    hub.deployer.logs().open_on(deployment, full);

    let me = view();
    let as_view: Arc<dyn MemberView> = me.clone();
    let (clock, own) = own_clock();
    let mut janitor = Janitor::with_clock(&hub.deployer, &as_view, times(), own);
    let report = janitor.pass().await;
    assert_eq!(report.cleaned.len(), 1, "{report:?}");
    assert!(report.ends.is_empty(), "{report:?}");
    assert_eq!(stored_failures_of(&hub, deployment).await, 0);
    // The log would take the write now. Ten seconds later: not tried.
    clock.fetch_add(10_000, Ordering::SeqCst);
    store.beat(&fresh, None).await.unwrap();
    assert!(janitor.pass().await.ends.is_empty());
    assert_eq!(stored_failures_of(&hub, deployment).await, 0);
    // A minute after the first try: tried, and written.
    clock.fetch_add(
        janitor::ENDS_AGAIN.as_millis() as u64 - 10_000,
        Ordering::SeqCst,
    );
    store.beat(&fresh, None).await.unwrap();
    let report = janitor.pass().await;
    assert_eq!(report.ends, vec![deployment], "{report:?}");
    assert_eq!(stored_failures_of(&hub, deployment).await, 1);
    assert!(hub.deployer.logs().result(deployment).is_some());
}

/// [C125(3)] A pass that stops midway. The janitor's own clock says,
/// after the first end is written, that twenty seconds have passed
/// since its renewal was sent: it may have lost the lease, and the pass
/// stops there. Both members are declared and cleaned by then; the end
/// of the second one's deployment is owed, and the next pass, which
/// renews the lease, writes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_stops_midway_once_its_own_clock_says_the_lease_may_be_lost() {
    let hub = Hub::new().await;
    if !several_members(&hub, "a_pass_stops_midway") {
        return;
    }
    let store = &hub.store.inner;
    join_member_as(store, "first-1", "first", false).await;
    join_member_as(store, "second-1", "second", false).await;
    let owed = [
        left_unfinished(&hub, "first-1", "sales").await,
        left_unfinished(&hub, "second-1", "stock").await,
    ];
    tokio::time::sleep(TIMEOUT + Duration::from_millis(200)).await;

    let me = view();
    let as_view: Arc<dyn MemberView> = me.clone();
    let (clock, own) = own_clock();
    let mut janitor = Janitor::with_clock(&hub.deployer, &as_view, times(), own);
    // The janitor's clock jumps as the first end's event is recorded.
    let hook: OnEvent = {
        let clock = Arc::clone(&clock);
        Box::new(move |event| {
            if event.kind == "deployment.failed" {
                clock.fetch_add(janitor::STOP_AFTER.as_millis() as u64, Ordering::SeqCst);
            }
        })
    };
    hub.events.on_event(Some(hook));
    let report = janitor.pass().await;
    hub.events.on_event(None);
    assert!(report.stopped, "{report:?}");
    assert_eq!(report.declared.len(), 2, "{report:?}");
    assert_eq!(report.cleaned.len(), 2, "{report:?}");
    assert_eq!(report.ends.len(), 1, "{report:?}");
    let first = report.ends[0];
    let second = *owed.iter().find(|id| **id != first).unwrap();
    assert_eq!(stored_failures_of(&hub, first).await, 1);
    assert_eq!(stored_failures_of(&hub, second).await, 0);
    assert!(hub.deployer.logs().result(second).is_none());

    // A pass that stops before its first act: the clock jumps between
    // the renewal and the acts.
    join_member_as(store, "third-1", "third", false).await;
    tokio::time::sleep(TIMEOUT + Duration::from_millis(200)).await;
    me.jump
        .store(janitor::STOP_AFTER.as_millis() as u64, Ordering::SeqCst);
    *me.clock.lock().unwrap() = Some(Arc::clone(&clock));
    let report = janitor.pass().await;
    *me.clock.lock().unwrap() = None;
    assert!(report.held && report.judged && report.stopped, "{report:?}");
    assert!(
        report.declared.is_empty() && report.ends.is_empty(),
        "{report:?}"
    );
    let third = store
        .member(&NodeId("third-1".into()))
        .await
        .unwrap()
        .unwrap();
    assert!(!third.state.is_ended(), "{third:?}");

    // The next pass does what was left.
    let report = janitor.pass().await;
    assert!(!report.stopped, "{report:?}");
    assert_eq!(report.declared, vec![NodeId("third-1".into())]);
    assert_eq!(report.ends, vec![second], "{report:?}");
    assert_eq!(stored_failures_of(&hub, second).await, 1);
    assert_eq!(stored_failures_of(&hub, first).await, 1);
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
    // The other member lives: its heartbeat is fresh at every pass,
    // however long the passes before took.
    store.beat(&other, None).await.unwrap();
    janitor.pass().await;
    assert_eq!(janitor.waits().seen_at(&silent), Some(first));

    // A renewal more than 20 s after the last one: counted again.
    clock.fetch_add(21_000, Ordering::SeqCst);
    store.beat(&other, None).await.unwrap();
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
    // [C125(3)] A declaration with the lease it held is refused, though
    // the heartbeat it names is the one in the database; the same
    // declaration with the lease that is held now is made.
    let second = NodeId("silent-2".into());
    let seen = store
        .members()
        .await
        .unwrap()
        .into_iter()
        .find(|(member, _)| member.id == second)
        .and_then(|(_, beat)| beat)
        .expect("the heartbeat of the second silent member")
        .beat_at;
    let refused = store.declare_gone(&second, seen, &lease).await;
    assert!(!matches!(refused, Ok(true)), "{refused:?}");
    let row = store.member(&second).await.unwrap().unwrap();
    assert!(!row.state.is_ended(), "{row:?}");
    let openseat_store::model::Leased::Held(now_held) = &taken else {
        unreachable!()
    };
    assert!(store.declare_gone(&second, seen, now_held).await.unwrap());
    let row = store.member(&second).await.unwrap().unwrap();
    assert_eq!(row.state, MemberState::Gone);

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

/// [C75, C95, C157, 5.2d3] The space that a member held alone is freed
/// once the wait of §4 is over for the member on both clocks, and not
/// before: not while its member is only silent, not when the janitor's own
/// clock alone or the database's alone says the wait is over. A space that
/// another member holds is not touched, and a member that left with
/// nothing running is freed at once. The event is written once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_space_a_gone_member_held_is_freed_when_the_wait_is_over_on_both_clocks() {
    let hub = Hub::new().await;
    if !several_members(&hub, "the_space_a_gone_member_held_is_freed") {
        return;
    }
    let store = &hub.store.inner;
    join_member_as(store, "silent-1", "silent", false).await;
    join_member_as(store, "fresh-1", "fresh", false).await;
    join_member_as(store, "left-1", "left", false).await;
    let fresh = NodeId("fresh-1".into());
    let silent = NodeId("silent-1".into());
    let left = NodeId("left-1".into());
    let mut spaces = Vec::new();
    for name in ["held", "kept", "parted"] {
        let space = hub
            .deployer
            .ensure_space(&name.parse().unwrap(), "quarto", None, None, hub.user)
            .await
            .unwrap()
            .0;
        spaces.push(space.id);
    }
    let (held, kept, parted) = (spaces[0], spaces[1], spaces[2]);
    assert_eq!(
        hub.store.hold_space(held, &silent).await.unwrap(),
        Some(silent.clone())
    );
    assert_eq!(
        hub.store.hold_space(kept, &fresh).await.unwrap(),
        Some(fresh.clone())
    );
    assert_eq!(
        hub.store.hold_space(parted, &left).await.unwrap(),
        Some(left.clone())
    );
    // The third member stops with nothing running: its row is cleaned.
    assert!(store.leave_member(&left, false).await.unwrap());

    let wait = times().wait();
    let me = view();
    let as_view: Arc<dyn MemberView> = me.clone();
    let (at, clock) = own_clock();
    let mut janitor = Janitor::with_clock(&hub.deployer, &as_view, times(), clock);

    // The member that left with nothing running ran nothing: freed at
    // once. The silent one is declared and cleaned and held on.
    tokio::time::sleep(TIMEOUT + Duration::from_millis(200)).await;
    store.beat(&fresh, None).await.unwrap();
    let report = janitor.pass().await;
    assert_eq!(report.declared, vec![silent.clone()], "{report:?}");
    assert_eq!(report.freed, vec![(parted, left.clone())], "{report:?}");
    store.beat(&fresh, None).await.unwrap();
    let report = janitor.pass().await;
    assert!(report.freed.is_empty(), "{report:?}");
    assert_eq!(hub.store.holder_of(parted).await.unwrap(), None);
    assert_eq!(
        hub.store.holder_of(held).await.unwrap(),
        Some(silent.clone()),
        "a member that is gone still holds, until the wait is over"
    );

    // The janitor's own clock alone says the wait is over: nothing.
    let mut passed = Duration::ZERO;
    while passed < wait + Duration::from_secs(20) {
        at.fetch_add(10_000, Ordering::SeqCst);
        passed += Duration::from_secs(10);
        store.beat(&fresh, None).await.unwrap();
        let report = janitor.pass().await;
        assert!(report.held && report.freed.is_empty(), "{report:?}");
    }
    assert!(janitor.waits().seen_for(&silent).unwrap() >= wait);
    assert_eq!(
        hub.store.holder_of(held).await.unwrap(),
        Some(silent.clone())
    );

    // The database's clock alone says so, for a holder that counts
    // again: nothing.
    hub.on_the_database(
        "UPDATE nodes SET last_beat_at = last_beat_at - 600000 WHERE id = 'silent-1'",
    )
    .await;
    at.fetch_add(21_000, Ordering::SeqCst);
    store.beat(&fresh, None).await.unwrap();
    let report = janitor.pass().await;
    assert!(report.held && report.freed.is_empty(), "{report:?}");
    assert_eq!(janitor.waits().seen_for(&silent), Some(Duration::ZERO));
    assert_eq!(
        hub.store.holder_of(held).await.unwrap(),
        Some(silent.clone())
    );

    // Both: the space is freed, and that one alone, once.
    let mut passed = Duration::ZERO;
    let mut freed = Vec::new();
    while passed < wait + Duration::from_secs(20) {
        at.fetch_add(10_000, Ordering::SeqCst);
        passed += Duration::from_secs(10);
        store.beat(&fresh, None).await.unwrap();
        let report = janitor.pass().await;
        assert!(
            passed >= wait || report.freed.is_empty(),
            "freed before the wait: {report:?}"
        );
        freed.extend(report.freed);
    }
    assert_eq!(freed, vec![(held, silent.clone())]);
    assert_eq!(hub.store.holder_of(held).await.unwrap(), None);
    assert_eq!(
        hub.store.holder_of(kept).await.unwrap(),
        Some(fresh.clone()),
        "the space of a member that lives is not touched"
    );
    for space in [held, parted] {
        let events = hub.store.list_events(Some(space), None, 20).await.unwrap();
        let freed: Vec<_> = events
            .iter()
            .filter(|event| event.kind == "space.holder_freed")
            .collect();
        assert_eq!(freed.len(), 1, "{events:?}");
    }
    assert!(
        hub.store
            .list_events(Some(kept), None, 20)
            .await
            .unwrap()
            .iter()
            .all(|event| event.kind != "space.holder_freed")
    );
    // Another member may hold it now.
    assert_eq!(
        hub.store.hold_space(held, &fresh).await.unwrap(),
        Some(fresh)
    );
}

/// [6.3-A, C34, C75 (5)] Before a pass records lost a run that a member
/// whose wait is over left going, it asks the Hub whether to take it over
/// (a run whose pod outlives its member): a run taken over is not lost,
/// nor one the Hub cannot say about now (a later pass asks again); only
/// when the Hub says so is the run lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_left_run_is_offered_for_a_take_over_before_it_is_lost() {
    use janitor::LeftRun;
    use openseat_store::model::{TakeGate, Taken};
    use openseat_store::repo::RunRepo;
    use openseat_types::api::runs::RunState;
    let hub = Hub::new().await;
    if !several_members(
        &hub,
        "a_left_run_is_offered_for_a_take_over_before_it_is_lost",
    ) {
        return;
    }
    let store = &hub.store.inner;
    join_member_as(store, "left-1", "left", false).await;
    let left = NodeId("left-1".into());
    store.activate_member(&left).await.unwrap();
    // No runner: the run is taken by the left member, below.
    let space = hub
        .deployer
        .ensure_space(
            &"nightly".parse().unwrap(),
            "script-bash",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    let project = "schema_version = 1\n\n[space]\nname = \"nightly\"\ntype = \"script-bash\"\n";
    hub.deploy(
        space.id,
        &[("openseat.toml", project), ("main.sh", "echo hello\n")],
    )
    .await;
    let queued = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    let mut started = queued.clone();
    started.state = RunState::Running;
    started.started_at = Some(queued.created_at + 1);
    started.instance_id = Some(openseat_types::id::InstanceId::new());
    started.time_limit = Some(60_000);
    let gate = TakeGate {
        one: false,
        per_space: None,
        concurrency: openseat_types::settings::Concurrency::Allow,
    };
    let Taken::Yes(going) = store.take_run(&started, &left, gate, false).await.unwrap() else {
        panic!("the left member takes the run");
    };
    // And a migration, which nobody else may start beside while it may
    // still be going there (EL5).
    let mut migration = openseat_store::model::Run {
        id: openseat_types::id::RunId::new(),
        trigger: openseat_types::api::runs::RunTrigger::Migrate,
        ..queued.clone()
    };
    store.insert_run(&migration).await.unwrap();
    migration.state = RunState::Running;
    migration.started_at = started.started_at;
    migration.instance_id = Some(openseat_types::id::InstanceId::new());
    migration.time_limit = Some(24 * 60 * 60_000);
    let migration = store
        .update_run(&migration, RunState::Queued)
        .await
        .unwrap();
    hub.on_the_database(&format!(
        "UPDATE runs SET node_id = 'left-1' WHERE id = '{}'",
        migration.id
    ))
    .await;
    // It leaves with the run going.
    assert!(store.leave_member(&left, true).await.unwrap());

    let answer = Arc::new(std::sync::Mutex::new(LeftRun::Later));
    let asked = Arc::new(AtomicU64::new(0));
    let me = view();
    let as_view: Arc<dyn MemberView> = me.clone();
    let (at, clock) = own_clock();
    let mut janitor = Janitor::with_clock(&hub.deployer, &as_view, times(), clock).before_lose({
        let (answer, asked) = (Arc::clone(&answer), Arc::clone(&asked));
        Arc::new(move |run| {
            assert_eq!(run.node_id, "left-1");
            if run.trigger == openseat_types::api::runs::RunTrigger::Migrate {
                return Box::pin(async { LeftRun::Lose });
            }
            asked.fetch_add(1, Ordering::SeqCst);
            let said = *answer.lock().unwrap();
            Box::pin(async move { said })
        })
    });
    // The wait is over on the janitor's own clock (moved a step at a
    // time, as a renewal that comes late starts every count again), then
    // on the database's.
    let wait = times().wait();
    let mut passed = Duration::ZERO;
    while passed < wait + Duration::from_secs(20) {
        at.fetch_add(10_000, Ordering::SeqCst);
        passed += Duration::from_secs(10);
        let report = janitor.pass().await;
        assert_eq!(asked.load(Ordering::SeqCst), 0, "{report:?}");
    }
    hub.on_the_database(
        "UPDATE nodes SET last_beat_at = last_beat_at - 6000000 WHERE id = 'left-1'",
    )
    .await;
    let state = async || store.run(going.id).await.unwrap().unwrap().state;
    // The pass that cleans the member, and the one after it, look at
    // the run.
    for _ in 0..3 {
        let report = janitor.pass().await;
        assert!(
            report.lost.iter().all(|run| *run == migration.id),
            "{report:?}"
        );
        if asked.load(Ordering::SeqCst) > 0 {
            break;
        }
    }
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(
        state().await,
        RunState::Running,
        "not known now: left as it is"
    );

    *answer.lock().unwrap() = LeftRun::TakenOver;
    let report = janitor.pass().await;
    assert_eq!(asked.load(Ordering::SeqCst), 2, "asked again");
    assert_eq!(report.taken_over, vec![going.id], "{report:?}");
    assert!(report.lost.is_empty(), "{report:?}");
    assert_eq!(state().await, RunState::Running);

    *answer.lock().unwrap() = LeftRun::Lose;
    let report = janitor.pass().await;
    assert_eq!(report.lost, vec![going.id], "{report:?}");
    assert_eq!(state().await, RunState::Lost);

    let lost = store.run(migration.id).await.unwrap().unwrap();
    assert_eq!(lost.state, RunState::Lost);
    let units = store.stray_units(space.id, hub.now()).await.unwrap();
    assert_eq!(units.len(), 1, "of the migration alone: {units:?}");
    assert_eq!(units[0].run_id, migration.id);
    assert!(units[0].until > hub.now() + 23 * 60 * 60_000);
}
