//! The trees of environments under claims (stage 5, piece 5.2b2; C97,
//! C145): what a start touches, what holds an old tree, and what a
//! build that was cut off leaves.

mod common;

use common::*;
use openseat_deploy::DeployConfig;
use openseat_dispatch::{Gate, InstanceState, WantedSpec};
use openseat_exec::EnvKind;
use openseat_exec::env::{EnvRecord, Platform, RECORD_FILE};
use openseat_exec::fake::Behaviour;
use openseat_store::model::{
    ChangeState, ClaimReason, Deployment, DeploymentState, Environment, EnvironmentClaimed,
    EnvironmentKind, EnvironmentState, NodeId, PlaceClaim, PlaceLimits,
};
use openseat_store::repo::{
    DeploymentRepo, EnvironmentRepo, LeaseRepo, MemberRepo, PlacementRepo, SpaceRepo,
};
use openseat_store::testing_postgres::StoreAt;
use openseat_types::error::ErrorCode;
use openseat_types::id::{BuildId, DeploymentId, EnvironmentId};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const DAY: i64 = 86_400_000;

/// A Hub process of another member on the same host, with a backend of
/// its own over the same fake.
fn as_member(hub: &Hub, node: &str, one_member: bool) -> Hub {
    let mut host = hub.host.clone();
    host.backend = Scripted::new(host.fake.clone());
    Hub::on(
        host,
        DeployConfig {
            node_id: node.into(),
            one_member,
            ..config()
        },
    )
}

/// The row of an environment that is `building`, recorded on the test's
/// backend.
async fn environment_row(hub: &Hub, key: &str) -> Environment {
    let now = hub.now();
    let row = Environment {
        id: EnvironmentId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        key: key.to_owned(),
        kind: EnvironmentKind::PythonUv,
        private_space_id: None,
        state: EnvironmentState::Building,
        size: None,
        last_used_at: now,
        backend: Some(DEFAULT.to_owned()),
        image_id: None,
    };
    hub.store.insert_environment(&row).await.unwrap();
    row
}

/// What a member that builds leaves on the shared directory: its tree
/// with a file in it, and the note of the build beside it.
fn build_under_way(hub: &Hub, tree: &str) -> (PathBuf, PathBuf) {
    let dir = hub.layout.environment(tree);
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    std::fs::write(dir.join("lib/half-written"), "junk").unwrap();
    let note = dir.with_file_name(format!(".building-{tree}"));
    std::fs::write(&note, BuildId::new().to_string()).unwrap();
    (dir, note)
}

async fn state_of(hub: &Hub, id: EnvironmentId) -> EnvironmentState {
    hub.store.environment(id).await.unwrap().unwrap().state
}

/// [C145(1), (M1)] A member that starts while another builds on the shared
/// directory removes nothing of that build and does not mark its row
/// failed: the note, the tree and the claim are the builder's. A start that
/// cannot tell whose an ended member's build is leaves it too. A start
/// that takes over the work of ended members lets go of their claims and
/// removes the trees they were making.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_touches_only_the_builds_of_the_members_it_takes_over() {
    let hub = Hub::new().await;
    let store = &hub.store.inner;
    let key = "a".repeat(64);
    let row = environment_row(&hub, &key).await;
    join_member_as(store, "a1", "a", false).await;
    let a1 = NodeId("a1".into());
    assert_eq!(
        store
            .claim_environment(row.id, &a1, hub.now())
            .await
            .unwrap(),
        EnvironmentClaimed::Yes(1)
    );
    let tree = format!("{key}.1");
    let (dir, note) = build_under_way(&hub, &tree);
    let whole = |why: &str| {
        assert!(note.exists(), "the note: {why}");
        assert!(dir.join("lib/half-written").exists(), "the tree: {why}");
    };

    // A member that lives is building: a start of another member leaves
    // all of it.
    let several = as_member(&hub, "b1", false);
    several.deployer.recover().await.unwrap();
    whole("a member that lives builds it");
    let claim = hub.store.environment_claim(row.id).await.unwrap().unwrap();
    assert_eq!(claim.held_by, Some((a1.clone(), 1)));
    assert_eq!(state_of(&hub, row.id).await, EnvironmentState::Building);

    // The member has ended, and is not of the start's name: its work is
    // the janitor's, and a start among several members leaves it.
    assert!(store.leave_member(&a1, true).await.unwrap());
    join_member_as(store, "b1", "b", false).await;
    let several = as_member(&hub, "b1", false);
    let report = several.deployer.recover().await.unwrap();
    whole("an ended member of another name");
    assert_eq!(report.environments, 0);
    assert_eq!(state_of(&hub, row.id).await, EnvironmentState::Building);
    // (A join on SQLite cleans the ended member at once and lets go of its
    // claim; where members live side by side the claim stands.)
    let several_members = !hub.store.held_builds().await.unwrap().is_empty();
    assert_eq!(
        several_members,
        matches!(&*hub.host.at, StoreAt::Postgres(_))
    );

    // A start of a build that admits one member takes the work of every
    // ended member: the claim is let go and its tree and note are gone.
    let one = as_member(&hub, "b1", true);
    let report = one.deployer.recover().await.unwrap();
    assert!(hub.store.held_builds().await.unwrap().is_empty());
    assert_eq!(state_of(&hub, row.id).await, EnvironmentState::Failed);
    if several_members {
        assert_eq!(report.environments, 1);
        assert!(!note.exists(), "the note of a build that is taken over");
        assert!(!dir.exists(), "the tree of a build that is taken over");
    }
}

/// [C145(M1)] A row that is `building` with a whole tree recorded, as a
/// deployment leaves it when it takes up a row that was marked for
/// removal, is judged by the tree it records: it is `ready` again at a
/// start, and nothing is removed. A row of a first build that a living
/// member makes is not marked failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_that_is_building_is_judged_by_its_recorded_tree() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    let environment = hub.active_version(space.id).await.environment_id.unwrap();
    let row = hub.store.environment(environment).await.unwrap().unwrap();
    let tree = hub.tree(&row).await;
    assert_ne!(tree, row.key, "the tree has the name of its claim");
    let marked = hub
        .store
        .set_environment_state(
            row.id,
            row.revision,
            EnvironmentState::Building,
            None,
            hub.now(),
        )
        .await
        .unwrap();
    assert_eq!(marked.state, EnvironmentState::Building);

    let next = as_member(&hub, "node-1", true);
    next.deployer.recover().await.unwrap();
    assert_eq!(state_of(&hub, row.id).await, EnvironmentState::Ready);
    assert_eq!(hub.tree(&row).await, tree, "the same tree is recorded");
    assert_eq!(
        next.backends.platform_changed(&tree).await.unwrap(),
        Some(false)
    );
}

/// [5.2b2] Two deployments of one bundle sent to two nodes at once build
/// the environment once: the second waits on the row, and succeeds
/// without building.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_deployments_of_one_bundle_at_once_build_the_environment_once() {
    let first = Hub::new().await;
    let second = as_member(&first, "b1", true);
    let (project_one, project_two) = (project("one", ""), project("two", ""));
    let one = first.space("one").await;
    let two = first.space("two").await;

    first.backend.hold_prepare(true);
    let begun = first
        .begin(one.id, &fastapi_files(&project_one, MAIN_PY))
        .await;
    first
        .until("the first build", || async {
            first.backend.prepares_begun() == 1
        })
        .await;
    let waiting = second
        .begin(two.id, &fastapi_files(&project_two, MAIN_PY))
        .await;
    second
        .until("the second deployment waits", || async {
            second
                .log_lines(waiting.id)
                .iter()
                .any(|line| line.contains("waits for it"))
        })
        .await;
    assert_eq!(
        second.backend.prepares_begun(),
        0,
        "the second does not build while the first does"
    );
    first.backend.hold_prepare(false);
    let built = first.finish(begun.id).await;
    let reused = second.finish(waiting.id).await;
    assert_eq!(built.state, DeploymentState::Succeeded);
    assert_eq!(reused.state, DeploymentState::Succeeded);

    let environment = first.active_version(one.id).await.environment_id.unwrap();
    assert_eq!(
        second.active_version(two.id).await.environment_id,
        Some(environment)
    );
    let claim = first
        .store
        .environment_claim(environment)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.last_number, 1, "one claim, one build");
    assert!(
        first
            .log_lines(begun.id)
            .iter()
            .any(|l| l == "the environment is built")
    );
    assert!(
        second
            .log_lines(waiting.id)
            .iter()
            .any(|l| l.contains("nothing is built")),
        "{:?}",
        second.log_lines(waiting.id)
    );
}

/// [5.2b2] A node that is cut from the database while it builds an
/// environment, and goes on writing files: it is declared gone, a second
/// node claims and builds the same key, and the first finishes. The row's
/// tree is the second's; the first's tree has another name, no row records
/// it, and the retention pass a day later removes it. The second node's
/// deployment succeeds; the cut node's own is ended by the cleaning of its
/// member, and its late end writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_cut_from_the_database_leaves_a_tree_that_retention_removes_a_day_later() {
    let hub = Hub::new().await;
    if hub.postgres_only("a_node_cut_from_the_database") {
        return;
    }
    let store = &hub.store.inner;
    join_member_as(store, "a1", "a", false).await;
    join_member_as(store, "b1", "b", false).await;
    let cut = as_member(&hub, "a1", false);
    let second = as_member(&hub, "b1", false);
    let (project_one, project_two) = (project("one", ""), project("two", ""));
    let one = hub.space("one").await;
    let two = hub.space("two").await;

    cut.backend.hold_prepare(true);
    let begun = cut
        .begin(one.id, &fastapi_files(&project_one, MAIN_PY))
        .await;
    cut.until("the build of the node that is cut", || async {
        cut.backend.prepares_begun() == 1
    })
    .await;
    let held = hub.store.held_builds().await.unwrap();
    assert_eq!(held.len(), 1);
    let (environment, holder, number) = held[0].clone();
    assert_eq!((holder.as_str(), number), ("a1", 1));
    let row = hub.store.environment(environment).await.unwrap().unwrap();
    let first_tree = format!("{}.1", row.key);
    // The node goes on writing files to its tree.
    let first_dir = hub.layout.environment(&first_tree);
    std::fs::create_dir_all(first_dir.join("lib")).unwrap();
    std::fs::write(first_dir.join("lib/written-after-the-cut"), "x").unwrap();

    // It is declared gone and cleaned: its claim is let go.
    let me = NodeId("node-1".into());
    let openseat_store::model::Leased::Held(lease) = store
        .hold_lease("janitor", &me, Duration::from_secs(30))
        .await
        .unwrap()
    else {
        panic!("a lease for the cleaning");
    };
    assert!(
        store
            .leave_member(&NodeId("a1".into()), true)
            .await
            .unwrap()
    );
    store
        .clean_member(&NodeId("a1".into()), &lease)
        .await
        .unwrap()
        .expect("the member is cleaned");
    assert!(hub.store.held_builds().await.unwrap().is_empty());

    // A second node claims and builds the same key.
    let done = second
        .deploy(two.id, &fastapi_files(&project_two, MAIN_PY))
        .await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    let claim = hub
        .store
        .environment_claim(environment)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.tree.as_deref(),
        Some(format!("{}.2", row.key).as_str())
    );
    let second_tree = claim.tree.unwrap();

    // The first finishes: it writes no end, and its tree is not the row's.
    cut.backend.hold_prepare(false);
    let ended = cut.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed, "{ended:?}");
    assert_eq!(
        hub.store
            .environment_claim(environment)
            .await
            .unwrap()
            .unwrap()
            .tree,
        Some(second_tree.clone()),
        "the row's tree is the second's"
    );
    assert!(
        !hub.store
            .recorded_trees()
            .await
            .unwrap()
            .contains(&first_tree)
    );
    assert!(first_dir.exists());
    assert_eq!(
        hub.store.deployment(done.id).await.unwrap().unwrap().state,
        DeploymentState::Succeeded
    );

    // A pass the same day leaves it: it may not be a day old yet. A pass a
    // day after it was written removes it, by the pass's own clock.
    let wrote = std::time::UNIX_EPOCH + Duration::from_millis(u64::try_from(hub.now()).unwrap());
    std::fs::File::open(&first_dir)
        .unwrap()
        .set_modified(wrote)
        .unwrap();
    let report = hub.deployer.run_once(hub.now() + DAY / 2).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(first_dir.exists(), "not a day old");
    let report = hub.deployer.run_once(hub.now() + DAY + 1).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(!first_dir.exists(), "the tree of the cut node is removed");
    assert!(
        hub.store
            .recorded_trees()
            .await
            .unwrap()
            .contains(&second_tree),
        "the second's tree is the row's"
    );
}

/// What an earlier platform left: the record of the tree that says it was
/// built for another platform, so that the next deployment builds a new
/// tree beside it.
fn built_for_another_platform(hub: &Hub, tree: &str) -> PathBuf {
    let mut before: Platform = platform();
    before.os_version = "0".into();
    let record = EnvRecord {
        key: tree.to_owned(),
        kind: EnvKind::PythonUvLock,
        platform: before,
        interpreter: openseat_exec::Interpreter {
            version: "3.12.0".into(),
            path: "/usr/bin/python3".into(),
        },
        private_space_id: None,
        built_at: 0,
    };
    let dir = hub.layout.environment(tree);
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    std::fs::write(dir.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();
    dir
}

/// A deployment of the space that is under way as far as the database
/// says (nothing drives it): the space is busy, and nothing gives it its
/// spec anew while it lasts (C149(4)).
async fn busy_with_a_deployment(hub: &Hub, space: &openseat_store::model::Space) -> Deployment {
    let node = hub.deployer.config().node_id.clone();
    busy_on_node(hub, space, &node).await
}

/// As [`busy_with_a_deployment`], of the node `node`.
async fn busy_on_node(hub: &Hub, space: &openseat_store::model::Space, node: &str) -> Deployment {
    busy_on_node_with(hub, space, node, None).await
}

/// As [`busy_on_node`]; `made` is the version the row names, if any.
async fn busy_on_node_with(
    hub: &Hub,
    space: &openseat_store::model::Space,
    node: &str,
    made: Option<openseat_types::id::VersionId>,
) -> Deployment {
    let version = hub.active_version(space.id).await;
    let row = Deployment {
        id: DeploymentId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        space_id: space.id,
        bundle_id: Some(version.bundle_id),
        foreign_bundle_id: None,
        keep_settings: false,
        user_id: hub.user,
        state: DeploymentState::Starting,
        error_code: None,
        fault: None,
        version_id: made,
        finished_at: None,
        node_id: node.to_owned(),
        run_id: None,
        source: None,
        trigger: Default::default(),
    };
    hub.store.lock_space(&row).await.unwrap();
    row
}

/// Ends what [`busy_with_a_deployment`] began.
async fn end_busy(hub: &Hub, row: &Deployment) {
    let mut end = row.clone();
    end.state = DeploymentState::Failed;
    end.updated_at = hub.now();
    end.finished_at = Some(hub.now());
    hub.store
        .update_deployment(&end, DeploymentState::Starting)
        .await
        .unwrap();
}

/// Two spaces on one environment, deployed, and the environment rebuilt by
/// a deployment of the first: the old tree, the first space and the second.
async fn one_rebuilt_for_two(
    hub: &Hub,
) -> (
    PathBuf,
    String,
    openseat_store::model::Space,
    openseat_store::model::Space,
    WantedSpec,
) {
    let (project_a, project_b) = (project("a", ""), project("b", ""));
    let files_a = fastapi_files(&project_a, MAIN_PY);
    let a = hub.space("a").await;
    let b = hub.space("b").await;
    hub.deploy(a.id, &files_a).await;
    hub.deploy(b.id, &fastapi_files(&project_b, MAIN_PY)).await;
    let environment = hub.active_version(a.id).await.environment_id.unwrap();
    assert_eq!(
        hub.active_version(b.id).await.environment_id,
        Some(environment)
    );
    let row = hub.store.environment(environment).await.unwrap().unwrap();
    let old = hub.tree(&row).await;
    let dir = built_for_another_platform(hub, &old);
    assert_eq!(hub.instances(b.id, InstanceState::Ready).len(), 1);
    // The spec of the second space as it is before the rebuild: it names
    // the old tree.
    let old_spec = hub.deployer.wanted_spec(b.id).await.unwrap().unwrap();
    assert_eq!(old_spec.environment_tree.as_deref(), Some(old.as_str()));
    // The first is deployed again: a new tree, beside the old one. The
    // spaces that use the environment are given their spec anew (C147(2)),
    // so the second goes on from the new tree.
    hub.deploy(a.id, &files_a).await;
    let new = hub.tree(&row).await;
    assert_ne!(new, old, "a new tree");
    assert!(dir.join(RECORD_FILE).exists(), "the old tree is left");
    let new_path = hub.layout.environment(&new);
    hub.until("the second space on the new tree", || async {
        let status = hub.dispatcher.status(b.id).unwrap();
        status.environment_tree.as_deref() == Some(new.as_str())
            && hub.instances(b.id, InstanceState::Ready).len() == 1
            && hub
                .instances(b.id, InstanceState::Ready)
                .iter()
                .all(|i| hub.spec_of(i).env_path == new_path)
            && status
                .instances
                .iter()
                .all(|i| i.state.is_terminal() || i.state == InstanceState::Ready)
    })
    .await;
    (dir, new, a, b, old_spec)
}

/// [C145(2)] An old tree is held by what runs from it, whatever the
/// database holds. A space that runs from the old tree and has a deployment
/// under way (a row that nothing drives, so that the clean-up leaves the
/// space alone, C149(4)) holds it past the day; the tree goes after the
/// deployment is over, the space was given its spec anew and its instance
/// has ended. The space that is not busy is in the test below.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_tree_stays_while_a_space_with_a_deployment_under_way_runs_from_it() {
    let hub = Hub::new().await;
    let (old, new, a, b, old_spec) = one_rebuilt_for_two(&hub).await;
    let old_path = old.clone();
    // The second space runs from the old tree.
    hub.dispatcher
        .set_spec(b.id, old_spec, Gate::Force)
        .wait()
        .await
        .unwrap();
    hub.until("an instance of `b` on the old tree", || async {
        hub.instances(b.id, InstanceState::Ready)
            .iter()
            .any(|i| hub.spec_of(i).env_path == old_path)
    })
    .await;

    // Two days on: the old tree is past its day, and `b` runs from it. The
    // space has a deployment under way, so that the clean-up leaves it on
    // the tree it names (C149(4)).
    let busy = busy_with_a_deployment(&hub, &b).await;
    for days in [2, 5] {
        let report = hub.deployer.run_once(hub.now() + days * DAY).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(old.join(RECORD_FILE).exists(), "kept at day {days}");
    }
    // The space is given its spec anew: its instance goes on the new tree
    // and the one on the old tree ends. The pass after removes the old
    // tree, and not the one the row records.
    end_busy(&hub, &busy).await;
    hub.deployer.respec(b.id).await;
    hub.until("`b` on the new tree only", || async {
        let status = hub.dispatcher.status(b.id).unwrap();
        status.environment_tree.as_deref() == Some(new.as_str())
            && status.instances.iter().all(|i| {
                i.state.is_terminal() || i.environment_tree.as_deref() == Some(new.as_str())
            })
    })
    .await;
    let report = hub.deployer.run_once(hub.now() + 5 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(!old.exists(), "the old tree goes after the respec");
    assert!(
        hub.store
            .removable_old_trees(hub.now() + 9 * DAY)
            .await
            .unwrap()
            .is_empty(),
        "it is forgotten once removed"
    );
    assert!(hub.store.recorded_trees().await.unwrap().contains(&new));
    drop(a);
}

/// [C147(2)] A space with no instance, which is the default (a minimum of
/// 0), holds the tree its spec names while it has a deployment under way
/// (which keeps the clean-up from giving it its spec anew, C149(4)). Its
/// next start works from that tree; once the deployment is over and the
/// space is given its spec anew, the old tree goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_space_with_a_deployment_under_way_holds_the_tree_its_spec_names_and_its_next_start_works()
 {
    let hub = Hub::new().await;
    let (old, new, a, b, old_spec) = one_rebuilt_for_two(&hub).await;
    let old_path = old.clone();
    // `b` is idle, with the spec that names the old tree.
    for instance in hub.instances(b.id, InstanceState::Ready) {
        hub.dispatcher.stop_instance(b.id, &instance).unwrap();
    }
    hub.until("no instance of `b`", || async {
        let status = hub.dispatcher.status(b.id).unwrap();
        status.instances.iter().all(|i| i.state.is_terminal())
    })
    .await;
    hub.dispatcher
        .set_spec(b.id, old_spec, Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    assert_eq!(
        hub.dispatcher
            .status(b.id)
            .unwrap()
            .environment_tree
            .as_deref(),
        Some(old.file_name().unwrap().to_str().unwrap())
    );
    assert!(hub.instances(b.id, InstanceState::Ready).is_empty());

    // Past the day, twice: nothing runs from the old tree, and its spec
    // still names it (the space has a deployment under way, which keeps the
    // clean-up from giving it its spec anew, C149(4)).
    let busy = busy_with_a_deployment(&hub, &b).await;
    for days in [2, 6] {
        let report = hub.deployer.run_once(hub.now() + days * DAY).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(old.join(RECORD_FILE).exists(), "kept at day {days}");
    }
    // The next start works, from the tree that was kept.
    hub.served_by(b.id).await;
    let ready = hub.instances(b.id, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    assert_eq!(hub.spec_of(&ready[0]).env_path, old_path);

    // The space is given its spec anew: the old tree is let go.
    end_busy(&hub, &busy).await;
    hub.deployer.respec(b.id).await;
    hub.until("`b` on the new tree only", || async {
        let status = hub.dispatcher.status(b.id).unwrap();
        status.environment_tree.as_deref() == Some(new.as_str())
            && status.instances.iter().all(|i| {
                i.state.is_terminal() || i.environment_tree.as_deref() == Some(new.as_str())
            })
    })
    .await;
    let report = hub.deployer.run_once(hub.now() + 6 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(!old.exists(), "the old tree goes once nothing names it");
    drop(a);
}

/// [C150(3)] A sharer that is idle (no deployment, no change) and has a
/// running instance on the old tree is not busy: the clean-up moves its spec
/// to the proved tree, and the old tree stays while that instance runs. Once
/// the instance is replaced by one on the new tree, the next pass removes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sharer_that_is_not_busy_and_runs_on_the_old_tree_keeps_it_until_its_instance_is_replaced()
 {
    let hub = Hub::new().await;
    let (old, dir, a, b) = sharing_pair(&hub).await;
    assert_eq!(hub.instances(b.id, InstanceState::Ready).len(), 1);
    // The candidate of `a` is ready; the first giving to `b` is refused, so
    // `b` goes on with its instance on the old tree and a spec that names it.
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(0));
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let project_a = project("a", "");
    let done = hub.deploy(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    let row = hub
        .store
        .environment(hub.active_version(a.id).await.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let new = hub.tree(&row).await;
    assert_ne!(new, old);
    for _ in 0..40 {
        hub.breathe().await;
    }
    let named = |space| hub.dispatcher.status(space).unwrap().environment_tree;
    assert_eq!(named(b.id).as_deref(), Some(old.as_str()), "`b` is stale");
    let on_old = |space| {
        hub.instances(space, InstanceState::Ready)
            .iter()
            .any(|i| hub.spec_of(i).env_path == dir)
    };
    assert!(on_old(b.id), "an instance of `b` runs on the old tree");
    // The next giving to `b` is ready only as time passes: the clean-up moves
    // the spec, and the old instance goes on running meanwhile.
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(3));
    let candidates = hub.fake.specs().len();
    let report = hub.deployer.run_once(hub.now() + 2 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    hub.until("the clean-up gives `b` the new spec", || async {
        hub.fake.specs().len() > candidates
    })
    .await;
    assert!(
        on_old(b.id),
        "the instance on the old tree is not replaced yet"
    );
    assert!(
        dir.join(RECORD_FILE).exists(),
        "the old tree stays while an instance runs from it"
    );
    // The instance is replaced as time passes; the old tree goes after.
    for _ in 0..4000 {
        if !on_old(b.id) && hub.instances(b.id, InstanceState::Ready).len() == 1 {
            break;
        }
        hub.clock.advance(Duration::from_secs(1));
        hub.breathe().await;
    }
    assert!(!on_old(b.id), "the instance was replaced");
    let report = hub.deployer.run_once(hub.now() + 2 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(!dir.exists(), "the old tree goes once nothing runs from it");
    let ready = hub.instances(b.id, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    assert_eq!(
        hub.spec_of(&ready[0]).env_path,
        hub.layout.environment(&new)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_instances_run_from_the_new_tree_and_the_old_tree_goes_with_its_last_entry() {
    let hub = Hub::new().await;
    // The new tree, on either database: a space that starts again runs from it.
    let (old, new, a, b, _) = one_rebuilt_for_two(&hub).await;
    // The node asks for the spec of `b` again, as it does when its entries
    // are stale: the instance that replaces the old one runs from the new
    // tree.
    hub.deployer.respec(b.id).await;
    let new_path = hub.layout.environment(&new);
    hub.until("the new instance of `b`", || async {
        let ready = hub.instances(b.id, InstanceState::Ready);
        ready.len() == 1 && hub.spec_of(&ready[0]).env_path == new_path
    })
    .await;

    if hub.postgres_only("the entries of another node hold the old tree") {
        return;
    }
    let store = &hub.store.inner;
    join_member_as(store, "alpha", "alpha", false).await;
    let alpha = NodeId("alpha".into());
    let version = hub.active_version(b.id).await;
    let wanted = match hub.store.wanted_of(&[b.id]).await.unwrap().first() {
        Some((_, wanted)) => *wanted,
        None => hub.store.declare_place(b.id, 0, 1).await.unwrap(),
    };
    let asked = PlaceClaim {
        short_for_ms: 0,
        node: alpha.clone(),
        space: b.id,
        version: version.id,
        wanted,
        limits: PlaceLimits {
            max: 4,
            min: 1,
            one: false,
        },
        reason: ClaimReason::Demand,
        user: None,
    };
    assert_eq!(
        hub.store.claim_place(&asked).await.unwrap(),
        openseat_store::model::Claimed::Yes
    );
    // Stop what runs here, so that only the entry of the other node holds.
    hub.dispatcher.remove_space(b.id).await;
    hub.dispatcher.remove_space(a.id).await;
    // A day has not passed.
    hub.deployer.run_once(hub.now() + DAY / 2).await;
    assert!(old.join(RECORD_FILE).exists(), "not a day old");
    // A day has passed, and the entry is still there.
    hub.deployer.run_once(hub.now() + 2 * DAY).await;
    assert!(
        old.join(RECORD_FILE).exists(),
        "an entry from before is there"
    );
    // The last entry has gone: the next pass removes the tree.
    hub.store
        .release_place(&alpha, b.id, version.id, wanted, None)
        .await
        .unwrap();
    hub.deployer.run_once(hub.now() + 2 * DAY).await;
    assert!(!old.exists(), "the old tree goes at the pass after");
}

/// A deployment that is cancelled while its environment is built lets go
/// of its claim: its member lives, so nothing else would, and every other
/// deployment of the environment would wait for it. The next deployment
/// builds under a new claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_deployment_lets_go_of_its_claim_on_the_build() {
    let hub = Hub::new().await;
    let (project_one, project_two) = (project("one", ""), project("two", ""));
    let (one, two) = (hub.space("one").await, hub.space("two").await);
    hub.backend.hold_prepare(true);
    let begun = hub
        .begin(one.id, &fastapi_files(&project_one, MAIN_PY))
        .await;
    hub.until("the build", || async { hub.backend.prepares_begun() == 1 })
        .await;
    assert_eq!(hub.store.held_builds().await.unwrap().len(), 1);
    hub.deployer.cancel_deployment(begun.id).await.unwrap();
    let ended = hub.finish(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Cancelled);
    hub.until("the claim is let go", || async {
        hub.store.held_builds().await.unwrap().is_empty()
    })
    .await;
    hub.backend.hold_prepare(false);
    let done = hub
        .deploy(two.id, &fastapi_files(&project_two, MAIN_PY))
        .await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    let environment = hub.active_version(two.id).await.environment_id.unwrap();
    let claim = hub
        .store
        .environment_claim(environment)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.last_number, 2, "a new claim for the next build");
    assert!(claim.held_by.is_none());
}

/// Two spaces on one environment, deployed, and the tree marked as built
/// for another platform: the next deployment of the first builds a new
/// tree. The old tree's name and directory, and the two spaces.
async fn sharing_pair(
    hub: &Hub,
) -> (
    String,
    PathBuf,
    openseat_store::model::Space,
    openseat_store::model::Space,
) {
    let (project_a, project_b) = (project("a", ""), project("b", ""));
    let a = hub.space("a").await;
    let b = hub.space("b").await;
    hub.deploy(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    hub.deploy(b.id, &fastapi_files(&project_b, MAIN_PY)).await;
    let environment = hub.active_version(a.id).await.environment_id.unwrap();
    let row = hub.store.environment(environment).await.unwrap().unwrap();
    let old = hub.tree(&row).await;
    let dir = built_for_another_platform(hub, &old);
    (old, dir, a, b)
}

/// [C147(2)] The other users of a rebuilt environment follow the new tree
/// only when the deployment that built it has activated it: a rebuild
/// whose new tree does not start leaves an idle sharer on the old tree,
/// which stays held, and the sharer's next start works from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_whose_new_tree_does_not_start_leaves_an_idle_sharer_on_the_old_tree() {
    let hub = Hub::new().await;
    let (old, dir, a, b) = sharing_pair(&hub).await;
    // `b` is idle.
    for instance in hub.instances(b.id, InstanceState::Ready) {
        hub.dispatcher.stop_instance(b.id, &instance).unwrap();
    }
    hub.until("no instance of `b`", || async {
        hub.dispatcher
            .status(b.id)
            .unwrap()
            .instances
            .iter()
            .all(|i| i.state.is_terminal())
    })
    .await;
    // The new tree of `a` is built, and its instance exits at once.
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let project_a = project("a", "");
    let begun = hub.begin(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    let done = hub.finish(begun.id).await;
    assert_eq!(done.state, DeploymentState::Failed);
    let row = hub
        .store
        .environment(hub.active_version(a.id).await.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(hub.tree(&row).await, old, "the row records a new tree");
    // Give anything that was going to happen the time it needs.
    for _ in 0..40 {
        hub.breathe().await;
    }
    assert_eq!(
        hub.dispatcher
            .status(b.id)
            .unwrap()
            .environment_tree
            .as_deref(),
        Some(old.as_str()),
        "the idle sharer keeps the old tree"
    );
    for days in [2, 6] {
        let report = hub.deployer.run_once(hub.now() + days * DAY).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(dir.join(RECORD_FILE).exists(), "kept at day {days}");
    }
    hub.served_by(b.id).await;
    let ready = hub.instances(b.id, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    assert_eq!(hub.spec_of(&ready[0]).env_path, dir);
}

/// [C147(2)] A space with a deployment of its own under way is not given
/// its spec anew by another space's rebuild: that would cancel the change
/// of its deployment. The deployment ends as it would (here it fails, for
/// its instance is never ready, and is not cancelled), and the space names
/// the new tree once the clean-up gives it its spec.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_does_not_cancel_the_deployment_of_a_space_that_shares_the_environment() {
    let hub = Hub::new().await;
    let (old, _dir, a, b) = sharing_pair(&hub).await;
    let project_a = project("a", "");
    let project_b = project("b", "");
    // The instance of the rebuilding space becomes ready only as time
    // passes; the one of `b`, started meanwhile, never does.
    let started = hub.fake.specs().len();
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(3));
    let rebuild = hub.begin(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    hub.until("the candidate of the rebuild", || async {
        hub.fake.specs().len() > started
    })
    .await;
    hub.fake.push_behaviour(Behaviour::NeverReady);
    let other = hub.begin(b.id, &fastapi_files(&project_b, MAIN_PY)).await;
    hub.until("the candidate of `b`", || async {
        hub.fake.specs().len() > started + 1
    })
    .await;
    // The rebuild ends while `b` is in its start phase.
    let first = hub.finish_as_time_passes(rebuild.id).await;
    assert_eq!(first.state, DeploymentState::Succeeded);
    assert!(
        !hub.deployment(other.id).await.state.is_terminal(),
        "the deployment of `b` is still under way"
    );
    let second = hub.finish_as_time_passes(other.id).await;
    assert_ne!(
        second.state,
        DeploymentState::Cancelled,
        "not cancelled by the rebuild of another space"
    );
    let row = hub
        .store
        .environment(hub.active_version(b.id).await.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let new = hub.tree(&row).await;
    assert_ne!(new, old);
    hub.until("`b` names the new tree", || async {
        hub.deployer.run_once(hub.now()).await;
        hub.dispatcher
            .status(b.id)
            .unwrap()
            .environment_tree
            .as_deref()
            == Some(new.as_str())
    })
    .await;
}

/// A space whose spec was given anew and whose candidate was refused still
/// names a tree other than the proved one: the clean-up finds it from the
/// store and gives the spec again, also on a Hub that keeps no placement
/// entries (SQLite).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_whose_new_spec_was_refused_is_given_it_again_by_the_clean_up() {
    let hub = Hub::new().await;
    let (old, _dir, a, b) = sharing_pair(&hub).await;
    // The candidate of `a` is ready, that of `b` after it is refused.
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(0));
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let project_a = project("a", "");
    let done = hub.deploy(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    let row = hub
        .store
        .environment(hub.active_version(a.id).await.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let new = hub.tree(&row).await;
    assert_ne!(new, old);
    hub.until("`b` names the new tree after the clean-up", || async {
        hub.deployer.run_once(hub.now()).await;
        hub.dispatcher
            .status(b.id)
            .unwrap()
            .environment_tree
            .as_deref()
            == Some(new.as_str())
            && hub.instances(b.id, InstanceState::Ready).len() == 1
    })
    .await;
}

/// [C150(4)] A space is busy for a giving only by what this node drives. A
/// deployment of the space on another node does not keep this node from
/// giving the space its spec: a space below its minimum after a node was lost
/// would otherwise get no place anywhere while a deployment lasts elsewhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_of_a_space_on_another_node_does_not_keep_this_node_from_giving_its_spec() {
    let hub = Hub::new().await;
    let (old, _dir, a, b) = sharing_pair(&hub).await;
    // The candidate of `a` is ready; the giving to `b` is refused: `b`
    // names the old tree.
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(0));
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let project_a = project("a", "");
    let done = hub.deploy(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    let row = hub
        .store
        .environment(hub.active_version(a.id).await.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let new = hub.tree(&row).await;
    assert_ne!(new, old);
    for _ in 0..40 {
        hub.breathe().await;
    }
    let named = |space| hub.dispatcher.status(space).unwrap().environment_tree;
    assert_eq!(named(b.id).as_deref(), Some(old.as_str()), "`b` is stale");
    // A deployment of `b` is under way on another member.
    join_member_as(&hub.store.inner, "elsewhere", "elsewhere", false).await;
    let elsewhere = busy_on_node(&hub, &b, "elsewhere").await;
    hub.until("`b` on the new tree in spite of it", || async {
        hub.deployer.run_once(hub.now()).await;
        named(b.id).as_deref() == Some(new.as_str())
            && hub.instances(b.id, InstanceState::Ready).len() == 1
    })
    .await;
    // The row is that of the other node: this node does not end it.
    assert!(
        !hub.deployment(elsewhere.id).await.state.is_terminal(),
        "the deployment of the other node is not touched"
    );
}

/// [C150(1)] A proof never goes back. `a` deploys from a tree that is not
/// proved yet and starts slowly; `b` rebuilds meanwhile, succeeds, and its
/// tree is proved. When `a` succeeds after it, its end is written, the
/// proved tree stays the newer one, and the cluster does not go back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_ends_after_a_newer_tree_was_proved_does_not_move_the_proof_back() {
    let hub = Hub::new().await;
    let (old, _dir, a, b) = sharing_pair(&hub).await;
    let (project_a, project_b) = (project("a", ""), project("b", ""));
    let environment = hub.active_version(a.id).await.environment_id.unwrap();
    let proved = || async {
        hub.store
            .environment_claim(environment)
            .await
            .unwrap()
            .unwrap()
            .proved
    };
    // `a` rebuilds: its tree is the next one, and its instance is ready only
    // as time passes.
    let started = hub.fake.specs().len();
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(3));
    let slow = hub.begin(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    hub.until("the candidate of `a`", || async {
        hub.fake.specs().len() > started
    })
    .await;
    let row = hub.store.environment(environment).await.unwrap().unwrap();
    let second = hub.tree(&row).await;
    assert_ne!(second, old);
    assert_eq!(proved().await.as_deref(), Some(old.as_str()));
    // `b` rebuilds again and succeeds before `a` has ended.
    built_for_another_platform(&hub, &second);
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(0));
    let fast = hub.deploy(b.id, &fastapi_files(&project_b, MAIN_PY)).await;
    assert_eq!(fast.state, DeploymentState::Succeeded);
    let third = hub.tree(&row).await;
    assert_ne!(third, second);
    assert_eq!(proved().await.as_deref(), Some(third.as_str()));
    // `a` ends last.
    let slow = hub.finish_as_time_passes(slow.id).await;
    assert_eq!(slow.state, DeploymentState::Succeeded);
    assert_eq!(
        proved().await.as_deref(),
        Some(third.as_str()),
        "the older tree did not become the proved one"
    );
    for _ in 0..40 {
        hub.breathe().await;
    }
    hub.until("every space on the proved tree", || async {
        hub.deployer.run_once(hub.now()).await;
        [a.id, b.id].iter().all(|space| {
            hub.dispatcher
                .status(*space)
                .unwrap()
                .environment_tree
                .as_deref()
                == Some(third.as_str())
        })
    })
    .await;
}

/// What a late end of a deployment of `b` did after `a`'s rebuild failed:
/// the environment's current tree is the unproved one of the rebuild and the
/// proved one is the old tree.
struct LateEnd {
    old: String,
    current: String,
    proved_before: Option<String>,
    proved_after: Option<String>,
    wanted_of_a_before: i64,
    wanted_of_a_after: i64,
}

/// `version_after`: the version the unfinished row names was made after the
/// rebuild; else it is the one `b` had before it.
async fn late_end_of_b(hub: &Hub, version_after: bool) -> LateEnd {
    let (old, _dir, a, b) = failed_rebuild(hub).await;
    let environment = hub.active_version(a.id).await.environment_id.unwrap();
    let row = hub.store.environment(environment).await.unwrap().unwrap();
    let current = hub.tree(&row).await;
    assert_ne!(current, old);
    let proved = || async {
        hub.store
            .environment_claim(environment)
            .await
            .unwrap()
            .unwrap()
            .proved
    };
    let proved_before = proved().await;
    let wanted_of_a_before = hub.store.declare_place(a.id, 0, 1).await.unwrap();
    let made = if version_after {
        let mut version = hub.active_version(b.id).await;
        version.id = openseat_types::id::VersionId::new();
        version.created_at = row.updated_at + 1000;
        let version = hub.store.insert_version(&version).await.unwrap();
        let mut space = hub.reload(b.id).await;
        space.active_version_id = Some(version.id);
        hub.store.update_space(&space).await.unwrap();
        version.id
    } else {
        let version = hub.active_version(b.id).await;
        assert!(
            version.created_at <= row.updated_at,
            "made before the rebuild"
        );
        version.id
    };
    let unfinished = busy_on_node_with(hub, &b, "local", Some(made)).await;
    hub.deployer.recover().await.unwrap();
    assert_eq!(
        hub.deployment(unfinished.id).await.state,
        DeploymentState::Succeeded,
        "the end was written late"
    );
    LateEnd {
        old,
        current,
        proved_before,
        proved_after: proved().await,
        wanted_of_a_before,
        wanted_of_a_after: hub.store.wanted_of(&[a.id]).await.unwrap()[0].1,
    }
}

/// [C152] A succeeded end written late proves the environment's current
/// tree when the environment was not built again after the version was made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_end_proves_the_current_tree_when_no_rebuild_came_after_its_version() {
    let hub = Hub::new().await;
    let end = late_end_of_b(&hub, true).await;
    assert_eq!(end.proved_before.as_deref(), Some(end.old.as_str()));
    assert_eq!(end.proved_after.as_deref(), Some(end.current.as_str()));
    assert_eq!(end.wanted_of_a_after, end.wanted_of_a_before + 1);
}

/// [C152] A rebuild by another space after the version was made made a tree
/// that the deployment never ran from: its late end is written without a
/// proof, and nobody is raised.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_end_proves_nothing_when_another_space_rebuilt_after_its_version() {
    let hub = Hub::new().await;
    let end = late_end_of_b(&hub, false).await;
    assert_eq!(end.proved_before.as_deref(), Some(end.old.as_str()));
    assert_eq!(end.proved_after.as_deref(), Some(end.old.as_str()));
    assert_eq!(end.wanted_of_a_after, end.wanted_of_a_before);
}

/// Two spaces on one environment with `b` idle, and a rebuild by `a` whose
/// new tree does not start: the deployment fails. The old tree and its
/// directory, and the two spaces.
async fn failed_rebuild(
    hub: &Hub,
) -> (
    String,
    PathBuf,
    openseat_store::model::Space,
    openseat_store::model::Space,
) {
    let (old, dir, a, b) = sharing_pair(hub).await;
    for instance in hub.instances(b.id, InstanceState::Ready) {
        hub.dispatcher.stop_instance(b.id, &instance).unwrap();
    }
    hub.until("no instance of `b`", || async {
        hub.dispatcher
            .status(b.id)
            .unwrap()
            .instances
            .iter()
            .all(|i| i.state.is_terminal())
    })
    .await;
    // The rebuild comes later than the versions that exist.
    hub.clock.advance(Duration::from_secs(1));
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let project_a = project("a", "");
    let begun = hub.begin(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    let done = hub.finish(begun.id).await;
    assert_eq!(done.state, DeploymentState::Failed);
    (old, dir, a, b)
}

/// [C149(2), F3] After a rebuild that failed and a restart of the Hub, an
/// idle sharer is given the tree that is proved, not the new one that no
/// deployment has shown to work; the proved tree is not removed after the
/// day, and the sharer starts from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_failed_rebuild_and_a_restart_the_idle_sharer_keeps_the_proved_tree() {
    let hub = Hub::new().await;
    let (old, dir, a, b) = failed_rebuild(&hub).await;
    let row = hub
        .store
        .environment(hub.active_version(a.id).await.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(hub.tree(&row).await, old, "the row records a new tree");

    let next = Hub::on(hub.host.clone(), config());
    let specs = next.deployer.wanted_specs().await.unwrap();
    for space in [a.id, b.id] {
        let spec = &specs.wanted.iter().find(|(id, _)| *id == space).unwrap().1;
        assert_eq!(
            spec.environment_tree.as_deref(),
            Some(old.as_str()),
            "a space names the proved tree after the restart"
        );
    }
    next.dispatcher.adopt(specs.wanted).await.unwrap();
    for days in [2, 6] {
        let report = next.deployer.run_once(next.now() + days * DAY).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(dir.join(RECORD_FILE).exists(), "kept at day {days}");
    }
    next.served_by(b.id).await;
    let ready = next.instances(b.id, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    assert_eq!(next.spec_of(&ready[0]).env_path, dir);
}

/// [C149(4), F2] A change of a space's settings that is under way is not
/// replaced by the spec another space's proved rebuild gives it: the
/// change ends as it would, and not as "a newer change replaced this one".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_does_not_cancel_a_settings_change_of_a_sharer() {
    let hub = Hub::new().await;
    let (_old, _dir, a, b) = sharing_pair(&hub).await;
    // The candidate of the change never gets ready; the rebuild's does.
    hub.fake.push_behaviour(Behaviour::NeverReady);
    let change = hub
        .deployer
        .set_secret(b.id, hub.user, "TOKEN", "t", false)
        .await
        .unwrap();
    hub.until("the change to begin", || async {
        hub.store.change(change.id).await.unwrap().unwrap().state == ChangeState::Applying
    })
    .await;
    let project_a = project("a", "");
    let done = hub.deploy(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    for _ in 0..40 {
        hub.breathe().await;
    }
    hub.deployer.run_once(hub.now()).await;
    for _ in 0..40 {
        hub.breathe().await;
    }
    let after = hub.store.change(change.id).await.unwrap().unwrap();
    assert_ne!(
        after.error_code,
        Some(ErrorCode::DeployCancelled),
        "the change was not replaced by a giving of the spec"
    );
}

/// [C149(4), F5] A giving that waits for its candidate is not replaced by
/// the next pass of the clean-up: no second candidate is started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_giving_that_waits_is_not_replaced_by_the_next_pass() {
    let hub = Hub::new().await;
    let (_old, _dir, a, _b) = sharing_pair(&hub).await;
    // The candidate of `a` is ready; the giving to `b` never is.
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(0));
    hub.fake.push_behaviour(Behaviour::NeverReady);
    let started = hub.fake.specs().len();
    let project_a = project("a", "");
    let done = hub.deploy(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    hub.until("the candidate of the giving to `b`", || async {
        hub.fake.specs().len() > started
    })
    .await;
    let waiting = hub.fake.instance_count();
    for _ in 0..3 {
        hub.deployer.run_once(hub.now()).await;
        for _ in 0..10 {
            hub.breathe().await;
        }
    }
    assert_eq!(
        hub.fake.instance_count(),
        waiting,
        "the passes started no other candidate"
    );
}

/// [C149(5), F4] A pass whose reading of the store fails moves nothing,
/// and loses nothing: the space that names the old tree is moved by the
/// next pass, which finds it from the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outage_of_the_store_in_a_pass_moves_nothing_and_loses_nothing() {
    let hub = Hub::new().await;
    let (old, _dir, a, b) = sharing_pair(&hub).await;
    // The candidate of `a` is ready, and the giving to `b` is refused: `b`
    // names the old tree, and the tree served is the new one.
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(0));
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let project_a = project("a", "");
    let done = hub.deploy(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    assert_eq!(done.state, DeploymentState::Succeeded);
    let row = hub
        .store
        .environment(hub.active_version(a.id).await.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let new = hub.tree(&row).await;
    assert_ne!(new, old);
    for _ in 0..40 {
        hub.breathe().await;
    }
    let named = |space| hub.dispatcher.status(space).unwrap().environment_tree;
    assert_eq!(named(b.id).as_deref(), Some(old.as_str()), "`b` is stale");
    // The reading of the unfinished deployments fails in the pass.
    let before = hub.fake.instance_count();
    hub.store.arm("list_unfinished_deployments", 1);
    hub.until("a pass that met the outage", || async {
        hub.deployer.run_once(hub.now()).await;
        hub.store.fired("list_unfinished_deployments") == 1
    })
    .await;
    for _ in 0..20 {
        hub.breathe().await;
    }
    assert_eq!(hub.fake.instance_count(), before, "nothing was given");
    assert_eq!(named(b.id).as_deref(), Some(old.as_str()));
    // The next pass finds the space again.
    hub.until("`b` on the new tree", || async {
        hub.deployer.run_once(hub.now()).await;
        named(b.id).as_deref() == Some(new.as_str())
            && hub.instances(b.id, InstanceState::Ready).len() == 1
    })
    .await;
}

/// The `Placement` of the Hub over the test's store, as the Hub makes it
/// for a database of a cluster.
struct StorePort {
    store: Arc<TestStore>,
    node: openseat_types::id::NodeId,
    /// The space whose claims of a place wait while it is set.
    held: Arc<std::sync::Mutex<Option<openseat_types::id::SpaceId>>>,
}

impl openseat_types::ports::Placement for StorePort {
    fn claim<'a>(
        &'a self,
        space: openseat_types::id::SpaceId,
        version: openseat_types::id::VersionId,
        wanted: i64,
        limits: openseat_types::ports::PlaceLimits,
        reason: openseat_types::ports::ClaimReason,
        user: Option<openseat_types::id::UserId>,
    ) -> openseat_types::ports::PortFuture<
        'a,
        openseat_types::error::Result<openseat_types::ports::Claimed>,
    > {
        Box::pin(async move {
            while *self.held.lock().unwrap() == Some(space) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let claim = PlaceClaim {
                short_for_ms: 0,
                node: self.node.clone(),
                space,
                version,
                wanted,
                limits,
                reason,
                user,
            };
            Ok(self.store.claim_place(&claim).await?)
        })
    }

    fn give_back<'a>(
        &'a self,
        space: openseat_types::id::SpaceId,
        version: openseat_types::id::VersionId,
        wanted: i64,
        user: Option<openseat_types::id::UserId>,
    ) -> openseat_types::ports::PortFuture<'a, openseat_types::error::Result<()>> {
        Box::pin(async move {
            Ok(self
                .store
                .release_place(&self.node, space, version, wanted, user)
                .await?)
        })
    }

    fn shrink<'a>(
        &'a self,
        space: openseat_types::id::SpaceId,
        version: openseat_types::id::VersionId,
        wanted: i64,
        min: u32,
        user: Option<openseat_types::id::UserId>,
    ) -> openseat_types::ports::PortFuture<'a, openseat_types::error::Result<bool>> {
        Box::pin(async move {
            Ok(self
                .store
                .shrink_place(&self.node, space, version, wanted, min, user)
                .await?)
        })
    }

    fn restamp<'a>(
        &'a self,
        space: openseat_types::id::SpaceId,
        version: openseat_types::id::VersionId,
        from: i64,
        to: i64,
        max: u32,
    ) -> openseat_types::ports::PortFuture<
        'a,
        openseat_types::error::Result<openseat_types::ports::Restamped>,
    > {
        Box::pin(async move {
            Ok(self
                .store
                .restamp_place(&self.node, space, version, from, to, max)
                .await?)
        })
    }

    fn declare<'a>(
        &'a self,
        space: openseat_types::id::SpaceId,
        wanted: i64,
        min: u32,
    ) -> openseat_types::ports::PortFuture<'a, openseat_types::error::Result<()>> {
        Box::pin(async move {
            self.store.declare_place(space, wanted, min).await?;
            Ok(())
        })
    }

    fn compare<'a>(
        &'a self,
        running: &'a [openseat_types::ports::RunningPlaces],
        unseen: &'a openseat_types::ports::Unseen,
    ) -> openseat_types::ports::PortFuture<
        'a,
        openseat_types::error::Result<Vec<openseat_types::ports::Dropped>>,
    > {
        Box::pin(async move {
            Ok(self
                .store
                .set_own_entries(&self.node, running, unseen)
                .await?)
        })
    }
}

/// One look at the spaces below their minimum, as the Hub's poll makes it
/// (a copy of `placement::poll_once` of the Hub, and the stale callback in
/// its startup is copied in `placed_pair`; change them together):
/// a node that has no spec of the space, or one built from another number,
/// gets the spec again from the deployer.
async fn poll(hub: &Hub) {
    let all = hub.store.below_minimum().await.unwrap();
    let still_short: Vec<_> = all.iter().map(|below| below.space).collect();
    hub.dispatcher.minimum_met_except(&still_short);
    for below in all {
        match hub
            .dispatcher
            .below_minimum(below.space, below.wanted, below.missing)
        {
            openseat_dispatch::Noted::Waits => {}
            openseat_dispatch::Noted::NoSpec | openseat_dispatch::Noted::Stale => {
                hub.deployer.respec(below.space).await;
            }
        }
    }
}

/// A Hub on PostgreSQL with the placement of a cluster, and two spaces on
/// one environment, each with a minimum of one instance, as sharing_pair
/// makes them. `None` on SQLite, which has no placement.
async fn placed_pair() -> Option<(
    Hub,
    String,
    PathBuf,
    openseat_store::model::Space,
    openseat_store::model::Space,
    Arc<std::sync::Mutex<Option<openseat_types::id::SpaceId>>>,
)> {
    let hub = Hub::new().await;
    if hub.postgres_only("a pair of spaces with the placement of a cluster") {
        return None;
    }
    let held = Arc::new(std::sync::Mutex::new(None));
    let port = Arc::new(StorePort {
        store: Arc::clone(&hub.store),
        node: openseat_types::id::NodeId(hub.deployer.config().node_id.clone()),
        held: Arc::clone(&held),
    });
    let deployer = hub.deployer.clone();
    hub.dispatcher.place_with(
        port,
        Arc::new(move |space, _| {
            let deployer = deployer.clone();
            tokio::spawn(async move { deployer.respec(space).await });
        }),
    );
    hub.deployer.number_specs();
    let (old, dir, a, b) = sharing_pair(&hub).await;
    for space in [&a, &b] {
        let wanted = hub.store.declare_place(space.id, 0, 0).await.unwrap();
        hub.store.declare_place(space.id, wanted, 1).await.unwrap();
        hub.deployer.respec(space.id).await;
    }
    for _ in 0..20 {
        poll(&hub).await;
        hub.breathe().await;
    }
    Some((hub, old, dir, a, b, held))
}

/// [C149(3), F1] On a database of a cluster, the end of a build does not
/// raise the `wanted` number of a space that has a deployment under way
/// (C150(5)): the placement of that space's node does not find its spec
/// stale and does not give it again, so the deployment is not cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_placement_a_rebuild_does_not_cancel_the_deployment_of_another_space() {
    let Some((hub, _old, _dir, a, b, _held)) = placed_pair().await else {
        return;
    };
    let (project_a, project_b) = (project("a", ""), project("b", ""));
    let started = hub.fake.instance_count();
    // The candidate of `b` never gets ready; that of the rebuild does.
    hub.fake.push_behaviour(Behaviour::NeverReady);
    let other = hub.begin(b.id, &fastapi_files(&project_b, MAIN_PY)).await;
    hub.until("the candidate of `b`", || async {
        hub.fake.instance_count() > started
    })
    .await;
    let rebuild = hub.begin(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    hub.until("the rebuild is over", || async {
        poll(&hub).await;
        hub.deployment(rebuild.id).await.state.is_terminal()
    })
    .await;
    assert_eq!(
        hub.deployment(rebuild.id).await.state,
        DeploymentState::Succeeded
    );
    for _ in 0..40 {
        poll(&hub).await;
        hub.breathe().await;
    }
    assert!(
        !hub.deployment(other.id).await.state.is_terminal(),
        "the deployment of `b` is still under way"
    );
    let second = hub.finish_as_time_passes(other.id).await;
    assert_ne!(
        second.state,
        DeploymentState::Cancelled,
        "not cancelled by the placement of the rebuild's end"
    );
}

/// [C149(2), C149(3), F1] On a database of a cluster, a rebuild whose new
/// tree does not start does not move the other space to it: the placement
/// finds nothing stale, so the space goes on from the proved tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_placement_a_failed_rebuild_does_not_move_a_sharer_to_the_new_tree() {
    let Some((hub, old, _dir, a, b, _held)) = placed_pair().await else {
        return;
    };
    let project_a = project("a", "");
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let begun = hub.begin(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    hub.until("the rebuild is over", || async {
        poll(&hub).await;
        hub.deployment(begun.id).await.state.is_terminal()
    })
    .await;
    assert_eq!(
        hub.deployment(begun.id).await.state,
        DeploymentState::Failed
    );
    for _ in 0..60 {
        poll(&hub).await;
        hub.breathe().await;
    }
    assert_eq!(
        hub.dispatcher
            .status(b.id)
            .unwrap()
            .environment_tree
            .as_deref(),
        Some(old.as_str()),
        "the sharer keeps the proved tree"
    );
}

/// [C150(5)] The proof of a tree does not raise the minimum of a space that
/// has a deployment under way. The deployment of `b` is numbered; the proof
/// of the rebuild of `a` lands before the candidate of `b` claims its place;
/// had it raised `b`, the claim would be refused as stale, no place would be
/// given and the deployment would fail on readiness. It succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_placement_a_proof_before_the_candidate_claims_its_place_does_not_fail_the_deployment()
{
    let Some((hub, _old, _dir, a, b, held)) = placed_pair().await else {
        return;
    };
    let (project_a, project_b) = (project("a", ""), project("b", ""));
    // The claims of `b` wait: its deployment is numbered and starts its
    // candidate, which cannot have its place yet.
    *held.lock().unwrap() = Some(b.id);
    let numbered = hub.begin(b.id, &fastapi_files(&project_b, MAIN_PY)).await;
    hub.until("the deployment of `b` is numbered and starts", || async {
        hub.log_lines(numbered.id)
            .iter()
            .any(|line| line.contains("starting one instance of the new version"))
    })
    .await;
    // The rebuild of `a` ends and proves its tree meanwhile.
    let rebuild = hub.begin(a.id, &fastapi_files(&project_a, MAIN_PY)).await;
    hub.until("the rebuild is over", || async {
        poll(&hub).await;
        hub.deployment(rebuild.id).await.state.is_terminal()
    })
    .await;
    assert_eq!(
        hub.deployment(rebuild.id).await.state,
        DeploymentState::Succeeded
    );
    // Now the candidate of `b` claims its place.
    *held.lock().unwrap() = None;
    let second = hub.finish_as_time_passes(numbered.id).await;
    assert_eq!(
        second.state,
        DeploymentState::Succeeded,
        "the proof did not make the claim of the candidate stale"
    );
}

/// [C144(1)] A candidate that needs longer than the poll interval takes
/// over: the poll finds the stored number in the change under way and does
/// not ask for the change again, which would replace it. The command that
/// made the change is answered done, and no second candidate is started.
/// Runs on both databases. The space's gate and the mark of a giving in
/// flight (C149(4)) also keep the poll's giving away from a change of this
/// node; the rule of the dispatcher itself (`number_in_hand`) is tested in
/// `a_change_under_way_for_the_stored_number_is_left_alone`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_candidate_takes_over_while_the_poll_runs_and_the_change_is_not_replaced() {
    let hub = Hub::new().await;
    hub.deployer.number_specs();
    let project = project("slow", "");
    let space = hub.space("slow").await;
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    hub.deployer.respec(space.id).await;
    for _ in 0..20 {
        hub.breathe().await;
    }
    let starts = hub.starts();
    // The candidate needs many probes, so many polls pass before it is ready.
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(40));
    let change = hub
        .deployer
        .set_secret(space.id, hub.user, "TOKEN", "t", false)
        .await
        .unwrap();
    hub.until("the change to begin", || async {
        hub.store.change(change.id).await.unwrap().unwrap().state == ChangeState::Applying
    })
    .await;
    let mut polls_while_applying = 0;
    for _ in 0..4000 {
        let row = hub.store.change(change.id).await.unwrap().unwrap();
        if row.state.is_terminal() {
            break;
        }
        hub.clock.advance(Duration::from_secs(1));
        hub.breathe().await;
        hub.deployer.converge_once().await;
        polls_while_applying += 1;
    }
    assert!(
        polls_while_applying >= 3,
        "the candidate outlasted the poll: {polls_while_applying}"
    );
    let ended = hub.deployer.wait_change(change.id).await.unwrap();
    assert_eq!(
        ended.state,
        ChangeState::Succeeded,
        "{:?}",
        hub.deployer.change_error(&ended)
    );
    assert_ne!(ended.error_code, Some(ErrorCode::DeployCancelled));
    assert_eq!(
        hub.starts(),
        starts + 1,
        "one candidate, not asked for again by the poll"
    );
}

/// [C144(5), C97] A node that runs a space's version does not say that it
/// lacks the version's environment: the tree it looks for is the one the
/// environment serves, named by its claim, not the bare key. And a node
/// whose served tree is gone from the data directory does lack it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_runs_a_version_does_not_lack_its_tree() {
    let hub = Hub::new().await;
    let a = hub.space("a").await;
    hub.deploy(a.id, &fastapi_files(&project("a", ""), MAIN_PY))
        .await;
    let version = hub.active_version(a.id).await;
    let row = hub
        .store
        .environment(version.environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    // The tree is named by its claim; the fake backend leaves no
    // directory, so one is made where the node looks.
    let tree = hub.tree(&row).await;
    assert_ne!(tree, row.key, "the tree is named by a claim");
    let dir = hub.layout.environment(&tree);
    std::fs::create_dir_all(&dir).unwrap();
    hub.deployer.converge(a.id).await;
    assert!(
        hub.deployer.unavailable_versions().is_empty(),
        "{:?}",
        hub.deployer.unavailable_versions()
    );
    // The served tree removed from the directory: the version is
    // unavailable here.
    std::fs::remove_dir_all(&dir).unwrap();
    hub.deployer.converge(a.id).await;
    assert_eq!(hub.deployer.unavailable_versions(), vec![version.id]);
}

/// RS-36: a start that takes over the work of an ended member does not let
/// go of the claim of a row whose kind a newer release wrote, nor remove
/// its tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_leaves_the_tree_of_a_kind_it_does_not_know() {
    let hub = Hub::new().await;
    let store = &hub.store.inner;
    let key = "c".repeat(64);
    let row = environment_row(&hub, &key).await;
    join_member_as(store, "a1", "a", false).await;
    let a1 = NodeId("a1".into());
    assert_eq!(
        store
            .claim_environment(row.id, &a1, hub.now())
            .await
            .unwrap(),
        EnvironmentClaimed::Yes(1)
    );
    let (dir, note) = build_under_way(&hub, &format!("{key}.1"));
    openseat_store::testing_roles::write_environment_kind(store, row.id, "prebuilt_binary_future")
        .await
        .unwrap();
    assert!(store.leave_member(&a1, true).await.unwrap());
    join_member_as(store, "b1", "b", false).await;
    let one = as_member(&hub, "b1", true);
    one.deployer.recover().await.unwrap();
    assert!(dir.join("lib/half-written").exists(), "the tree stays");
    assert!(note.exists(), "the note stays");
    let kept = hub.store.environment(row.id).await.unwrap().unwrap();
    assert_eq!(kept.kind, openseat_store::model::EnvironmentKind::Unknown);
}
