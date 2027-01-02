//! Rows of remains (stage 4, C126 as amended by C131): what a deletion
//! makes from the rows it deletes, what a deletion that fails in its store
//! step has changed, an answer of the store that was lost, the order in
//! which the housekeeping looks at rows, and what an owner is told.

mod common;

use common::*;
use openseat_exec::fake::RunBehaviour;
use openseat_store::model::{DeploymentState, Remain, RemainKind, Run, Space};
use openseat_store::repo::{BackendRepo, RemainsRepo, RunRepo, SpaceRepo};
use openseat_types::api::runs::RunState;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{RunId, SpaceId};
use openseat_types::ports::{OutputLocator, StaticContent};
use std::time::Duration;

fn job_project(name: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-python\"\n")
}

/// A deployed `script-python` space: its environment is built from
/// `uv.lock`, so that a deployment of it can be held while it builds.
async fn script(hub: &Hub, name: &str) -> Space {
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(
            &name.parse().unwrap(),
            "script-python",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    let project = job_project(name);
    hub.deploy(space.id, &script_files(&project, "print('one')\n"))
        .await;
    hub.reload(space.id).await
}

fn script_files<'a>(project: &'a str, main: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("openseat.toml", project),
        ("main.py", main),
        ("uv.lock", UV_LOCK),
    ]
}

async fn run_of(hub: &Hub, id: RunId) -> Run {
    hub.store.run(id).await.unwrap().unwrap()
}

async fn until_running(hub: &Hub, id: RunId) {
    for _ in 0..4000 {
        let run = run_of(hub, id).await;
        if run.state == RunState::Running && hub.fake.running_runs().contains(&id) {
            return;
        }
        assert!(!run.state.is_terminal(), "{run:?}");
        hub.breathe().await;
    }
    panic!("run {id} did not start");
}

fn served(hub: &Hub, space: SpaceId) -> StaticContent {
    hub.deployer.outputs().current(space, "")
}

/// A space with a run going and a deployment held while it builds.
struct Busy {
    hub: Hub,
    space: Space,
    run: RunId,
    deployment: openseat_types::id::DeploymentId,
}

async fn busy() -> Busy {
    let hub = Hub::new().await;
    let space = script(&hub, "report").await;
    // A run that goes on.
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    until_running(&hub, run.id).await;
    // A deployment that builds.
    hub.backend.hold_prepare(true);
    let project = job_project("report");
    let builds = hub.backend.prepares_begun();
    let begun = hub
        .begin(space.id, &script_files(&project, "print('two')\n"))
        .await;
    hub.until_state(begun.id, DeploymentState::Restoring).await;
    // The state comes before the deployment's last reads of the store, which
    // a test that takes a table away would make fail.
    hub.until("the build is held", || async {
        hub.backend.prepares_begun() > builds
    })
    .await;
    Busy {
        hub,
        space,
        run: run.id,
        deployment: begun.id,
    }
}

/// Deletes the space of a [`busy`] Hub. The deletion waits for the
/// deployment it cancels, which the fake's held build does not see until it
/// is let go: it is let go once the deletion has asked for the cancel.
/// Time passes only while the space is still stored
/// ([`Hub::deletion_over`]).
async fn delete_busy(
    hub: &Hub,
    space: SpaceId,
) -> openseat_types::error::Result<openseat_deploy::Deleted> {
    let deleting = {
        let deployer = hub.deployer.clone();
        let user = hub.user;
        tokio::spawn(async move { deployer.delete_space(space, Some(user)).await })
    };
    for _ in 0..50 {
        hub.breathe().await;
    }
    hub.backend.hold_prepare(false);
    hub.deletion_over(space, &deleting).await;
    deleting.await.unwrap()
}

/// C131(10), D15: a store error at each read a deletion makes before it
/// ends anything refuses it, and the space is whole: its run goes on, its
/// deployment still builds, what it serves is unchanged, and no row of remains
/// is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_error_at_each_read_leaves_the_space_with_its_run_and_its_deployment() {
    let Busy {
        hub,
        space,
        run,
        deployment,
    } = busy().await;
    let before = served(&hub, space.id);
    // The reads before the last refusal: the move of the space, its
    // private environments, its earlier rows of remains, and its runs.
    for table in ["rebuilds", "environments", "remains", "runs"] {
        hub.on_the_database(&format!("ALTER TABLE {table} RENAME TO {table}_away"))
            .await;
        let refused = hub.deployer.delete_space(space.id, Some(hub.user)).await;
        hub.on_the_database(&format!("ALTER TABLE {table}_away RENAME TO {table}"))
            .await;
        assert!(refused.is_err(), "{table}: {refused:?}");
        assert!(
            hub.store.space(space.id).await.unwrap().is_some(),
            "{table}"
        );
        assert_eq!(run_of(&hub, run).await.state, RunState::Running, "{table}");
        assert!(hub.fake.running_runs().contains(&run), "{table}");
        assert_eq!(
            hub.deployment(deployment).await.state,
            DeploymentState::Restoring,
            "{table}"
        );
        assert_eq!(served(&hub, space.id), before, "{table}");
        assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
        assert!(hub.events.kinds("space.deleted").is_empty(), "{table}");
    }
    let deleted = delete_busy(&hub, space.id).await.unwrap();
    assert_eq!(deleted.waiting, 0, "{deleted:?}");
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(hub.fake.running_runs().is_empty());
}

/// C131(6): a deletion whose store step fails has already ended the
/// space's run and cancelled its deployment, which it could not delete
/// beneath. The answer says exactly that; everything else of the space is
/// as it was, and a second deletion deletes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_whose_store_step_fails_says_what_it_ended() {
    let Busy {
        hub,
        space,
        run,
        deployment,
    } = busy().await;
    let before = served(&hub, space.id);
    // A table only the store step writes.
    hub.on_the_database("ALTER TABLE mail_counts RENAME TO mail_counts_away")
        .await;
    let failed = delete_busy(&hub, space.id).await.unwrap_err();
    hub.on_the_database("ALTER TABLE mail_counts_away RENAME TO mail_counts")
        .await;
    assert!(
        failed.message.contains("was not deleted")
            && failed.message.contains("ended 1 run(s)")
            && failed.message.contains("cancelled 1 deployment(s)")
            && failed.message.contains("these stay ended"),
        "{failed:?}"
    );
    assert!(hub.store.space(space.id).await.unwrap().is_some());
    assert!(run_of(&hub, run).await.state.is_terminal());
    assert!(hub.deployment(deployment).await.state.is_terminal());
    assert_eq!(served(&hub, space.id), before);
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    assert!(hub.events.kinds("space.deleted").is_empty());
    hub.deployer
        .delete_space(space.id, Some(hub.user))
        .await
        .unwrap();
    assert!(hub.store.space(space.id).await.unwrap().is_none());
}

/// C131(1): a private environment stored after the deletion looked at the
/// space's environments, while it waited for the space's run to end, has
/// its row of remains: the store makes it from the row it deletes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_stored_while_a_deletion_waits_has_its_row() {
    use openseat_store::model::{Environment, EnvironmentKind, EnvironmentState};
    use openseat_store::repo::EnvironmentRepo;
    let hub = Hub::new().await;
    let space = script(&hub, "report").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    until_running(&hub, run.id).await;
    // Its stop fails: the deletion waits for its end.
    hub.fake.fail_stops_of(run.id);
    let deleting = {
        let deployer = hub.deployer.clone();
        let (id, user) = (space.id, hub.user);
        tokio::spawn(async move { deployer.delete_space(id, Some(user)).await })
    };
    hub.until("the deletion to stop the run", || async {
        hub.fake
            .calls()
            .iter()
            .any(|c| matches!(c, openseat_exec::fake::Call::StopRun { run: r } if *r == run.id))
    })
    .await;
    for _ in 0..20 {
        hub.breathe().await;
    }
    assert!(!deleting.is_finished());
    // A key the backend refuses to remove: the row stays, and shows.
    hub.store
        .insert_environment(&Environment {
            id: openseat_types::id::EnvironmentId::new(),
            created_at: hub.now(),
            updated_at: hub.now(),
            revision: 1,
            key: "0-not-a-key".to_owned(),
            kind: EnvironmentKind::PythonUv,
            private_space_id: Some(space.id),
            state: EnvironmentState::Building,
            size: None,
            last_used_at: hub.now(),
            backend: Some(DEFAULT.to_owned()),
            image_id: None,
        })
        .await
        .unwrap();
    hub.fake.allow_stops_of(run.id);
    hub.fake
        .end_run(run.id, openseat_types::spec::RunEnd::Failed, None);
    hub.deletion_over(space.id, &deleting).await;
    let deleted = deleting.await.unwrap().unwrap();
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert_eq!(deleted.waiting, 1, "{deleted:?}");
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(
        (
            rows[0].kind,
            rows[0].key.as_deref(),
            rows[0].backend.as_deref()
        ),
        (RemainKind::Environment, Some("0-not-a-key"), Some(DEFAULT))
    );
}

/// C131(4), C131(8): every look at a row is noted, also when the row only
/// waits, and the rows looked at longest ago come first. More rows that
/// wait than a pass takes (rows of backends that are not configured, kept
/// and named) do not keep another row from being tried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_that_wait_do_not_keep_the_others_from_being_tried() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let per_pass = usize::try_from(openseat_deploy::remains::PER_PASS).unwrap();
    for n in 0..per_pass + 5 {
        let row = Remain::new(
            space.id,
            "sales",
            Some(&format!("gone-{n:02}")),
            RemainKind::Data,
            None,
            hub.now() + i64::try_from(n).unwrap(),
        );
        assert!(hub.store.insert_remain(&row).await.unwrap());
    }
    // The files of a deleted space: removable, and the youngest row.
    let deleted = SpaceId::new();
    let files = Remain::new(
        deleted,
        "gone",
        None,
        RemainKind::Files,
        None,
        hub.now() + 1000,
    );
    assert!(hub.store.insert_remain(&files).await.unwrap());

    let first = hub.deployer.remains_pass().await.unwrap();
    assert_eq!(first.removed, 0, "{first:?}");
    assert_eq!(first.waiting.len(), per_pass);
    assert!(first.waiting[0].1.contains("not configured"), "{first:?}");
    let second = hub.deployer.remains_pass().await.unwrap();
    assert_eq!(second.removed, 1, "{second:?}");
    assert!(hub.store.remains_of(deleted).await.unwrap().is_empty());
    // The rows of backends that are not configured are kept, each looked
    // at at least once, and named. The second pass took the rows the
    // first did not look at before those it had looked at.
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows.len(), per_pass + 5);
    assert!(rows.iter().all(|r| r.tries >= 1), "{rows:#?}");
    let twice = rows.iter().filter(|r| r.tries == 2).count();
    assert_eq!(twice, per_pass - 5 - 1, "{rows:#?}");
    let named = hub.deployer.remains_warnings().await;
    assert_eq!(named.len(), per_pass + 5, "{named:?}");
    assert!(named.iter().all(|line| line.contains("not configured")));
}

/// C131(5): after a store step whose answer was lost, the deletion reads
/// again whether the space is there. It is gone: the deletion goes on as
/// for a step that went through, removes what its rows name, and answers
/// success.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_answer_of_the_store_step_is_read_again() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    hub.deploy(space.id, &fastapi_files(&project("sales", ""), MAIN_PY))
        .await;
    hub.fake.write_space_file(space.id, "notes.txt", "kept");
    hub.deployer.lose_the_next_deletion_answer();
    let deleted = hub
        .deployer
        .delete_space(space.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(deleted.waiting, 0, "{deleted:?}");
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(hub.dispatcher.status(space.id).is_none());
    assert_eq!(hub.fake.space_files(space.id), None);
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    assert_eq!(hub.events.kinds("space.deleted").len(), 1);
}

/// C131(7): what waits is said to a holder of `server.status.read` with
/// why, and to any other owner without the Hub's paths and without a
/// command that needs that permission. The deletion tries its removals for ten
/// seconds in all: a backend that stays busy does not keep the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_answers_within_ten_seconds_and_tells_an_owner_no_paths() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    hub.deploy(space.id, &fastapi_files(&project("sales", ""), MAIN_PY))
        .await;
    hub.fake.busy_times("remove_space", space.id, 100_000);

    let removals = |hub: &Hub| {
        hub.fake
            .calls()
            .iter()
            .filter(|c| matches!(c, openseat_exec::fake::Call::RemoveSpace { space: s } if *s == space.id))
            .count()
    };
    let deleting = {
        let deployer = hub.deployer.clone();
        let (id, user) = (space.id, hub.user);
        tokio::spawn(async move { deployer.delete_space(id, Some(user)).await })
    };
    // The clock moves only while the removal, the step measured, is under
    // way: from the first `remove_space` until its ten seconds and one
    // step more have passed. The store's work before and after it takes
    // real time, which must not count as the clock's (C58(5)).
    let mut began = None;
    for _ in 0..40_000 {
        if deleting.is_finished() {
            break;
        }
        if began.is_none() && removals(&hub) > 0 {
            began = Some(hub.now());
        }
        if let Some(began) = began
            && hub.now() - began <= 10_500
        {
            hub.clock.advance(Duration::from_millis(500));
        }
        hub.breathe().await;
    }
    let deleted = deleting.await.unwrap().unwrap();
    let began = began.expect("the space's data was removed");
    assert!(hub.now() - began <= 11_000, "{} ms", hub.now() - began);
    assert!(removals(&hub) > 1, "the removal was tried again");
    assert_eq!(deleted.waiting, 1, "{deleted:?}");
    let message = deleted.message.unwrap();
    assert!(message.contains("openseat admin status"), "{message}");
    assert!(message.contains("still stopping"), "{message}");
    let owner = deleted.owner_message.unwrap();
    assert!(
        owner.contains("its data on the backend `default`"),
        "{owner}"
    );
    assert!(!owner.contains("admin status"), "{owner}");
    assert!(!owner.contains('/'), "{owner}");
    assert!(!owner.contains("still stopping"), "{owner}");
}

/// C132(1), (6): the store releases the id in the step that deletes the
/// last row of the deleted space's data. A deletion of the row that fails
/// (here the store cannot reach the table of ids) keeps the row, with the
/// try noted, and releases nothing; the next pass deletes the row and
/// releases the id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_data_row_deleted_releases_the_id_and_a_failed_deletion_releases_nothing() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    hub.store
        .record_space_backend(space.id, DEFAULT)
        .await
        .unwrap();
    assert_eq!(
        hub.store
            .allocate_container_uid(space.id, 10_000, 10_000)
            .await
            .unwrap(),
        Some(10_000)
    );
    hub.fake.set_remove_space_error(Some(Error::new(
        ErrorCode::InstanceLost,
        "the helper does not answer",
    )));
    let deleted = hub.deployer.delete_space(space.id, None).await.unwrap();
    assert_eq!(deleted.waiting, 1, "{deleted:?}");
    // C160(1): a removal that no move asked for answers as it is.
    assert_eq!(hub.fake.move_refusals(), vec![]);
    hub.fake.set_remove_space_error(None);

    hub.on_the_database("ALTER TABLE container_uids RENAME TO container_uids_away")
        .await;
    let pass = hub.deployer.remains_pass().await.unwrap();
    hub.on_the_database("ALTER TABLE container_uids_away RENAME TO container_uids")
        .await;
    assert_eq!(pass.removed, 0, "{pass:?}");
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0].tries, 2, "{rows:#?}");
    assert!(rows[0].last_error.is_some(), "{rows:#?}");
    let held = hub.store.container_uids().await.unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(held[0].releasing);

    let pass = hub.deployer.remains_pass().await.unwrap();
    assert_eq!(pass.removed, 1, "{pass:?}");
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    assert_eq!(hub.store.container_uids().await.unwrap(), Vec::new());
}

/// C132(1): a deleted space that holds an id and has no data recorded on
/// any backend gets a row of its data all the same, which names no
/// backend; its end releases the id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_space_without_data_has_a_row_that_releases_its_id() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    assert_eq!(
        hub.store
            .allocate_container_uid(space.id, 10_000, 10_000)
            .await
            .unwrap(),
        Some(10_000)
    );
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.backend, None);
    // The row is written with the deletion (the store's conformance test
    // reads it) and ended by the deletion's own removals.
    let deleted = hub.deployer.delete_space(space.id, None).await.unwrap();
    assert_eq!(deleted.waiting, 0, "{deleted:?}");
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    assert_eq!(hub.store.container_uids().await.unwrap(), Vec::new());
}

/// C132(2), (6): the row of a deleted space's data on a backend that is
/// no longer configured is kept, over restarts and passes, and so is the
/// space's id: renaming or leaving out an entry never frees an id. Once
/// the backend is configured again, the data goes and the id with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_data_row_on_a_backend_not_configured_keeps_the_id_over_restarts_and_passes() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    let space = hub.space("sales").await;
    hub.store.record_space_backend(space.id, "b").await.unwrap();
    assert_eq!(
        hub.store
            .allocate_container_uid(space.id, 10_000, 10_000)
            .await
            .unwrap(),
        Some(10_000)
    );
    b.fake.set_remove_space_error(Some(Error::new(
        ErrorCode::InstanceLost,
        "the helper of `b` does not answer",
    )));
    let deleted = hub.deployer.delete_space(space.id, None).await.unwrap();
    assert_eq!(deleted.waiting, 1, "{deleted:?}");
    b.fake.set_remove_space_error(None);
    let host = hub.host.clone();
    drop(hub);

    // `b` left out of the configuration: restarted twice, with passes.
    for _ in 0..2 {
        let hub = Hub::on(host.clone(), config());
        for _ in 0..3 {
            hub.deployer.remains_pass().await.unwrap();
            hub.deployer.run_once(hub.now()).await;
        }
        let rows = hub.store.remains_of(space.id).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:#?}");
        assert_eq!(rows[0].backend.as_deref(), Some("b"));
        assert!(
            rows[0]
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("not configured")),
            "{rows:#?}"
        );
        let held = hub.store.container_uids().await.unwrap();
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!((held[0].uid, held[0].releasing), (10_000, true));
        let other = hub.space("orders").await;
        assert_eq!(
            hub.store
                .allocate_container_uid(other.id, 10_000, 10_000)
                .await
                .unwrap(),
            None
        );
        let at = hub.reload(other.id).await.revision;
        hub.store.delete_space_cascade(other.id, at).await.unwrap();
    }

    // `b` configured again: the data goes, and the id with its row.
    let hub = Hub::on_a_and_b(host, config(), &b);
    hub.deployer.remains_pass().await.unwrap();
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    assert_eq!(hub.store.container_uids().await.unwrap(), Vec::new());
}

/// The error a removal of a test's own making answers.
#[allow(dead_code)]
fn silent() -> Error {
    Error::new(ErrorCode::InstanceLost, "the helper does not answer")
}

/// RS-36: a run of a version whose environment is of a kind a newer
/// release wrote does not start, and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_of_an_environment_of_an_unknown_kind_is_refused() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly").await;
    let version = hub.active_version(space.id).await;
    openseat_store::testing_roles::write_environment_kind(
        &hub.store.inner,
        version.environment_id.unwrap(),
        "prebuilt_binary_future",
    )
    .await
    .unwrap();
    let run = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    let run = hub.run_ended(run.id).await;
    assert!(
        run.state.is_terminal() && run.state != RunState::Succeeded,
        "{run:?}"
    );
    assert!(
        run.message
            .as_deref()
            .unwrap_or("")
            .contains("newer release"),
        "{run:?}"
    );
    assert!(hub.fake.run_specs().is_empty());
}
