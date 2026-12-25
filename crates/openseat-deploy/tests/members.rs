//! Whose unfinished work a Hub ends (stage 5, piece 5.2a2, C116): what
//! the earlier member of the same process left when it rejoined, and
//! what a start puts right among several members.

mod common;

use common::*;
use openseat_store::model::{ChangeState, DeploymentState};
use openseat_store::repo::{DeploymentRepo, MemberRepo};
use openseat_types::error::ErrorCode;

/// Puts an ended deployment back as its driver left it when it could
/// write no end: unfinished.
async fn unfinish(hub: &Hub, id: openseat_types::id::DeploymentId) {
    let mut row = hub.store.deployment(id).await.unwrap().unwrap();
    let expected = row.state;
    row.state = DeploymentState::Activating;
    row.finished_at = None;
    hub.store.update_deployment(&row, expected).await.unwrap();
}

async fn state_of(hub: &Hub, id: openseat_types::id::DeploymentId) -> DeploymentState {
    hub.store.deployment(id).await.unwrap().unwrap().state
}

/// [C116(1)] A process that rejoined as another member ends what its
/// earlier member left unfinished: a deployment whose version is active
/// as succeeded, any other as failed with `deploy.interrupted`, and the
/// changes it drove as failed. The space takes the next deployment at
/// once. What is left then is ended by the housekeeping, which knows the
/// earlier member's rows as this process's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_earlier_member_left_is_ended_once_the_process_is_another_member() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    let first = hub
        .deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let second = hub
        .deploy(space.id, &fastapi_files(&project, "# second version\n"))
        .await;
    let earlier = config().node_id;
    assert_eq!(first.node_id, earlier);
    // A change of the earlier member, left unfinished too.
    let change = hub.deployer.restart(space.id, hub.user).await.unwrap();
    let change = hub.finish_change(&change).await;
    assert_eq!(change.state, ChangeState::Succeeded);
    let mut left = change.clone();
    left.state = ChangeState::Applying;
    left.finished_at = None;
    hub.store
        .update_change(&left, ChangeState::Succeeded)
        .await
        .unwrap();
    for done in [&first, &second] {
        unfinish(&hub, done.id).await;
    }

    // The process is another member now. The housekeeping of a process
    // that never was the earlier member would leave the rows alone.
    hub.deployer.set_member("node-2");
    assert_eq!(hub.deployer.node_id(), "node-2");
    let ended = hub
        .deployer
        .end_member_work(&earlier, &[change.id])
        .await
        .unwrap();
    let mut ids = ended.deployments.clone();
    ids.sort();
    let mut both = vec![first.id, second.id];
    both.sort();
    assert_eq!(ids, both);
    assert_eq!(ended.changes, 1);
    let row = hub.store.deployment(first.id).await.unwrap().unwrap();
    assert_eq!(row.state, DeploymentState::Failed, "{row:?}");
    assert_eq!(row.error_code, Some(ErrorCode::DeployInterrupted));
    assert_eq!(row.node_id, earlier, "the row names who drove it");
    assert_eq!(state_of(&hub, second.id).await, DeploymentState::Succeeded);
    let change = hub.store.change(change.id).await.unwrap().unwrap();
    assert_eq!(change.state, ChangeState::Failed, "{change:?}");
    assert_eq!(change.error_code, Some(ErrorCode::DeployInterrupted));
    assert!(
        hub.store
            .list_unfinished_deployments()
            .await
            .unwrap()
            .is_empty()
    );
    // Again: nothing is left to end.
    let again = hub.deployer.end_member_work(&earlier, &[change.id]).await;
    assert_eq!(again.unwrap(), openseat_deploy::EndedWork::default());

    // The space is free, and the next deployment is the new member's.
    let third = hub
        .deploy(space.id, &fastapi_files(&project, "# third version\n"))
        .await;
    assert_eq!(third.node_id, "node-2");

    // What the ending at the rejoin missed, the housekeeping ends: rows
    // of the member this process was before, and of the one it is now.
    unfinish(&hub, first.id).await;
    unfinish(&hub, third.id).await;
    assert_eq!(hub.deployer.release_undriven_locks().await.unwrap(), 2);
    assert_eq!(state_of(&hub, first.id).await, DeploymentState::Failed);
    assert_eq!(state_of(&hub, third.id).await, DeploymentState::Succeeded);
    // Rows of a member this process never was are not its own.
    let other = Hub::on(
        hub.host.clone(),
        openseat_deploy::DeployConfig {
            node_id: "node-9".into(),
            ..config()
        },
    );
    unfinish(&hub, first.id).await;
    assert_eq!(other.deployer.release_undriven_locks().await.unwrap(), 0);
    assert_eq!(state_of(&hub, first.id).await, DeploymentState::Activating);
}

/// [C116(2)] What a start puts right. Among several members: the work
/// stored with its own id, with an ended member of its own name, and
/// with no member at all; not that of an ended member of another name
/// (the janitor's), nor that of a member that is not ended. A build
/// directory is removed unless its deployment is left unfinished for
/// another. In a build that admits one member, the start takes the
/// work of every ended member, as before the members.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_among_several_members_puts_right_its_own_nodes_work_only() {
    let hub = Hub::new().await;
    // The members, before any row: an ended one of another name, and one
    // of another name that lives. (On SQLite a join ends every other
    // row; this process's own is then ended, and is still its own.)
    let store = &hub.store.inner;
    join_member_as(store, "c1", "c", false).await;
    assert!(
        store
            .leave_member(&openseat_store::model::NodeId("c1".into()), false)
            .await
            .unwrap()
    );
    join_member_as(store, "b1", "b", false).await;

    // One deployment of each: this node's, the ended other's, the living
    // other's, and one that names no member.
    let mut rows = Vec::new();
    for (node, space) in [
        ("node-1", "mine"),
        ("c1", "ended-other"),
        ("b1", "living-other"),
        ("nobody", "no-member"),
    ] {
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
        assert_eq!(done.node_id, node);
        // Activated nothing new since: its end would be `failed`.
        let mut row = hub.store.deployment(done.id).await.unwrap().unwrap();
        row.state = DeploymentState::Restoring;
        row.finished_at = None;
        row.version_id = None;
        hub.store
            .update_deployment(&row, DeploymentState::Succeeded)
            .await
            .unwrap();
        let build = hub
            .layout
            .data_dir()
            .join("builds")
            .join(done.id.to_string());
        std::fs::create_dir_all(build.join("cache")).unwrap();
        rows.push((node, done.id, build));
    }
    let stray = hub.layout.data_dir().join("builds").join("0193-stray");
    std::fs::create_dir_all(&stray).unwrap();
    // An environment's build has a name of a deployment's form and no
    // row: it may be a living member's.
    let environment = hub
        .layout
        .data_dir()
        .join("builds")
        .join(openseat_types::id::DeploymentId::new().to_string());
    std::fs::create_dir_all(&environment).unwrap();
    let state = |index: usize| state_of(&hub, rows[index].1);

    // A start among several members.
    let several = Hub::on(
        hub.host.clone(),
        openseat_deploy::DeployConfig {
            one_member: false,
            ..config()
        },
    );
    let report = several.deployer.recover().await.unwrap();
    let mut ended = report.deployments.clone();
    ended.sort();
    let mut wanted = vec![rows[0].1, rows[3].1];
    wanted.sort();
    assert_eq!(ended, wanted, "its own and the one of no member");
    assert_eq!(state(0).await, DeploymentState::Failed);
    assert_eq!(state(3).await, DeploymentState::Failed);
    assert_eq!(state(1).await, DeploymentState::Restoring, "the janitor's");
    assert_eq!(
        state(2).await,
        DeploymentState::Restoring,
        "its member lives"
    );
    // A build directory goes with its deployment: those of the two
    // deployments this start ended are removed, the two others are kept,
    // and what no deployment names is not judged.
    assert!(rows[1].2.exists());
    assert!(rows[2].2.exists());
    assert!(stray.exists());
    assert!(environment.exists(), "a build that no deployment names");
    for index in [0, 3] {
        assert!(!rows[index].2.exists(), "{}", rows[index].0);
    }
    assert_eq!(report.temp_dirs, 2);

    // A start of a build that admits one member: every ended member's
    // work is its own; a living member's is still left.
    let one = Hub::on(hub.host.clone(), config());
    let report = one.deployer.recover().await.unwrap();
    assert_eq!(report.deployments, vec![rows[1].1]);
    assert_eq!(state(1).await, DeploymentState::Failed);
    assert_eq!(state(2).await, DeploymentState::Restoring);
    assert!(!rows[1].2.exists());
    assert!(rows[2].2.exists());
}

/// [C122(3)] The deployment of a member that lives gets no end from
/// another start, also when its log is in this start's log directory and
/// has no result. The row is ended as interrupted, and the log's result
/// is cut off: all that the recovery asks before it writes an end, but
/// for whose work it is. A start among several members writes nothing.
/// Once the member is ended, a start that takes its work writes the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_deployment_of_a_living_member_gets_no_end_from_another_start() {
    let hub = Hub::new().await;
    let store = &hub.store.inner;
    join_member_as(store, "b1", "b", false).await;
    let as_b = Hub::on(
        hub.host.clone(),
        openseat_deploy::DeployConfig {
            node_id: "b1".into(),
            ..config()
        },
    );
    let project = project("sales", "");
    let space = as_b.space("sales").await;
    let done = as_b
        .deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    assert_eq!(done.node_id, "b1");
    // The row as a join leaves it, and the log as a cut leaves it.
    let mut row = hub.store.deployment(done.id).await.unwrap().unwrap();
    row.state = DeploymentState::Failed;
    row.error_code = Some(ErrorCode::DeployInterrupted);
    row.fault = Some(openseat_types::error::Fault::Hub);
    hub.store
        .update_deployment(&row, DeploymentState::Succeeded)
        .await
        .unwrap();
    let path = hub.deployer.logs().path(done.id);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    assert!(lines.pop().unwrap().contains("\"result\""));
    let cut = lines.join("\n") + "\n";
    std::fs::write(&path, &cut).unwrap();
    let failed = |hub: &Hub| {
        hub.events
            .all()
            .iter()
            .filter(|event| event.kind == "deployment.failed")
            .count()
    };

    let several = Hub::on(
        hub.host.clone(),
        openseat_deploy::DeployConfig {
            one_member: false,
            ..config()
        },
    );
    let report = several.deployer.recover().await.unwrap();
    assert_eq!(report.ends, vec![], "its member lives");
    assert_eq!(failed(&several), 0);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), cut);

    // The member is ended: a start that takes every ended member's work
    // writes the end.
    assert!(
        store
            .leave_member(&openseat_store::model::NodeId("b1".into()), false)
            .await
            .unwrap()
    );
    let one = Hub::on(hub.host.clone(), config());
    let report = one.deployer.recover().await.unwrap();
    assert_eq!(report.ends, vec![done.id]);
    assert_eq!(failed(&one), 1);
}

/// [C147(3), upgrade] A row of a release before the members names the
/// member `local`, and no row of the members has that id. A deployment
/// that a stop or a kill cut off is ended at the first start of the new
/// Hub, also among several nodes: an id in no row is never a member that
/// lives. Otherwise its space would stay `deploy.in_progress` for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_left_by_a_release_before_the_members_is_ended_at_the_first_start() {
    let hub = Hub::new().await;
    let as_local = Hub::on(
        hub.host.clone(),
        openseat_deploy::DeployConfig {
            node_id: "local".into(),
            ..config()
        },
    );
    let project = project("sales", "");
    let space = as_local.space("sales").await;
    let done = as_local
        .deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    assert_eq!(done.node_id, "local");
    // Each case starts from a row that a stop cut off.
    let cut = async || {
        let mut row = hub.store.deployment(done.id).await.unwrap().unwrap();
        let expected = row.state;
        row.state = DeploymentState::Restoring;
        row.finished_at = None;
        row.version_id = None;
        hub.store.update_deployment(&row, expected).await.unwrap();
    };
    // A build that admits one member, a build among several nodes with no
    // other member living, and one with another member that lives: in
    // every case the row that names no member is this start's.
    for (one_member, others_live) in [(true, false), (false, false), (false, true)] {
        cut().await;
        if others_live {
            join_member_as(&hub.store.inner, "alpha", "alpha", false).await;
        }
        let next = Hub::on(
            hub.host.clone(),
            openseat_deploy::DeployConfig {
                one_member,
                ..config()
            },
        );
        let report = next.deployer.recover().await.unwrap();
        assert_eq!(
            report.deployments,
            vec![done.id],
            "one_member {one_member}, others living {others_live}"
        );
        let ended = hub.store.deployment(done.id).await.unwrap().unwrap();
        assert_eq!(ended.state, DeploymentState::Failed);
    }
}

/// A node that was drained and did not end its row in an orderly way comes
/// back draining (piece 5.2e1). It starts: what it may not begin while it
/// drains does not end the recovery. A Hub that may not work for another
/// reason still ends its start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_comes_back_draining_recovers() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let hub = Hub::new().await;
    let next = Hub::on(hub.host.clone(), config());
    let drains = Arc::new(AtomicBool::new(true));
    let asked = drains.clone();
    next.deployer.gate_starts(Arc::new(|| false));
    next.deployer
        .gate_draining(Arc::new(move || asked.load(Ordering::SeqCst)));
    next.deployer.recover().await.unwrap();
    drains.store(false, Ordering::SeqCst);
    let refused = next.deployer.recover().await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::StorageDatabaseUnavailable);
}
