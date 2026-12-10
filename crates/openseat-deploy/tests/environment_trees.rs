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
    ClaimReason, DeploymentState, Environment, EnvironmentClaimed, EnvironmentKind,
    EnvironmentState, NodeId, PlaceClaim, PlaceLimits,
};
use openseat_store::repo::{DeploymentRepo, EnvironmentRepo, LeaseRepo, MemberRepo, PlacementRepo};
use openseat_store::testing_postgres::StoreAt;
use openseat_types::id::{BuildId, EnvironmentId};
use std::path::PathBuf;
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
/// database holds. On a Hub that keeps no placement entries (SQLite, and
/// a Hub without a placement), a space that runs from the old tree (it was
/// given its spec before the rebuild) holds it: the retention pass keeps
/// the tree past the day while its instance runs, and removes it after
/// the space was given its spec anew and the instance has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_tree_stays_while_an_instance_of_a_space_that_was_not_deployed_again_runs() {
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

    // Two days on: the old tree is past its day, and `b` runs from it.
    for days in [2, 5] {
        let report = hub.deployer.run_once(hub.now() + days * DAY).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(old.join(RECORD_FILE).exists(), "kept at day {days}");
    }
    // The space is given its spec anew: its instance goes on the new tree
    // and the one on the old tree ends. The pass after removes the old
    // tree, and not the one the row records.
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
/// 0), holds the tree its spec names. Its next start works from that tree;
/// once the space is given its spec anew, the old tree goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_space_holds_the_tree_its_spec_names_and_its_next_start_works() {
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
    // still names it.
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
        node: alpha.clone(),
        space: b.id,
        version: version.id,
        wanted,
        limits: PlaceLimits { max: 4, min: 1 },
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

/// A space whose spec was given anew and whose candidate was refused is
/// owed the spec: the clean-up gives it again, also on a Hub that keeps
/// no placement entries (SQLite).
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
