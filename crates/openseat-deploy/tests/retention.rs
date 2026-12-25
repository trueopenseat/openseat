//! The clean-up, deleting a space, and what a starting Hub is told to run.

mod common;

use common::*;
use openseat_deploy::SettingsOutcome;
use openseat_dispatch::InstanceState;
use openseat_exec::EnvKind;
use openseat_exec::env::{EnvRecord, Platform, RECORD_FILE};
use openseat_store::model::{ChangeState, Session};
use openseat_store::repo::{
    AccessRepo, DeploymentRepo, EnvironmentRepo, EventRepo, RemainsRepo, SessionRepo, SpaceRepo,
};
use openseat_types::event::Event;
use openseat_types::id::SessionId;
use std::time::{Duration, SystemTime};

const DAY: i64 = 86_400_000;

fn lock(n: u32) -> String {
    format!("{UV_LOCK}\n# lockfile {n}\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn versions_bundles_and_environments_beyond_what_is_kept_are_removed() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "[retention]\nversions_kept = 2\n");
    let mut versions = Vec::new();
    for n in 1..=4 {
        let lock = lock(n);
        let main = format!("# version {n}\n");
        hub.deploy(
            space.id,
            &[
                ("openseat.toml", &project),
                ("main.py", &main),
                ("uv.lock", &lock),
            ],
        )
        .await;
        versions.push(hub.active_version(space.id).await);
    }
    // A successful deployment prunes at once: the two newest are kept.
    let kept: Vec<i64> = hub
        .store
        .list_versions(space.id)
        .await
        .unwrap()
        .iter()
        .map(|v| v.number)
        .collect();
    assert_eq!(kept, vec![4, 3]);
    assert_eq!(hub.events.kinds("version.deleted").len(), 2);

    // An upload that was never deployed.
    let stray = hub
        .upload(space.id, &fastapi_files(&project, "# never deployed\n"))
        .await;
    // The first version's environment, as a build would have left it.
    let old_env = hub
        .store
        .environment(versions[0].environment_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let old_env_dir = hub.layout.environment(&hub.tree(&old_env).await);
    std::fs::create_dir_all(old_env_dir.join("lib")).unwrap();
    std::fs::write(old_env_dir.join("lib/module.py"), "x").unwrap();
    let old_bundle = hub.layout.bundle(space.id, versions[0].bundle_id);
    assert!(old_bundle.is_dir());

    // Too early for anything: what is not used was used a moment ago.
    let report = hub.deployer.run_once(hub.now()).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        (report.versions, report.bundles, report.environments),
        (0, 0, 0)
    );
    assert!(old_bundle.is_dir() && old_env_dir.is_dir());

    // Two days later the bundles no version uses are gone.
    let report = hub.deployer.run_once(hub.now() + 2 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.bundles, 3);
    assert_eq!(report.environments, 0);
    assert!(!old_bundle.exists());
    assert!(!hub.layout.bundle(space.id, versions[1].bundle_id).exists());
    assert!(!hub.layout.bundle(space.id, stray).exists());
    assert!(hub.store.bundle(stray).await.unwrap().is_none());
    for kept in &versions[2..] {
        assert!(hub.layout.bundle(space.id, kept.bundle_id).is_dir());
    }

    // A month later the environments no version uses are gone too, and
    // those of the kept versions are not.
    let report = hub.deployer.run_once(hub.now() + 31 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.environments, 2);
    assert!(!old_env_dir.exists());
    assert!(hub.store.environment(old_env.id).await.unwrap().is_none());
    for kept in &versions[2..] {
        assert!(
            hub.store
                .environment(kept.environment_id.unwrap())
                .await
                .unwrap()
                .is_some()
        );
    }
    // Nothing more to do the second time.
    let again = hub.deployer.run_once(hub.now() + 31 * DAY).await;
    assert_eq!(
        (again.versions, again.bundles, again.environments),
        (0, 0, 0)
    );

    // The same files uploaded again are the same bundle, with its files
    // back in place, and can be deployed.
    let lock_one = lock(1);
    let files = [
        ("openseat.toml", project.as_str()),
        ("main.py", "# version 1\n"),
        ("uv.lock", lock_one.as_str()),
    ];
    let stored = hub
        .deployer
        .bundles()
        .store_archive(space.id, &archive(&files), hub.now())
        .await
        .unwrap();
    assert!(stored.existing);
    assert_eq!(stored.bundle.id, versions[0].bundle_id);
    assert!(old_bundle.join("main.py").is_file());
    hub.deploy(space.id, &files).await;
    assert_eq!(hub.active_version(space.id).await.number, 5);
    hub.assert_serving(space.id, &hub.active_version(space.id).await)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_active_version_is_never_removed() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "[retention]\nversions_kept = 3\n");
    for n in 1..=3 {
        let main = format!("# version {n}\n");
        hub.deploy(space.id, &fastapi_files(&project, &main)).await;
    }
    // Back to the oldest, then keep fewer versions than lie before it.
    let change = hub
        .deployer
        .activate_version(
            space.id,
            hub.user,
            1,
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    assert_eq!(
        hub.finish_change(&change).await.state,
        ChangeState::Succeeded
    );
    let mut settings = hub.reload(space.id).await.settings;
    settings.retention.versions_kept = Some(1);
    let outcome = hub
        .deployer
        .change_settings(space.id, hub.user, settings, None, false)
        .await
        .unwrap();
    assert!(matches!(outcome, SettingsOutcome::Applied(..)));

    let report = hub.deployer.run_once(hub.now() + 40 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.versions, 1);
    let kept: Vec<i64> = hub
        .store
        .list_versions(space.id)
        .await
        .unwrap()
        .iter()
        .map(|v| v.number)
        .collect();
    // The newest, and the active one.
    assert_eq!(kept, vec![3, 1]);
    let active = hub.active_version(space.id).await;
    assert_eq!(active.number, 1);
    // Its bundle and its environment are still there.
    assert!(hub.layout.bundle(space.id, active.bundle_id).is_dir());
    assert!(
        hub.store
            .environment(active.environment_id.unwrap())
            .await
            .unwrap()
            .is_some()
    );
    hub.assert_serving(space.id, &active).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_rows_old_events_and_old_logs_are_removed() {
    let hub = Hub::new().await;
    let now = hub.now();
    for (hash, expires_at) in [("expired", now - 1), ("valid", now + DAY)] {
        hub.store
            .insert_session(&Session {
                id: SessionId::new(),
                created_at: now - DAY,
                updated_at: now - DAY,
                revision: 1,
                user_id: hub.user,
                value_hash: hash.into(),
                expires_at,
                last_seen_at: now - DAY,
                signed_in_at: Some(now - DAY),
                not_after: None,
            })
            .await
            .unwrap();
    }
    hub.store
        .insert_events(&[
            Event::new("test.old", now - 91 * DAY),
            Event::new("test.recent", now - 89 * DAY),
        ])
        .await
        .unwrap();

    let old = SystemTime::now() - Duration::from_secs(15 * 86_400);
    let mut old_files = Vec::new();
    let mut new_files = Vec::new();
    for dir in [
        hub.layout.deployment_logs(),
        hub.layout.build_logs(),
        hub.layout.instance_logs(),
    ] {
        std::fs::create_dir_all(&dir).unwrap();
        let aged = dir.join("old.log");
        std::fs::write(&aged, "x").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&aged)
            .unwrap()
            .set_modified(old)
            .unwrap();
        old_files.push(aged);
        let fresh = dir.join("new.log");
        std::fs::write(&fresh, "x").unwrap();
        new_files.push(fresh);
    }

    let report = hub.deployer.run_once(now).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.sessions, 1);
    assert_eq!(report.events, 1);
    assert_eq!(report.log_files, 3);
    assert!(
        hub.store
            .session_by_hash("expired")
            .await
            .unwrap()
            .is_none()
    );
    assert!(hub.store.session_by_hash("valid").await.unwrap().is_some());
    let left = hub.store.list_events(None, None, 10).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].kind, "test.recent");
    assert!(old_files.iter().all(|f| !f.exists()));
    assert!(new_files.iter().all(|f| f.exists()));
}

/// [5.2a3, C5] The clean-up runs only as the holder of the lease
/// `retention`: a process that is no member, and on PostgreSQL a member
/// while another holds the lease, deletes nothing. The holder deletes, and
/// gives the lease up after its pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_holder_of_the_lease_retention_cleans_up() {
    use openseat_store::model::{Leased, NodeId};
    use openseat_store::repo::{LeaseRepo, MemberRepo};
    let hub = Hub::new().await;
    let now = hub.now();
    hub.store
        .insert_events(&[Event::new("test.old", now - 91 * DAY)])
        .await
        .unwrap();
    let kinds = async || -> Vec<String> {
        hub.store
            .list_events(None, None, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.kind)
            .collect()
    };
    // No member: no lease, nothing deleted.
    let nobody = Hub::on(
        hub.host.clone(),
        openseat_deploy::DeployConfig {
            node_id: "nobody".into(),
            ..config()
        },
    );
    let report = nobody.deployer.run_once(now).await;
    assert!(!report.lease_held, "{report:?}");
    assert_eq!(report.events, 0);
    assert_eq!(kinds().await, ["test.old"]);

    // Another member holds the lease (PostgreSQL only: on SQLite a join
    // ends every other member).
    if !matches!(
        &*hub.host.at,
        openseat_store::testing_postgres::StoreAt::Sqlite(_)
    ) {
        let store = &hub.store.inner;
        join_member_as(store, "other-1", "other", false).await;
        let Leased::Held(held) = store
            .hold_lease(
                "retention",
                &NodeId("other-1".into()),
                Duration::from_secs(60),
            )
            .await
            .unwrap()
        else {
            panic!("the other member takes the lease");
        };
        let report = hub.deployer.run_once(now).await;
        assert!(!report.lease_held, "{report:?}");
        assert_eq!(kinds().await, ["test.old"]);
        store.drop_lease(&held).await.unwrap();
        assert!(
            store
                .member(&NodeId("other-1".into()))
                .await
                .unwrap()
                .is_some()
        );
    }

    let report = hub.deployer.run_once(now).await;
    assert!(report.lease_held, "{report:?}");
    assert!(!report.stopped, "{report:?}");
    assert_eq!(report.events, 1);
    assert!(kinds().await.is_empty());
    // The lease was given up: the clean-up of the next hour can be
    // another node's.
    if !matches!(
        &*hub.host.at,
        openseat_store::testing_postgres::StoreAt::Sqlite(_)
    ) {
        let store = &hub.store.inner;
        join_member_as(store, "next-1", "next", false).await;
        assert!(matches!(
            store
                .hold_lease(
                    "retention",
                    &NodeId("next-1".into()),
                    Duration::from_secs(60)
                )
                .await
                .unwrap(),
            Leased::Held(_)
        ));
    }
}

/// [5.2a3, C118(9), C125(3)] A clean-up that loses its lease stops
/// between two parts. The clean-up is kept between its parts on the
/// database's own tables and its parts on the spaces; meanwhile the
/// lease `retention` passes to another member, and the renewal beside
/// the clean-up finds that. Let go on, the clean-up does none of the
/// parts that were left, says that it stopped, and leaves the lease to
/// its new holder. The next clean-up of a holder does them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clean_up_that_loses_its_lease_stops_between_two_parts() {
    use openseat_store::model::{Leased, NodeId};
    use openseat_store::repo::LeaseRepo;
    let hub = Hub::new().await;
    if matches!(
        &*hub.host.at,
        openseat_store::testing_postgres::StoreAt::Sqlite(_)
    ) {
        eprintln!("SKIPPED on SQLite (a lease passes only between two members)");
        return;
    }
    let store = &hub.store.inner;
    join_member_as(store, "other-1", "other", false).await;
    let other = NodeId("other-1".into());
    let now = hub.now();
    // An old event, for a part before the stop, and an old log file,
    // for the last part.
    hub.store
        .insert_events(&[Event::new("test.old", now - 91 * DAY)])
        .await
        .unwrap();
    let dir = hub.layout.deployment_logs();
    std::fs::create_dir_all(&dir).unwrap();
    let old_log = dir.join("old.log");
    std::fs::write(&old_log, "x").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&old_log)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(400 * 86_400))
        .unwrap();
    // The lease as the clean-up will hold it: a renewal by the same
    // holder keeps its number.
    let me = NodeId(config().node_id);
    let Leased::Held(held) = store
        .hold_lease("retention", &me, Duration::from_secs(30))
        .await
        .unwrap()
    else {
        panic!("this member takes the lease");
    };

    let gate = hub.deployer.hold_retention().await;
    let cleaning = {
        let deployer = hub.deployer.clone();
        tokio::spawn(async move { deployer.run_once(now).await })
    };
    hub.until("the first parts of the clean-up", || async {
        hub.store
            .list_events(None, None, 10)
            .await
            .unwrap()
            .is_empty()
    })
    .await;
    // The lease passes to the other member.
    store.drop_lease(&held).await.unwrap();
    let Leased::Held(taken) = store
        .hold_lease("retention", &other, Duration::from_secs(120))
        .await
        .unwrap()
    else {
        panic!("the other member takes the lease");
    };
    // The renewal beside the clean-up runs every ten seconds.
    tokio::time::sleep(Duration::from_secs(14)).await;
    drop(gate);
    let report = cleaning.await.unwrap();
    assert!(report.lease_held, "{report:?}");
    assert!(report.stopped, "{report:?}");
    assert_eq!(report.events, 1, "{report:?}");
    assert_eq!(report.log_files, 0, "{report:?}");
    assert!(old_log.exists(), "a part after the stop was done");
    // The lease is the other member's still.
    assert!(matches!(
        store
            .hold_lease("retention", &me, Duration::from_secs(30))
            .await
            .unwrap(),
        Leased::Other(_)
    ));

    // The next clean-up of a holder does what was left.
    store.drop_lease(&taken).await.unwrap();
    let report = hub.deployer.run_once(now).await;
    assert!(report.lease_held && !report.stopped, "{report:?}");
    assert_eq!(report.log_files, 1, "{report:?}");
    assert!(!old_log.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_space_stops_its_instances_and_removes_what_it_owned() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let other = hub.space("other").await;
    let project = project("sales", "");
    let other_project = common::project("other", "");
    let deployment = hub
        .deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    hub.deploy(other.id, &fastapi_files(&other_project, MAIN_PY))
        .await;
    let set = hub
        .deployer
        .set_secret(space.id, hub.user, "TOKEN", "t", false)
        .await
        .unwrap();
    hub.finish_change(&set).await;
    hub.until("one ready instance", || async {
        hub.instances(space.id, InstanceState::Ready).len() == 1
    })
    .await;
    let instance = hub.instances(space.id, InstanceState::Ready)[0].clone();
    let version = hub.active_version(space.id).await;
    let other_version = hub.active_version(other.id).await;
    let bundle_dir = hub.layout.bundle(space.id, version.bundle_id);
    let log = hub.deployer.logs().path(deployment.id);
    assert!(bundle_dir.is_dir() && log.is_file());
    assert!(hub.fake.spaces().contains(&space.id));

    let deleted = hub
        .deployer
        .delete_space(space.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(deleted.waiting, 0, "{deleted:?}");

    assert!(hub.stops().contains(&instance));
    assert!(hub.dispatcher.status(space.id).is_none());
    assert!(!hub.fake.spaces().contains(&space.id));
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(hub.store.version(version.id).await.unwrap().is_none());
    assert!(hub.store.deployment(deployment.id).await.unwrap().is_none());
    assert!(hub.store.list_secrets(space.id).await.unwrap().is_empty());
    assert!(!bundle_dir.exists());
    assert!(!bundle_dir.parent().unwrap().exists());
    assert!(!log.exists());
    assert_eq!(hub.events.kinds("space.deleted").len(), 1);
    // The environment was shared with the other space and stays.
    assert!(
        hub.store
            .environment(version.environment_id.unwrap())
            .await
            .unwrap()
            .is_some()
    );
    hub.assert_serving(other.id, &other_version).await;
    // Nothing waits: no row of remains is left.
    assert!(hub.store.remains_of(space.id).await.unwrap().is_empty());
    // Deleting again finds no space, as for any unknown space (C126(5)),
    // and the name is free.
    let again = hub
        .deployer
        .delete_space(space.id, Some(hub.user))
        .await
        .unwrap_err();
    assert_eq!(
        again.code,
        openseat_types::error::ErrorCode::RequestNotFound,
        "{again:?}"
    );
    let reborn = hub.space("sales").await;
    assert_ne!(reborn.id, space.id);
}

/// C126(3), C126(11): one private environment of a deleted space that
/// cannot be removed leaves one row of remains; its other environment, its
/// data and its files on the Hub are removed all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_removal_of_one_environment_leaves_the_other_things_removed_and_one_row() {
    use openseat_store::model::{Environment, EnvironmentKind, EnvironmentState};
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    hub.deploy(space.id, &fastapi_files(&project("sales", ""), MAIN_PY))
        .await;
    let bundle_dir = hub
        .layout
        .bundle(space.id, hub.active_version(space.id).await.bundle_id);
    let good = "a".repeat(64);
    // A key the backend refuses to remove, tried first.
    let bad = "0-not-a-key".to_owned();
    for key in [&good, &bad] {
        hub.store
            .insert_environment(&Environment {
                id: openseat_types::id::EnvironmentId::new(),
                created_at: hub.now(),
                updated_at: hub.now(),
                revision: 1,
                key: key.clone(),
                kind: EnvironmentKind::PythonUv,
                private_space_id: Some(space.id),
                state: EnvironmentState::Ready,
                size: None,
                last_used_at: hub.now(),
                backend: Some(DEFAULT.to_owned()),
                image_id: None,
            })
            .await
            .unwrap();
    }
    let good_dir = hub.layout.environment(&good);
    std::fs::create_dir_all(&good_dir).unwrap();
    let outputs = hub.layout.outputs(space.id);
    std::fs::create_dir_all(&outputs).unwrap();
    std::fs::write(outputs.join("report.html"), "x").unwrap();
    let held = hub.layout.held_dir(space.id);
    std::fs::create_dir_all(&held).unwrap();
    std::fs::write(held.join("archive"), "x").unwrap();
    hub.fake.write_space_file(space.id, "notes.txt", "kept");

    let deleted = hub
        .deployer
        .delete_space(space.id, Some(hub.user))
        .await
        .unwrap();
    assert_eq!(deleted.waiting, 1, "{deleted:?}");
    assert!(
        deleted
            .message
            .as_deref()
            .is_some_and(|m| m.contains("its environment `0-not-a-key` on `default`")),
        "{deleted:?}"
    );
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(!good_dir.exists());
    assert!(!outputs.exists());
    assert!(!held.exists());
    assert!(!bundle_dir.exists());
    assert_eq!(hub.fake.space_files(space.id), None);
    assert_eq!(hub.events.kinds("space.deleted").len(), 1);
    let rows = hub.store.remains_of(space.id).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0].key.as_deref(), Some("0-not-a-key"));
    assert_eq!(rows[0].tries, 1);
    let named = hub.deployer.remains_warnings().await;
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(named[0].contains("its environment `0-not-a-key` on `default`"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_space_cancels_its_deployment_in_progress() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "");
    hub.backend.hold_prepare(true);
    let begun = hub.begin(space.id, &fastapi_files(&project, MAIN_PY)).await;
    hub.until_state(begun.id, openseat_store::model::DeploymentState::Restoring)
        .await;
    hub.deployer.delete_space(space.id, None).await.unwrap();
    assert!(hub.store.space(space.id).await.unwrap().is_none());
    assert!(hub.store.deployment(begun.id).await.unwrap().is_none());
    hub.backend.hold_prepare(false);
    assert_eq!(hub.starts(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_starting_hub_is_told_what_every_deployed_space_runs() {
    let hub = Hub::new().await;
    let sales = hub.space("sales").await;
    let moved = hub.space("moved").await;
    let never = hub.space("never").await;
    let sales_project = project(
        "sales",
        "[capacity]\nmax_instances = 2\n\n[launch]\nenv = { GREETING = \"hi\" }\n",
    );
    let moved_project = project("moved", "");
    hub.deploy(sales.id, &fastapi_files(&sales_project, MAIN_PY))
        .await;
    let moved_lock = lock(9);
    hub.deploy(
        moved.id,
        &[
            ("openseat.toml", &moved_project),
            ("main.py", MAIN_PY),
            ("uv.lock", &moved_lock),
        ],
    )
    .await;
    let set = hub
        .deployer
        .set_secret(sales.id, hub.user, "TOKEN", "t0", false)
        .await
        .unwrap();
    hub.finish_change(&set).await;
    hub.until("one ready instance", || async {
        hub.instances(sales.id, InstanceState::Ready).len() == 1
    })
    .await;
    let instance = hub.instances(sales.id, InstanceState::Ready)[0].clone();
    let running_hash = hub.spec_of(&instance).metadata.spec_hash;

    // The records a build leaves in an environment: one for this host's
    // platform, one for the release the host ran before its upgrade.
    let record = |space_version: &openseat_store::model::Version, platform: Platform| {
        let hub = &hub;
        let environment_id = space_version.environment_id.unwrap();
        async move {
            let environment = hub
                .store
                .environment(environment_id)
                .await
                .unwrap()
                .unwrap();
            let tree = hub.tree(&environment).await;
            let dir = hub.layout.environment(&tree);
            std::fs::create_dir_all(&dir).unwrap();
            let record = EnvRecord {
                key: tree,
                kind: EnvKind::PythonUvLock,
                platform,
                interpreter: openseat_exec::Interpreter {
                    version: python_version(),
                    path: PYTHON.into(),
                },
                private_space_id: None,
                built_at: 0,
            };
            std::fs::write(dir.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();
        }
    };
    record(&hub.active_version(sales.id).await, platform()).await;
    let mut before_upgrade = platform();
    before_upgrade.os_version = "0".into();
    record(&hub.active_version(moved.id).await, before_upgrade).await;

    let next = Hub::on(hub.host.clone(), config());
    assert_eq!(next.deployer.recover().await.unwrap().deployments, vec![]);
    let specs = next.deployer.wanted_specs().await.unwrap();
    assert!(specs.failed.is_empty(), "{:?}", specs.failed);
    // The space built for another platform is reported and not run; the
    // space that was never deployed is not mentioned.
    assert_eq!(specs.platform_changed, vec![moved.id]);
    assert!(next.deployer.platform_changed(moved.id).await.unwrap());
    assert!(!next.deployer.platform_changed(sales.id).await.unwrap());
    assert!(!next.deployer.platform_changed(never.id).await.unwrap());
    assert_eq!(specs.wanted.len(), 1);
    let (space_id, spec) = &specs.wanted[0];
    assert_eq!(*space_id, sales.id);
    // The same spec as the instance that is running: it is adopted, not
    // replaced.
    assert_eq!(spec.spec_hash, running_hash);
    assert_eq!(spec.version, 1);
    assert_eq!(spec.settings.max_instances, 2);
    let made = spec
        .template
        .instance_spec(&openseat_types::id::InstanceId::new())
        .unwrap();
    assert_eq!(made.env["GREETING"], "hi");
    assert_eq!(made.env["TOKEN"], "t0");

    let adopted = next.dispatcher.adopt(specs.wanted).await.unwrap();
    assert_eq!(adopted.ready, vec![instance]);
    // The instance of the space whose platform changed is not kept.
    assert_eq!(adopted.stopped.len(), 1);
    next.assert_serving(sales.id, &next.active_version(sales.id).await)
        .await;

    // Deploying the space again brings it back.
    next.deploy(
        moved.id,
        &[
            ("openseat.toml", &moved_project),
            ("main.py", "# again\n"),
            ("uv.lock", UV_LOCK),
        ],
    )
    .await;
    assert!(!next.deployer.platform_changed(moved.id).await.unwrap());
    assert_eq!(next.deployer.wanted_specs().await.unwrap().wanted.len(), 2);
}

/// C129(3): a key whose removal fails (here: its note of a build is not
/// understood) stays, marked, and is named among the held environments;
/// the clean-up goes on with the other keys and reports no error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_that_cannot_be_removed_does_not_stop_the_pruning_of_the_others() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "[retention]\nversions_kept = 1\n");
    let mut versions = Vec::new();
    for n in 1..=3 {
        let lock = lock(n);
        hub.deploy(
            space.id,
            &[
                ("openseat.toml", &project),
                ("main.py", "# main\n"),
                ("uv.lock", &lock),
            ],
        )
        .await;
        versions.push(hub.active_version(space.id).await);
    }
    let env_of = |n: usize| versions[n].environment_id.unwrap();
    let (first, second) = (
        hub.store.environment(env_of(0)).await.unwrap().unwrap(),
        hub.store.environment(env_of(1)).await.unwrap().unwrap(),
    );
    // The oldest, pruned first: a tree no build finished, under a note
    // that is not understood.
    let first_tree = hub.tree(&first).await;
    let first_dir = hub.layout.environment(&first_tree);
    std::fs::create_dir_all(first_dir.join("lib")).unwrap();
    let note = first_dir.with_file_name(format!(".building-{first_tree}"));
    std::fs::write(&note, "not an id of this Hub").unwrap();
    let second_dir = hub.layout.environment(&hub.tree(&second).await);
    std::fs::create_dir_all(second_dir.join("lib")).unwrap();

    let report = hub.deployer.run_once(hub.now() + 31 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.environments, 1, "the other key is pruned");
    assert!(!second_dir.exists());
    assert!(hub.store.environment(second.id).await.unwrap().is_none());
    // The first stays, as it was, and is held with its own code.
    assert!(first_dir.join("lib").is_dir() && note.exists());
    assert!(hub.store.environment(first.id).await.unwrap().is_some());
    let held = hub.backends.held_environments();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].0, first_tree);
    assert_eq!(
        held[0].1.error.code,
        openseat_types::error::ErrorCode::RestoreBuildNoteUnknown
    );
}

/// C129(2): a deployment that takes up a key the clean-up removed
/// meanwhile, between the deployment's first read of the row and its
/// build, stores the row again and goes on: the key is built anew (here
/// the fake stands for the build), and the row is not lost under the
/// version that uses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_that_finds_its_key_removed_stores_it_again() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let project = project("sales", "[retention]\nversions_kept = 1\n");
    let (one, two) = (lock(1), lock(2));
    let files_one = [
        ("openseat.toml", project.as_str()),
        ("main.py", "# main\n"),
        ("uv.lock", one.as_str()),
    ];
    let files_two = [
        ("openseat.toml", project.as_str()),
        ("main.py", "# main\n"),
        ("uv.lock", two.as_str()),
    ];
    hub.deploy(space.id, &files_one).await;
    let used = hub.active_version(space.id).await.environment_id.unwrap();
    let row = hub.store.environment(used).await.unwrap().unwrap();
    let key = row.key.clone();
    let tree = hub.tree(&row).await;
    hub.deploy(space.id, &files_two).await;
    let dir = hub.layout.environment(&tree);
    std::fs::create_dir_all(dir.join("lib")).unwrap();

    // The deployment of the first lockfile again has read the row and
    // waits in its build; the clean-up removes the key meanwhile.
    hub.backend.hold_prepare(true);
    let again = hub.begin(space.id, &files_one).await;
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() >= 3
    })
    .await;
    let report = hub.deployer.run_once(hub.now() + 31 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.environments, 1);
    assert!(!dir.exists());
    assert!(hub.store.environment(used).await.unwrap().is_none());

    hub.backend.hold_prepare(false);
    let ended = hub.finish(again.id).await;
    assert_eq!(
        ended.state,
        openseat_store::model::DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&ended)
    );
    let row = hub
        .store
        .environment(used)
        .await
        .unwrap()
        .expect("stored again");
    assert_eq!(row.key, key);
    assert_eq!(row.state, openseat_store::model::EnvironmentState::Ready);
    assert_eq!(
        hub.active_version(space.id).await.environment_id,
        Some(used)
    );
}

/// RS-36: an environment of a kind a newer release wrote is kept by the
/// clean-up, however old it is, with its directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_of_a_kind_this_release_does_not_know_is_never_removed() {
    use openseat_store::model::{Environment, EnvironmentKind, EnvironmentState};
    let hub = Hub::new().await;
    let make = |key: &str| Environment {
        id: openseat_types::id::EnvironmentId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        key: key.to_owned(),
        kind: EnvironmentKind::PythonUv,
        private_space_id: None,
        state: EnvironmentState::Ready,
        size: None,
        last_used_at: hub.now(),
        backend: Some(DEFAULT.to_owned()),
        image_id: None,
    };
    let (known, future) = (make(&"a".repeat(64)), make(&"b".repeat(64)));
    for row in [&known, &future] {
        hub.store.insert_environment(row).await.unwrap();
        std::fs::create_dir_all(hub.layout.environment(&row.key)).unwrap();
    }
    openseat_store::testing_roles::write_environment_kind(
        &hub.store.inner,
        future.id,
        "prebuilt_binary_future",
    )
    .await
    .unwrap();
    let report = hub.deployer.run_once(hub.now() + 60 * DAY).await;
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.environments, 1);
    assert!(hub.store.environment(known.id).await.unwrap().is_none());
    let kept = hub.store.environment(future.id).await.unwrap().unwrap();
    assert_eq!(kept.kind, EnvironmentKind::Unknown);
    assert!(hub.layout.environment(&future.key).is_dir());
}
