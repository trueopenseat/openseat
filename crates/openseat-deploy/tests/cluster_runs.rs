//! The runs of a member of a cluster (stage 5, piece 5.2d1, both rounds):
//! the gate of a space's runs is in the store, so it holds between two
//! deployers on one database; a run is written by the member its row
//! names and by no other; `limits.concurrent_runs` counts per node.
//!
//! Two deployers on one store and one fake backend stand for two nodes.
//! Which of them started a run is read from the run's row and from the
//! deployer that carries it (C123(6)).

mod common;

use common::*;
use openseat_deploy::{DeployConfig, RunLimits};
use openseat_exec::fake::{Call, RunBehaviour};
use openseat_store::model::{Deployment, DeploymentState, NodeId, Run, Space};
use openseat_store::repo::{DeploymentRepo, MemberRepo, PlacementRepo, RunRepo};
use openseat_types::api::runs::RunState;
use openseat_types::error::ErrorCode;
use openseat_types::id::{DeploymentId, RunId};
use openseat_types::spec::RunEnd;
use std::sync::Arc;
use std::time::Duration;

/// A deployer of a build that admits several members.
fn member(node: &str, runs: RunLimits) -> DeployConfig {
    DeployConfig {
        node_id: node.into(),
        one_member: false,
        runs,
        ..config()
    }
}

/// Two deployers on one store: `node-1` and `node-2`.
async fn two(runs: RunLimits) -> (Hub, Hub) {
    let one = Hub::with(member("node-1", runs)).await;
    let two = Hub::on(one.host.clone(), member("node-2", runs));
    one.deployer.start_runner();
    two.deployer.start_runner();
    (one, two)
}

/// A deployed `script-bash` space.
async fn script(hub: &Hub, name: &str, more: &str) -> Space {
    let space = hub
        .deployer
        .ensure_space(&name.parse().unwrap(), "script-bash", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project = format!(
        "schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n\n{more}"
    );
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    hub.reload(space.id).await
}

async fn tick(hub: &Hub) {
    hub.clock.advance(Duration::from_millis(500));
    hub.breathe().await;
}

/// The rows of a space's runs that are `running`.
async fn going(hub: &Hub, space: &Space) -> Vec<Run> {
    hub.store
        .list_unfinished_runs_of(space.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|run| run.state == RunState::Running)
        .collect()
}

/// The deployer that carries the run, by what each holds in hand; the
/// run's row names the same member.
fn carrier<'a>(one: &'a Hub, two: &'a Hub, run: &Run) -> &'a Hub {
    let in_hand: Vec<&Hub> = [one, two]
        .into_iter()
        .filter(|hub| hub.deployer.run_in_hand(run.id))
        .collect();
    assert_eq!(
        in_hand.len(),
        1,
        "run {} is carried by one deployer",
        run.id
    );
    assert_eq!(
        in_hand[0].deployer.node_id(),
        run.node_id,
        "the row names the deployer that carries the run"
    );
    in_hand[0]
}

fn ends_seen(hubs: &[&Hub], id: RunId) -> usize {
    hubs.iter()
        .flat_map(|hub| hub.events.all())
        .filter(|event| event.kind.starts_with("run.") && event.kind != "run.queued")
        .filter(|event| event.kind != "run.started")
        .filter(|event| event.detail["run"] == id.to_string())
        .count()
}

fn removals_of(hub: &Hub, id: RunId) -> usize {
    hub.fake
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::RemoveRun { run } if *run == id))
        .count()
}

/// [5.2d1] Thirty requests at once at two deployers, the space skipping:
/// one run, and twenty-nine refusals that name it. The run is started
/// once, by one deployer, and ended once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thirty_requests_at_two_deployers_give_one_run_when_the_space_skips() {
    let (one, two) = two(RunLimits::default()).await;
    let space = script(&one, "nightly", "").await;
    one.fake.set_run_behaviour(RunBehaviour::Hangs);
    let mut asked = Vec::new();
    for n in 0..30 {
        let hub = if n % 2 == 0 { &one } else { &two };
        let (deployer, user, id) = (hub.deployer.clone(), hub.user, space.id);
        asked.push(tokio::spawn(async move {
            deployer.request_run(id, Some(user)).await
        }));
    }
    let mut stored = Vec::new();
    let mut refused = Vec::new();
    for answer in asked {
        match answer.await.unwrap() {
            Ok(run) => stored.push(run),
            Err(error) => refused.push(error),
        }
    }
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(refused.len(), 29);
    let run = &stored[0];
    for error in &refused {
        assert_eq!(error.code, ErrorCode::RunAlreadyActive, "{error:?}");
        assert_eq!(error.detail.as_ref().unwrap()["run"], run.id.to_string());
    }
    one.until("the run to be going", || async {
        going(&one, &space).await.len() == 1 && one.fake.running_runs() == vec![run.id]
    })
    .await;
    let row = one.deployer.run(run.id).await.unwrap();
    let by = carrier(&one, &two, &row);
    assert_eq!(one.fake.started_as(run.id).len(), 1, "started once");
    for _ in 0..5 {
        tick(&one).await;
    }
    assert_eq!(one.fake.started_as(run.id).len(), 1, "started once");
    assert!(one.fake.end_run(run.id, RunEnd::Success, Some(0)));
    // Whoever asks is told the end, the deployer that does not carry the
    // run as well: it follows the row (C124(6)).
    let other = if std::ptr::eq(by, &one) { &two } else { &one };
    let waiter = {
        let (deployer, id) = (other.deployer.clone(), run.id);
        tokio::spawn(async move { deployer.wait_run(id).await })
    };
    let ended = by.run_ended(run.id).await;
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(ended.node_id, by.deployer.node_id());
    one.until("the waiter at the other deployer", || async {
        tick(&one).await;
        waiter.is_finished()
    })
    .await;
    assert_eq!(waiter.await.unwrap().unwrap().state, RunState::Succeeded);
    assert_eq!(ends_seen(&[&one, &two], run.id), 1, "ended once");
}

/// [5.2d1] Thirty requests at two deployers, the runs overlapping and
/// `runs_per_space` two: never more than two are `running`, in the rows
/// and on the backend; each run is started once, by the deployer its row
/// names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn never_more_than_runs_per_space_run_at_two_deployers() {
    let limits = RunLimits {
        queue: 100,
        ..RunLimits::default()
    };
    assert_eq!(limits.per_space, 2);
    let (one, two) = two(limits).await;
    let space = script(&one, "nightly", "[job]\nconcurrency = \"allow\"\n").await;
    one.fake.set_run_behaviour(RunBehaviour::Hangs);
    let mut asked = Vec::new();
    for n in 0..30 {
        let hub = if n % 2 == 0 { &one } else { &two };
        let (deployer, user, id) = (hub.deployer.clone(), hub.user, space.id);
        asked.push(tokio::spawn(async move {
            deployer.request_run(id, Some(user)).await
        }));
    }
    let mut runs = Vec::new();
    for answer in asked {
        runs.push(answer.await.unwrap().unwrap());
    }
    let mut started_by: std::collections::BTreeMap<RunId, String> = Default::default();
    let mut most = 0;
    for _ in 0..4000 {
        let rows = going(&one, &space).await;
        let on_backend = one.fake.running_runs();
        most = most.max(rows.len()).max(on_backend.len());
        assert!(rows.len() <= 2, "{} runs are `running`", rows.len());
        assert!(on_backend.len() <= 2, "{} runs go", on_backend.len());
        for row in &rows {
            if on_backend.contains(&row.id) && !started_by.contains_key(&row.id) {
                // Carried by one deployer, which the row names.
                let by = carrier(&one, &two, row);
                started_by.insert(row.id, by.deployer.node_id());
                assert!(one.fake.end_run(row.id, RunEnd::Success, Some(0)));
            }
        }
        if started_by.len() == runs.len()
            && one
                .store
                .list_unfinished_runs_of(space.id)
                .await
                .unwrap()
                .is_empty()
        {
            break;
        }
        tick(&one).await;
    }
    assert_eq!(started_by.len(), 30, "every run was started");
    assert_eq!(most, 2, "two ran side by side");
    for run in &runs {
        let row = one.deployer.run(run.id).await.unwrap();
        assert_eq!(row.state, RunState::Succeeded, "{row:?}");
        assert_eq!(one.fake.started_as(run.id).len(), 1, "started once");
        assert_eq!(row.node_id, started_by[&run.id], "ended by who started it");
        assert_eq!(ends_seen(&[&one, &two], run.id), 1, "ended once");
    }
}

/// [5.2d1] `limits.concurrent_runs` is a limit of each node: with one
/// run allowed per node, two deployers carry one run each, though the
/// space would take four.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_runs_is_counted_for_each_deployer() {
    let limits = RunLimits {
        concurrent: 1,
        per_space: 4,
        ..RunLimits::default()
    };
    let (one, two) = two(limits).await;
    let space = script(&one, "nightly", "[job]\nconcurrency = \"allow\"\n").await;
    one.fake.set_run_behaviour(RunBehaviour::Hangs);
    for _ in 0..4 {
        one.deployer
            .request_run(space.id, Some(one.user))
            .await
            .unwrap();
    }
    one.until("one run at each deployer", || async {
        tick(&one).await;
        going(&one, &space).await.len() == 2 && one.fake.running_runs().len() == 2
    })
    .await;
    for _ in 0..10 {
        tick(&one).await;
    }
    let rows = going(&one, &space).await;
    assert_eq!(rows.len(), 2, "one for each deployer, and no third");
    let mut holders: Vec<String> = rows
        .iter()
        .map(|row| carrier(&one, &two, row).deployer.node_id())
        .collect();
    holders.sort();
    assert_eq!(holders, ["node-1", "node-2"]);
}

/// [5.2d1, C116(8), C124(9)] After a rejoin the task that carried a run
/// for the earlier member commits nothing: the run's end is not written
/// and nothing of the run is removed. A start as the earlier member's
/// successor moves the run to its own id and ends it, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watcher_of_the_earlier_member_commits_nothing_after_a_rejoin() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the run to be going", || async {
        hub.fake.running_runs() == vec![run.id] && hub.backend.looked_at(run.id)
    })
    .await;
    let before = hub.deployer.run(run.id).await.unwrap();
    assert_eq!(before.node_id, "node-1");

    // The process is another member now, as after a rejoin.
    hub.deployer.set_member("node-1b");
    assert!(hub.fake.end_run(run.id, RunEnd::Success, Some(0)));
    hub.until("the earlier member's task to stop", || async {
        tick(&hub).await;
        !hub.deployer.run_in_hand(run.id)
    })
    .await;
    for _ in 0..10 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.deployer.run(run.id).await.unwrap(),
        before,
        "the earlier member's task wrote nothing"
    );
    assert_eq!(ends_seen(&[&hub], run.id), 0);
    assert_eq!(
        removals_of(&hub, run.id),
        0,
        "nothing of the run is removed"
    );

    // The next start of this node takes the run up as its own, once
    // the earlier member is ended: a member that is not ended keeps its
    // runs (C116(2)).
    hub.deployer.release_runs();
    let other = Hub::on(
        hub.host.clone(),
        DeployConfig {
            node_id: "node-3".into(),
            ..config()
        },
    );
    assert!(
        other
            .deployer
            .resume_runs()
            .await
            .unwrap()
            .watched
            .is_empty()
    );
    assert_eq!(hub.deployer.run(run.id).await.unwrap(), before);
    hub.store
        .leave_member(&NodeId("node-1".to_owned()), true)
        .await
        .unwrap();
    let next = Hub::on(
        hub.host.clone(),
        DeployConfig {
            node_id: "node-2".into(),
            ..config()
        },
    );
    let report = next.deployer.resume_runs().await.unwrap();
    assert_eq!(report.watched, vec![run.id]);
    next.deployer.start_runner();
    let ended = next.run_ended(run.id).await;
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(ended.node_id, "node-2", "moved to the member that ended it");
    assert_eq!(ends_seen(&[&hub, &next], run.id), 1, "ended once");
}

/// [5.2d1, C83, C124(4)] A run whose row names another member is not
/// written by the task that carries it: its end is not stored, its
/// output is neither recorded nor published, and nothing of it is
/// removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_names_another_member_is_not_written_by_its_old_task() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project =
        "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n\n".to_owned();
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "one")]));
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("report.qmd", "# One\n")],
    )
    .await;
    let first = hub
        .store
        .current_output(space.id, "")
        .await
        .unwrap()
        .unwrap();

    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "two")]));
    hub.fake.hold_run_finishes(true);
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the run's end to be read", || async {
        hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::FinishRun { run: id, .. } if *id == run.id))
    })
    .await;
    // The run is another member's now, as after it was moved or taken
    // back by a later member of this node. The member it named is
    // ended first: the store moves no run from a member that lives
    // (C129(2)).
    assert!(
        !hub.store
            .move_run(
                run.id,
                &NodeId("node-1".to_owned()),
                &NodeId("node-9".to_owned())
            )
            .await
            .unwrap(),
        "a living member keeps its run"
    );
    assert!(
        hub.store
            .leave_member(&NodeId("node-1".to_owned()), true)
            .await
            .unwrap()
    );
    assert!(
        hub.store
            .move_run(
                run.id,
                &NodeId("node-1".to_owned()),
                &NodeId("node-9".to_owned())
            )
            .await
            .unwrap()
    );
    let moved = hub.deployer.run(run.id).await.unwrap();
    hub.fake.hold_run_finishes(false);
    hub.until("the old task to give the run up", || async {
        tick(&hub).await;
        !hub.deployer.run_in_hand(run.id)
    })
    .await;
    for _ in 0..10 {
        tick(&hub).await;
    }
    assert_eq!(
        hub.deployer.run(run.id).await.unwrap(),
        moved,
        "the row is as its new holder has it"
    );
    assert_eq!(ends_seen(&[&hub], run.id), 0);
    let outputs = hub.store.list_outputs(space.id).await.unwrap();
    assert_eq!(
        outputs.len(),
        1,
        "no record of the late output: {outputs:?}"
    );
    assert_eq!(
        hub.store
            .current_output(space.id, "")
            .await
            .unwrap()
            .unwrap()
            .id,
        first.id,
        "the late output is not published"
    );
    assert_eq!(
        removals_of(&hub, run.id),
        0,
        "nothing of the run is removed"
    );

    // [5.2d1b, C124(4)] The tree that the old task had stored, and whose
    // record was refused, is kept while the run is not over: its holder
    // may still record an output. Once the run is over the sweep of the
    // space's outputs removes it, as any tree that no record names.
    let tree = hub
        .layout
        .output(space.id, run.id.to_string().parse().unwrap());
    assert!(tree.exists(), "the tree was stored before its record");
    // The housekeeping works under a lease, which a member holds.
    join_member_as(&hub.store.inner, "node-1b", "node-1", true).await;
    hub.deployer.set_member("node-1b");
    let report = hub.deployer.run_once(hub.now()).await;
    assert!(report.errors.is_empty() && !report.stopped, "{report:?}");
    assert!(tree.exists(), "the run is not over");
    let mut over = moved.clone();
    over.state = RunState::Lost;
    over.reason = Some(ErrorCode::RunLost);
    over.finished_at = Some(hub.now());
    hub.store
        .inner
        .update_run(&over, RunState::Running)
        .await
        .unwrap();
    let report = hub.deployer.run_once(hub.now()).await;
    assert!(report.errors.is_empty() && !report.stopped, "{report:?}");
    assert!(!tree.exists(), "no record names it and its run is over");
    assert_eq!(
        hub.store
            .current_output(space.id, "")
            .await
            .unwrap()
            .unwrap()
            .id,
        first.id
    );
}

/// [5.2d1b, C129(1)] The task of an earlier member that is writing a
/// run's end while the store does not answer it returns once this
/// process is another member: it does not ask again for ever. Its
/// handle is refused from then on (C96), so an answer would never come.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_task_of_an_earlier_member_stops_asking_for_the_end_it_was_writing() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the run to be going", || async {
        hub.fake.running_runs() == vec![run.id] && hub.backend.looked_at(run.id)
    })
    .await;
    let before = hub.store.inner.run(run.id).await.unwrap().unwrap();

    // From now on no read of a run's row is answered, as the handle of
    // an ended member answers none.
    hub.store.arm("run", 1_000_000);
    assert!(hub.fake.end_run(run.id, RunEnd::Success, Some(0)));
    hub.until("the run's end to be read", || async {
        tick(&hub).await;
        hub.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::FinishRun { run: id, .. } if *id == run.id))
    })
    .await;
    let asked = hub.store.fired("run");
    hub.until("the task to ask for the row", || async {
        hub.store.fired("run") > asked
    })
    .await;
    assert!(hub.deployer.run_in_hand(run.id), "the task asks again");

    hub.deployer.set_member("node-1b");
    // The task waits 5 s between two tries.
    let started = std::time::Instant::now();
    while hub.deployer.run_in_hand(run.id) {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the task of the earlier member still asks"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        hub.store.inner.run(run.id).await.unwrap().unwrap(),
        before,
        "it wrote nothing"
    );
}

/// [5.2d1b, C129(3)] A take whose answer is lost was made: the run is
/// carried by the member that took it, started once, and ends. Before,
/// the row said `running` and no task carried the run until the Hub was
/// started again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_whose_answer_was_lost_is_carried_all_the_same() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.store.arm("take_run", 1);
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the run to be going", || async {
        hub.fake.running_runs() == vec![run.id] && hub.backend.looked_at(run.id)
    })
    .await;
    assert_eq!(hub.store.fired("take_run"), 1, "the first answer was lost");
    assert!(hub.deployer.run_in_hand(run.id), "a task carries the run");
    assert!(hub.fake.end_run(run.id, RunEnd::Success, Some(0)));
    let ended = hub.run_ended(run.id).await;
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    let starts = hub
        .fake
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::StartRun { .. }))
        .count();
    assert_eq!(starts, 1, "started once");
}

/// [5.2d1b, C92, C116(8), C124(8)] A Hub whose join was refused after
/// it was declared gone is no member: it stops every run it carries,
/// removes what is left of each, and writes no row. Before, its runs
/// went on beside what another member may run now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_whose_rejoin_is_refused_stops_the_runs_it_carries() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    let space = script(&hub, "nightly", "").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the run to be going", || async {
        hub.fake.running_runs() == vec![run.id] && hub.backend.looked_at(run.id)
    })
    .await;
    let before = hub.store.inner.run(run.id).await.unwrap().unwrap();
    assert_eq!(before.state, RunState::Running);

    // The member is declared gone, and no row of the store is read or
    // written for it from now on.
    assert!(
        hub.store
            .inner
            .leave_member(&NodeId("node-1".into()), true)
            .await
            .unwrap()
    );
    let stopped = hub.deployer.stop_carried_runs().await;
    assert_eq!(stopped, vec![run.id]);
    assert!(hub.fake.running_runs().is_empty(), "the unit is stopped");
    hub.until("what is left of the run to be removed", || async {
        tick(&hub).await;
        removals_of(&hub, run.id) == 1 && !hub.deployer.run_in_hand(run.id)
    })
    .await;
    assert_eq!(
        hub.store.inner.run(run.id).await.unwrap().unwrap(),
        before,
        "no row is written: the housekeeping of another member ends the run"
    );
    assert_eq!(ends_seen(&[&hub], run.id), 0);
}

/// [5.2d1b, C118(9), C119(1), C124] Among several members each node
/// sweeps the run directories that are its own. The directory of a run
/// that is over is left by a node while the member its row names lives,
/// and removed by that member with the run's unit. Once the member is
/// ended, a node of another name removes the directory alone and asks
/// no backend. A directory that no row names, and in which the helper
/// left nothing, stays: it cannot be told to be nobody's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_member_sweeps_the_run_directories_of_its_own_runs() {
    use openseat_store::testing_postgres::StoreAt;
    let one = Hub::with(member("node-1", RunLimits::default())).await;
    if matches!(&*one.host.at, StoreAt::Sqlite(_)) {
        eprintln!(
            "SKIPPED on SQLite (two members that are not ended at once): \
             each_member_sweeps_the_run_directories_of_its_own_runs"
        );
        return;
    }
    let two = Hub::on(one.host.clone(), member("node-2", RunLimits::default()));
    join_member_as(&one.store.inner, "node-2", "node-2", false).await;
    one.deployer.start_runner();
    let space = script(&one, "nightly", "").await;
    one.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    let run = one
        .deployer
        .request_run(space.id, Some(one.user))
        .await
        .unwrap();
    let over = one.run_ended(run.id).await;
    assert_eq!(over.state, RunState::Succeeded);
    assert_eq!(over.node_id, "node-1");
    one.until("the run's task to be gone", || async {
        !one.deployer.run_in_hand(run.id) && removals_of(&one, run.id) == 1
    })
    .await;

    // What a removal that failed leaves, and a directory nobody knows.
    let unknown = RunId::new();
    let dir = |id: RunId| one.layout.run_scratch(id);
    let leave = |id: RunId| {
        std::fs::create_dir_all(dir(id).join("output")).unwrap();
        std::fs::write(dir(id).join("output/index.html"), "left").unwrap();
    };
    leave(run.id);
    leave(unknown);

    // The other node leaves both.
    let swept = two.deployer.sweep_runs().await.unwrap();
    assert!(swept.removed.is_empty(), "{swept:?}");
    assert!(dir(run.id).exists() && dir(unknown).exists());
    assert_eq!(removals_of(&one, run.id), 1, "no backend was asked");

    // The run's member removes its own, with the unit.
    let swept = one.deployer.sweep_runs().await.unwrap();
    assert_eq!(swept.removed, vec![run.id], "{swept:?}");
    assert!(!dir(run.id).exists());
    assert!(dir(unknown).exists(), "nobody's, as far as anyone can tell");
    assert_eq!(removals_of(&one, run.id), 2);

    // Once the member is ended, a node of another name removes the
    // directory, and asks no backend for a unit of another host.
    leave(run.id);
    assert!(
        one.store
            .inner
            .leave_member(&NodeId("node-1".into()), true)
            .await
            .unwrap()
    );
    let swept = two.deployer.sweep_runs().await.unwrap();
    assert_eq!(swept.removed, vec![run.id], "{swept:?}");
    assert!(!dir(run.id).exists());
    assert!(dir(unknown).exists());
    assert_eq!(removals_of(&one, run.id), 2, "no backend was asked");
}

/// Makes `id` an active member beside the others: on a host of its own, the installation confirmed and the member seen.
async fn join_beside(hub: &Hub, id: &str, ino: u64) {
    use openseat_store::model::{HostMark, JoinRule, Joined, NewMember, Release};
    let store = &hub.store.inner;
    let node = NodeId(id.to_owned());
    let joined = store
        .join_member(
            &NewMember {
                id: node.clone(),
                name: id.to_owned(),
                release: Release {
                    text: "test".to_owned(),
                    serial: openseat_types::release::SERIAL,
                },
                platform: "test".to_owned(),
                fingerprints: std::collections::BTreeMap::new(),
                host: HostMark {
                    boot_id: format!("host-{ino}"),
                    lock_dev: 0,
                    lock_ino: ino,
                    pid: std::process::id(),
                    process_started: 0,
                },
                proof: "test".to_owned(),
            },
            &JoinRule {
                node_timeout: Duration::from_secs(30),
                succeeds: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(joined, Joined::Member(_)), "{joined:?}");
    store.confirm_several_nodes(hub.user).await.unwrap();
    assert!(
        store
            .witness_member(&node, &NodeId("node-1".to_owned()))
            .await
            .unwrap()
    );
    store.activate_member(&node).await.unwrap();
}

/// [5.2c3, M1] The run of a rollback that another member queued is taken
/// by the holder of the space and by no other member, though the version
/// it renders is in the database (a rollback's target always is); the
/// node that asked ends its wait by the run's row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollback_run_is_taken_by_the_holder_only_and_its_asker_follows_the_row() {
    let (one, two) = two(RunLimits::default()).await;
    if matches!(
        *one.host.at,
        openseat_store::testing_postgres::StoreAt::Sqlite(_)
    ) {
        eprintln!("skipped: SQLite admits one member; the test needs OPENSEAT_TEST_POSTGRES");
        return;
    }
    // The holder is a member whose deployer does not run yet.
    let three = Hub::on(one.host.clone(), member("node-3", RunLimits::default()));
    join_beside(&one, "node-3", 3).await;
    let space = one
        .deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, one.user)
        .await
        .unwrap()
        .0;
    let project = "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n\n\
                   [capacity]\nnodes = \"one\"\n"
        .to_owned();
    for text in ["# One\n", "# Two\n"] {
        one.fake
            .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", text)]));
        one.deploy(
            space.id,
            &[("openseat.toml", &project), ("report.qmd", text)],
        )
        .await;
    }
    let holder = NodeId("node-3".to_owned());
    if let Some(named) = one.store.holder_of(space.id).await.unwrap() {
        one.store.free_space(space.id, &named).await.unwrap();
    }
    assert_eq!(
        one.store.hold_space(space.id, &holder).await.unwrap(),
        Some(holder.clone())
    );
    // The first version's output is gone, so that the rollback renders.
    let first = one
        .store
        .list_versions(space.id)
        .await
        .unwrap()
        .into_iter()
        .find(|version| version.number == 1)
        .unwrap();
    for output in one.store.list_outputs(space.id).await.unwrap() {
        if output.version_id == first.id {
            let dir = one.layout.output(space.id, output.id);
            let _ = std::process::Command::new("chmod")
                .args(["-R", "u+w"])
                .arg(&dir)
                .status();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
    one.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "back")]));
    let change = one
        .deployer
        .activate_version(
            space.id,
            one.user,
            1,
            true,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    // Nobody but the holder may take it, and the holder is not running.
    for _ in 0..12 {
        tick(&one).await;
        tick(&two).await;
    }
    let queued = one.store.list_unfinished_runs_of(space.id).await.unwrap();
    assert!(!queued.is_empty(), "the rollback queued no run");
    assert!(
        queued
            .iter()
            .all(|run| run.state == RunState::Queued && run.node_id == "node-1"),
        "a member that does not hold the space took the run: {queued:?}"
    );
    assert!(
        !one.store
            .change(change.id)
            .await
            .unwrap()
            .unwrap()
            .state
            .is_terminal()
    );
    // The holder starts: it takes the run, and the asker is told its end.
    three.deployer.start_runner();
    one.until("the rollback to end", || async {
        tick(&one).await;
        tick(&two).await;
        tick(&three).await;
        one.store
            .change(change.id)
            .await
            .unwrap()
            .unwrap()
            .state
            .is_terminal()
    })
    .await;
    one.succeeded(&change).await;
    let runs = one.store.list_runs(space.id, None, 50).await.unwrap();
    let rollbacks: Vec<_> = runs
        .iter()
        .filter(|run| run.trigger == openseat_types::api::runs::RunTrigger::Rollback)
        .collect();
    assert!(!rollbacks.is_empty(), "{runs:?}");
    for run in rollbacks {
        assert_eq!(run.node_id, "node-3", "taken by the holder: {run:?}");
    }
}

/// [C159] The node that asked for a run follows the run's row to its end
/// by its own poll, also while its passes do nothing: `schedule` returns
/// early where the node may not start work, and with it the forgetting of
/// the runs that another member ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_asker_that_may_not_start_follows_the_row_of_a_run_another_member_took() {
    let (one, _two) = two(RunLimits::default()).await;
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    one.deployer.gate_starts({
        let closed = Arc::clone(&closed);
        Arc::new(move || !closed.load(std::sync::atomic::Ordering::SeqCst))
    });
    if matches!(
        *one.host.at,
        openseat_store::testing_postgres::StoreAt::Sqlite(_)
    ) {
        eprintln!("skipped: SQLite admits one member; the test needs OPENSEAT_TEST_POSTGRES");
        return;
    }
    // The holder is a member whose deployer does not run yet.
    let three = Hub::on(one.host.clone(), member("node-3", RunLimits::default()));
    join_beside(&one, "node-3", 3).await;
    let space = one
        .deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, one.user)
        .await
        .unwrap()
        .0;
    let project = "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n\n\
                   [capacity]\nnodes = \"one\"\n"
        .to_owned();
    for text in ["# One\n", "# Two\n"] {
        one.fake
            .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", text)]));
        one.deploy(
            space.id,
            &[("openseat.toml", &project), ("report.qmd", text)],
        )
        .await;
    }
    let holder = NodeId("node-3".to_owned());
    if let Some(named) = one.store.holder_of(space.id).await.unwrap() {
        one.store.free_space(space.id, &named).await.unwrap();
    }
    assert_eq!(
        one.store.hold_space(space.id, &holder).await.unwrap(),
        Some(holder.clone())
    );
    // The first version's output is gone, so that the rollback renders.
    let first = one
        .store
        .list_versions(space.id)
        .await
        .unwrap()
        .into_iter()
        .find(|version| version.number == 1)
        .unwrap();
    for output in one.store.list_outputs(space.id).await.unwrap() {
        if output.version_id == first.id {
            let dir = one.layout.output(space.id, output.id);
            let _ = std::process::Command::new("chmod")
                .args(["-R", "u+w"])
                .arg(&dir)
                .status();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
    one.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "back")]));
    let change = one
        .deployer
        .activate_version(
            space.id,
            one.user,
            1,
            true,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    // The asker's own passes do nothing from here on: it may not start work
    // (draining, a stale heartbeat, a stuck data directory), and the pass
    // that forgets the runs that another member ended does not run. Its
    // wait for the run ends by the run's row alone (C159).
    closed.store(true, std::sync::atomic::Ordering::SeqCst);
    three.deployer.start_runner();
    let mut ended = false;
    for _ in 0..200 {
        tick(&three).await;
        one.clock.advance(Duration::from_millis(300));
        one.breathe().await;
        if one
            .store
            .change(change.id)
            .await
            .unwrap()
            .unwrap()
            .state
            .is_terminal()
        {
            ended = true;
            break;
        }
    }
    assert!(
        ended,
        "the asker did not follow the run's row to its end while it may not start"
    );
    one.succeeded(&change).await;
    let runs = one.store.list_runs(space.id, None, 50).await.unwrap();
    assert!(
        runs.iter()
            .filter(|run| run.trigger == openseat_types::api::runs::RunTrigger::Rollback)
            .all(|run| run.node_id == "node-3"),
        "{runs:?}"
    );
}

/// [5.2e1, M-c] The run of a rollback or a deployment that waits for a node
/// that drains is taken by no one, as its version is in that process alone
/// or the space has no other holder: it is ended as failed with
/// `node.draining`, and the change that waits for it fails with that code.
/// A run whose version is stored while another member holds the space is
/// left to that holder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_that_waits_for_a_draining_node_fails_with_node_draining() {
    let (one, two) = two(RunLimits::default()).await;
    if matches!(
        *one.host.at,
        openseat_store::testing_postgres::StoreAt::Sqlite(_)
    ) {
        eprintln!("skipped: SQLite admits one member; the test needs OPENSEAT_TEST_POSTGRES");
        return;
    }
    let space = one
        .deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, one.user)
        .await
        .unwrap()
        .0;
    let project =
        "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n".to_owned();
    for text in ["# One\n", "# Two\n"] {
        one.fake
            .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", text)]));
        one.deploy(
            space.id,
            &[("openseat.toml", &project), ("report.qmd", text)],
        )
        .await;
    }
    let first = one
        .store
        .list_versions(space.id)
        .await
        .unwrap()
        .into_iter()
        .find(|version| version.number == 1)
        .unwrap();
    for output in one.store.list_outputs(space.id).await.unwrap() {
        if output.version_id == first.id {
            let dir = one.layout.output(space.id, output.id);
            let _ = std::process::Command::new("chmod")
                .args(["-R", "u+w"])
                .arg(&dir)
                .status();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
    // The node drains, and starts no run any more.
    one.deployer.begin_drain().await;
    one.deployer.release_runs();
    one.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "back")]));
    let change = one
        .deployer
        .activate_version(
            space.id,
            one.user,
            1,
            true,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    one.until("the rollback's run to be queued", || async {
        !one.store
            .list_unfinished_runs_of(space.id)
            .await
            .unwrap()
            .is_empty()
    })
    .await;
    for _ in 0..6 {
        tick(&two).await;
    }
    let queued = one.store.list_unfinished_runs_of(space.id).await.unwrap();
    assert!(
        queued
            .iter()
            .all(|run| run.state == RunState::Queued && run.node_id == "node-1"),
        "{queued:?}"
    );
    assert_eq!(one.deployer.fail_waiting_deployments().await, queued.len());
    assert_eq!(one.deployer.fail_waiting_deployments().await, 0);
    let ended = one.finish_change(&change).await;
    assert_eq!(ended.error_code, Some(ErrorCode::NodeDraining), "{ended:?}");
    for run in one.store.list_runs(space.id, None, 50).await.unwrap() {
        if run.trigger == openseat_types::api::runs::RunTrigger::Rollback {
            assert_eq!(run.state, RunState::Failed, "{run:?}");
            assert_eq!(run.reason, Some(ErrorCode::NodeDraining), "{run:?}");
        }
    }
}

/// Two members, and a space `shop` of the stand-in for `elixir`. The runner
/// of the second member is not started. `None` on SQLite.
async fn two_with_elixir() -> Option<(Hub, Hub, Space)> {
    let host = Hub::host(elixir::registry()).await;
    let settings = elixir::settings(host.dir.path());
    let runs = RunLimits::default;
    let one = Hub::on_with_settings(host, member("node-1", runs()), settings.clone());
    if matches!(
        *one.host.at,
        openseat_store::testing_postgres::StoreAt::Sqlite(_)
    ) {
        eprintln!("skipped: SQLite admits one member; the test needs OPENSEAT_TEST_POSTGRES");
        return None;
    }
    let two = Hub::on_with_settings(one.host.clone(), member("node-2", runs()), settings);
    one.deployer.start_runner();
    join_beside(&one, "node-2", 2).await;
    one.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    let space = one
        .deployer
        .ensure_space(&"shop".parse().unwrap(), "elixir", None, None, one.user)
        .await
        .unwrap()
        .0;
    Some((one, two, space))
}

/// `node-1` deploys the space that `node-2` holds.
async fn migrates_on_the_other(one: &Hub, space: &Space) -> Deployment {
    let holder = NodeId("node-2".to_owned());
    let held = one.store.hold_space(space.id, &holder).await.unwrap();
    assert_eq!(held, Some(holder));
    let project = elixir::project("shop", "[capacity]\nnodes = \"one\"\n");
    one.begin(space.id, &elixir::files(&project, "first", "migrate"))
        .await
}

/// The only run of the space, once it is in this state, and with its unit
/// when that is `running`.
async fn migration_in(hubs: [&Hub; 2], space: &Space, state: RunState) -> Run {
    let store = &hubs[0].store;
    hubs[0]
        .until("the state of the migration", || async {
            tick(hubs[0]).await;
            tick(hubs[1]).await;
            let runs = store.list_runs(space.id, None, 5).await.unwrap();
            // The row says `running` before the backend is asked for the unit.
            runs.first().is_some_and(|run| {
                run.state == state
                    && (state != RunState::Running
                        || hubs[0].fake.running_runs().contains(&run.id))
            })
        })
        .await;
    let mut runs = store.list_runs(space.id, None, 5).await.unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    runs.remove(0)
}

/// How many versions of the space are stored, whatever is said of them.
async fn stored(hub: &Hub, space: &Space) -> usize {
    hub.store.inner.list_versions(space.id).await.unwrap().len()
}

/// The version is no target of a rollback: the refusal says why and what to
/// do.
async fn is_no_target(hub: &Hub, space: &Space, number: u32) {
    let asked = openseat_deploy::Asked::by_the_hub;
    let deployer = &hub.deployer;
    let review = deployer
        .rollback_target(space.id, hub.user, number, false, &asked())
        .await
        .err();
    let request = deployer
        .activate_version(space.id, hub.user, number, false, asked())
        .await
        .err();
    for refused in [review, request] {
        let refused = refused.expect("a version that has not migrated is refused");
        assert_eq!(
            refused.code,
            ErrorCode::DeployMigrationFailed,
            "{refused:?}"
        );
        assert!(
            refused.message.contains("its migration has not succeeded")
                && refused.message.contains("Deploy"),
            "{}",
            refused.message
        );
    }
}

/// `node-2` deploys the space, and migrates it.
async fn the_other_deploys(two: &Hub, space: &Space) {
    let starts = two.fake.run_specs().len();
    let project = elixir::project("shop", "[capacity]\nnodes = \"one\"\n");
    let begun = two
        .begin(space.id, &elixir::files(&project, "second", "migrate"))
        .await;
    two.until("the next deployment to end", || async {
        tick(two).await;
        two.deployment(begun.id).await.state.is_terminal()
    })
    .await;
    let ended = two.finish(begun.id).await;
    assert_eq!(
        ended.state,
        DeploymentState::Succeeded,
        "{:?}",
        two.deployer.deployment_error(&ended)
    );
    assert_eq!(two.fake.run_specs().len(), starts + 1);
}

/// [EL5] The node that deploys goes away while its migration waits for the
/// holder: nobody runs it, and the next deployment migrates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migration_that_waits_ends_with_its_deployment() {
    let Some((one, two, space)) = two_with_elixir().await else {
        return;
    };
    let begun = migrates_on_the_other(&one, &space).await;
    let run = migration_in([&one, &two], &space, RunState::Queued).await;
    one.until("the deployment to name its migration", || async {
        one.deployment(begun.id).await.run_id == Some(run.id)
    })
    .await;
    goes_away(&one.store.inner, "node-1", "node-2").await;
    one.deployer.release_runs();
    two.deployer.start_runner();
    let ended = migration_in([&one, &two], &space, RunState::Cancelled).await;
    assert_eq!((ended.id, ended.started_at), (run.id, None));
    assert_eq!(ends_seen(&[&two], run.id), 1, "ended by the other node");
    assert!(one.fake.run_specs().is_empty(), "nothing was run");
    assert_eq!(
        two.deployment(begun.id).await.error_code,
        Some(ErrorCode::DeployInterrupted)
    );
    the_other_deploys(&two, &space).await;
}

/// [EL5] The node that deploys goes away while the holder runs its
/// migration: the holder stops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migration_that_runs_is_stopped_when_its_deployment_is_over() {
    let Some((one, two, space)) = two_with_elixir().await else {
        return;
    };
    two.deployer.start_runner();
    one.fake.push_run_behaviour(RunBehaviour::Hangs);
    let begun = migrates_on_the_other(&one, &space).await;
    let run = migration_in([&one, &two], &space, RunState::Running).await;
    assert_eq!(run.node_id, "node-2");
    one.until("the unit", || async {
        one.fake.running_runs() == vec![run.id]
    })
    .await;
    for _ in 0..5 {
        tick(&two).await;
    }
    assert_eq!(one.fake.running_runs(), vec![run.id], "it goes on");

    goes_away(&one.store.inner, "node-1", "node-2").await;
    one.deployer.release_runs();
    let ended = migration_in([&one, &two], &space, RunState::Cancelled).await;
    assert_eq!(ended.id, run.id);
    assert!(one.fake.running_runs().is_empty(), "its unit is gone");
    assert_eq!(
        two.deployment(begun.id).await.error_code,
        Some(ErrorCode::DeployInterrupted)
    );
    two.until("its version to be removed", || async {
        tick(&two).await;
        stored(&two, &space).await == 0
    })
    .await;
    the_other_deploys(&two, &space).await;
    assert_eq!(stored(&two, &space).await, 1);
}

/// [EL5] A version is stored for the node that runs its migration. Until the
/// migration has succeeded, no node takes it as the target of a rollback.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_whose_migration_runs_is_no_target_of_a_rollback() {
    let Some((one, two, space)) = two_with_elixir().await else {
        return;
    };
    two.deployer.start_runner();
    one.fake.push_run_behaviour(RunBehaviour::Hangs);
    let begun = migrates_on_the_other(&one, &space).await;
    let run = migration_in([&one, &two], &space, RunState::Running).await;
    assert_eq!(stored(&two, &space).await, 1, "stored for the holder");
    is_no_target(&two, &space, 1).await;
    is_no_target(&one, &space, 1).await;

    assert!(one.fake.end_run(run.id, RunEnd::Success, Some(0)));
    one.until("the deployment to end", || async {
        tick(&one).await;
        tick(&two).await;
        one.deployment(begun.id).await.state.is_terminal()
    })
    .await;
    assert_eq!(one.finish(begun.id).await.state, DeploymentState::Succeeded);
    let asked = openseat_deploy::Asked::by_the_hub();
    let target = two
        .deployer
        .rollback_target(space.id, two.user, 1, false, &asked)
        .await
        .unwrap();
    assert_eq!(target.number, 1);
}

/// [EL5] The node that deploys goes away during the migration, and the
/// version it stored cannot be removed: nobody rolls back to it, and the
/// housekeeping removes it later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_whose_node_went_away_while_it_migrated_is_no_target_of_a_rollback() {
    let Some((one, two, space)) = two_with_elixir().await else {
        return;
    };
    two.deployer.start_runner();
    one.fake.push_run_behaviour(RunBehaviour::Hangs);
    migrates_on_the_other(&one, &space).await;
    migration_in([&one, &two], &space, RunState::Running).await;
    let keeps = ("keeps_versions", "no version is deleted");
    two.refuse_writes(keeps, "DELETE", "versions", None, None)
        .await;
    goes_away(&one.store.inner, "node-1", "node-2").await;
    one.deployer.release_runs();
    migration_in([&one, &two], &space, RunState::Cancelled).await;
    for _ in 0..20 {
        tick(&two).await;
    }
    assert_eq!(stored(&two, &space).await, 1);
    is_no_target(&two, &space, 1).await;

    two.allow_writes("keeps_versions", "versions").await;
    let report = two.deployer.run_once(two.now()).await;
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(stored(&two, &space).await, 0);
    the_other_deploys(&two, &space).await;
}

/// [EL5] A cancel at the node that deploys stops the migration at the node
/// that holds the space, and the deployment ends after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_stops_the_migration_on_the_other_node() {
    let Some((one, two, space)) = two_with_elixir().await else {
        return;
    };
    two.deployer.start_runner();
    one.fake.push_run_behaviour(RunBehaviour::Hangs);
    let begun = migrates_on_the_other(&one, &space).await;
    let run = migration_in([&one, &two], &space, RunState::Running).await;
    assert_eq!(run.node_id, "node-2");
    one.deployer.cancel_deployment(begun.id).await.unwrap();
    one.until("the deployment to end", || async {
        tick(&one).await;
        tick(&two).await;
        one.deployment(begun.id).await.state.is_terminal()
    })
    .await;
    let row = one.deployer.run(run.id).await.unwrap();
    assert_eq!(row.state, RunState::Cancelled);
    assert!(one.fake.running_runs().is_empty(), "its unit is gone");
    let ended = one.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Cancelled);
    let error = one.deployer.deployment_error(&ended).unwrap();
    assert!(
        error.message.contains("cancelled during its migration"),
        "{}",
        error.message
    );
    the_other_deploys(&two, &space).await;
}

/// What the node that drives a deployment writes of its cancel, exactly
/// once, whichever node was asked; and that every node says the same of it.
async fn one_cancelled_end(one: &Hub, two: &Hub, id: DeploymentId, text: &str) {
    let ended = one.finish(id).await;
    assert_eq!(ended.state, DeploymentState::Cancelled, "{ended:?}");
    assert_eq!(ended.error_code, Some(ErrorCode::DeployCancelled));
    for hub in [one, two] {
        let error = hub.deployer.deployment_error(&ended).unwrap();
        assert_eq!(error.code, ErrorCode::DeployCancelled);
        assert!(error.message.contains(text), "{}", error.message);
    }
    let ends = |hub: &Hub| -> Vec<_> {
        let of = id.to_string();
        hub.events
            .all()
            .into_iter()
            .filter(|event| event.detail["deployment"] == of)
            .filter(|event| {
                ["succeeded", "failed", "cancelled"]
                    .iter()
                    .any(|end| event.kind == format!("deployment.{end}"))
            })
            .collect()
    };
    let (at_one, at_two) = (ends(one), ends(two));
    assert_eq!(at_one.len(), 1, "{at_one:?}");
    assert_eq!(at_one[0].kind, "deployment.cancelled");
    let said = at_one[0].detail["message"].as_str().unwrap_or_default();
    assert!(said.contains(text), "{said}");
    assert!(at_two.is_empty(), "{at_two:?}");
}

/// A cancel that is asked of another node than the one that builds: the
/// deployment ends as cancelled, and the node that builds stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_at_another_node_stops_the_build() {
    let Some((one, two, space)) = two_with_elixir().await else {
        return;
    };
    two.deployer.start_runner();
    one.backend.hold_prepare(true);
    let project = elixir::project("shop", "");
    let begun = one
        .begin(space.id, &elixir::files(&project, "first", "migrate"))
        .await;
    one.until("the build to begin", || async {
        one.backend.prepares_begun() > 0
    })
    .await;
    let row = two.deployer.cancel_deployment(begun.id).await.unwrap();
    assert_eq!(row.state, DeploymentState::Cancelled, "{row:?}");
    assert_eq!(row.error_code, Some(ErrorCode::DeployCancelled));
    // The build is still held: nothing but the cancel ends the task.
    one.until("the node that builds to stop", || async {
        tick(&one).await;
        !one.deployer.drives(begun.id)
    })
    .await;
    one_cancelled_end(&one, &two, begun.id, "the deployment was cancelled").await;
    one.backend.hold_prepare(false);
    assert!(one.fake.run_specs().is_empty(), "nothing migrated");
    the_other_deploys(&two, &space).await;
}

/// The same while the deployment is `migrating`, with the unit of its
/// migration on the node that is asked, and on the one that deploys.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_at_another_node_stops_the_migration() {
    for holder in ["node-2", "node-1"] {
        let Some((one, two, space)) = two_with_elixir().await else {
            return;
        };
        two.deployer.start_runner();
        one.fake.push_run_behaviour(RunBehaviour::Hangs);
        let begun = if holder == "node-2" {
            migrates_on_the_other(&one, &space).await
        } else {
            let project = elixir::project("shop", "[capacity]\nnodes = \"one\"\n");
            one.begin(space.id, &elixir::files(&project, "first", "migrate"))
                .await
        };
        let run = migration_in([&one, &two], &space, RunState::Running).await;
        assert_eq!(run.node_id, holder);
        let row = two.deployer.cancel_deployment(begun.id).await.unwrap();
        assert_eq!(row.state, DeploymentState::Cancelled, "{row:?}");
        one.until("the node that deploys to stop", || async {
            tick(&one).await;
            tick(&two).await;
            !one.deployer.drives(begun.id)
        })
        .await;
        one_cancelled_end(&one, &two, begun.id, "cancelled during its migration").await;
        let row = one.deployer.run(run.id).await.unwrap();
        assert_eq!(row.state, RunState::Cancelled, "{row:?}");
        assert!(one.fake.running_runs().is_empty(), "its unit is gone");
        assert_eq!(stored(&two, &space).await, 0, "its version is gone");
        the_other_deploys(&two, &space).await;
    }
}

/// A node that is asked to cancel the deployment of a member whose heartbeat
/// stopped ends it as interrupted: nothing is left to stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_of_a_silent_members_deployment_says_that_it_was_interrupted() {
    let Some((one, _two, space)) = two_with_elixir().await else {
        return;
    };
    one.backend.hold_prepare(true);
    let project = elixir::project("shop", "");
    let begun = one
        .begin(space.id, &elixir::files(&project, "first", "migrate"))
        .await;
    one.until("the build to begin", || async {
        one.backend.prepares_begun() > 0
    })
    .await;
    // For this node every heartbeat is too old.
    let config = DeployConfig {
        node_timeout: Duration::ZERO,
        ..member("node-2", RunLimits::default())
    };
    let two = Hub::on(one.host.clone(), config);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let row = two.deployer.cancel_deployment(begun.id).await.unwrap();
    assert_eq!(row.state, DeploymentState::Failed, "{row:?}");
    assert_eq!(row.error_code, Some(ErrorCode::DeployInterrupted));
    one.backend.hold_prepare(false);
}

/// A deployment that makes its version active is not cancelled at another
/// node either: that version may be the active one already.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_at_another_node_leaves_a_deployment_that_activates() {
    let Some((one, two, space)) = two_with_elixir().await else {
        return;
    };
    one.backend.hold_prepare(true);
    let project = elixir::project("shop", "");
    let begun = one
        .begin(space.id, &elixir::files(&project, "first", "migrate"))
        .await;
    one.until("the build to begin", || async {
        one.backend.prepares_begun() > 0
    })
    .await;
    let row = one.deployment(begun.id).await;
    let activating = Deployment {
        state: DeploymentState::Activating,
        ..row.clone()
    };
    one.store
        .update_deployment(&activating, row.state)
        .await
        .unwrap();
    let answer = two.deployer.cancel_deployment(begun.id).await.unwrap();
    assert_eq!(answer.state, DeploymentState::Activating);
    let row = one.deployment(begun.id).await;
    assert_eq!(row.state, DeploymentState::Activating);
    one.backend.hold_prepare(false);
}

/// The node that deploys was declared gone and goes on. By the time it hears
/// that its migration is over, another deployment of the space has counted
/// the version it stored: it leaves that version, or the other deployment
/// would find another number stored than its instances were told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_returns_leaves_the_version_a_newer_deployment_counted() {
    let Some((one, two, space)) = two_with_elixir().await else {
        return;
    };
    two.deployer.start_runner();
    one.fake.push_run_behaviour(RunBehaviour::Hangs);
    let begun = migrates_on_the_other(&one, &space).await;
    migration_in([&one, &two], &space, RunState::Running).await;
    assert_eq!(stored(&two, &space).await, 1);
    goes_away(&one.store.inner, "node-1", "node-2").await;
    // Without a move of the clock the first node looks at nothing.
    let project = elixir::project("shop", "[capacity]\nnodes = \"one\"\n");
    let next = two
        .begin(space.id, &elixir::files(&project, "second", "migrate"))
        .await;
    two.until_state(next.id, DeploymentState::Migrating).await;
    two.until("the first node to stop", || async {
        tick(&two).await;
        !one.deployer.drives(begun.id)
    })
    .await;
    two.until("the next deployment to end", || async {
        tick(&two).await;
        two.deployment(next.id).await.state.is_terminal()
    })
    .await;
    let ended = two.finish(next.id).await;
    assert_eq!(
        ended.state,
        DeploymentState::Succeeded,
        "{:?}",
        two.deployer.deployment_error(&ended)
    );
}

/// [EL5] A deployment among two nodes migrates once: when the node that
/// deploys holds the space, and when the other one does, which then takes
/// the run (C102).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migration_runs_once_with_two_nodes() {
    use openseat_types::api::runs::RunTrigger;
    let Some((one, two, space)) = two_with_elixir().await else {
        return;
    };
    two.deployer.start_runner();
    let project = elixir::project("shop", "[capacity]\nnodes = \"one\"\n");
    for (n, holder) in ["node-1", "node-2"].into_iter().enumerate() {
        let holder = NodeId(holder.to_owned());
        if let Some(named) = one.store.holder_of(space.id).await.unwrap() {
            one.store.free_space(space.id, &named).await.unwrap();
        }
        assert_eq!(
            one.store.hold_space(space.id, &holder).await.unwrap(),
            Some(holder.clone())
        );
        let text = format!("version {n}");
        let begun = one
            .begin(space.id, &elixir::files(&project, &text, "migrate"))
            .await;
        one.until("the migration to end", || async {
            tick(&one).await;
            tick(&two).await;
            let of_space = one.store.list_runs(space.id, None, 50).await.unwrap();
            of_space.len() > n && of_space.iter().all(|run| run.state.is_terminal())
        })
        .await;
        one.until("the deployment to end", || async {
            tick(&one).await;
            tick(&two).await;
            one.deployment(begun.id).await.state.is_terminal()
        })
        .await;
        let of_space = one.store.list_runs(space.id, None, 50).await.unwrap();
        assert_eq!(of_space.len(), n + 1, "{of_space:?}");
        let run = &of_space[0];
        assert_eq!(
            (run.trigger, run.state, run.node_id.as_str()),
            (RunTrigger::Migrate, RunState::Succeeded, holder.as_str())
        );
        assert_eq!(one.fake.run_specs().len(), n + 1, "one start for each");
        let ended = one.finish(begun.id).await;
        assert_eq!(
            ended.state,
            openseat_store::model::DeploymentState::Succeeded,
            "{:?}",
            one.deployer.deployment_error(&ended)
        );
        assert_eq!(ended.run_id, Some(run.id));
    }
}
