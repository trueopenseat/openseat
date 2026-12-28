//! Volumes of galaxies (GX3): what a space with volumes is given, and how
//! volumes are made, deleted, restored, measured and removed. Above all:
//! a tree is removed only when the hold is over and nothing uses it.

mod common;

use common::*;
use openseat_deploy::volumes::LEASE;
use openseat_deploy::{DeployConfig, NewMount, NewVolume, VolumeChange};
use openseat_dispatch::InstanceState;
use openseat_exec::backend::{VolumeSupport, VolumeUse};
use openseat_exec::fake::{Behaviour, Call, RunBehaviour};
use openseat_store::conformance;
use openseat_store::model::{
    ChangeState, Leased, MoveTo, NodeId, PlaceClaim, Principal, Run, Space, Volume,
};
use openseat_store::repo::{BackendRepo, GalaxyRepo, LeaseRepo, PlacementRepo, VolumeRepo};
use openseat_store::testing_postgres::StoreAt;
use openseat_types::api::galaxies::{QuotaMethod, VolumeState};
use openseat_types::api::rebuilds::{RebuildRequest, RebuildState};
use openseat_types::api::runs::RunState;
use openseat_types::config::BackendKind;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{GalaxyId, InstanceId, SpaceId, UserId, VolumeId};
use openseat_types::ports::{ClaimReason, Claimed, PlaceLimits};
use openseat_types::spec::RunEnd;
use std::time::Duration;

const MIB: u64 = 1 << 20;
const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(86_400);

fn measuring() -> DeployConfig {
    let mut config = config();
    config.volumes.measured_quotas = true;
    config
}

/// A Hub whose backend keeps volumes of the kind `process`, the owner of
/// the galaxy `analytics`, and that galaxy.
async fn hub_with(config: DeployConfig) -> (Hub, UserId, GalaxyId) {
    let hub = Hub::with(config).await;
    let kinds = [(DEFAULT.to_owned(), "process".to_owned())];
    hub.store.sync_backends(&kinds, hub.now()).await.unwrap();
    let gown = hub.user("gown").await;
    let galaxy = galaxy_of(&hub, "analytics", gown).await;
    (hub, gown, galaxy)
}

/// The galaxy `name` with room for volumes.
async fn galaxy_of(hub: &Hub, name: &str, owner: UserId) -> GalaxyId {
    let mut made = conformance::galaxy(name);
    made.bounds.max_volumes = 20;
    made.bounds.volume_quota = 1 << 62;
    let first = conformance::galaxy_member(&made, Principal::User(owner), "owner");
    hub.store.insert_galaxy(&made, &first, 100).await.unwrap();
    made.id
}

fn new_volume(galaxy: GalaxyId, name: &str) -> NewVolume {
    NewVolume {
        galaxy,
        name: name.parse().unwrap(),
        kind: BackendKind::Process,
        backend: None,
        quota: 10 * MIB,
        shared_writers: false,
    }
}

async fn volume(hub: &Hub, galaxy: GalaxyId, name: &str) -> Volume {
    hub.deployer
        .create_volume(new_volume(galaxy, name), hub.user)
        .await
        .unwrap()
}

async fn row(hub: &Hub, id: VolumeId) -> Option<Volume> {
    hub.store.volume(id).await.unwrap()
}

/// A deployed service of the galaxy with one instance.
async fn service(hub: &Hub, galaxy: GalaxyId, name: &str) -> Space {
    let space = hub.space(name).await;
    hub.deploy(space.id, &fastapi_files(&project(name, ""), MAIN_PY))
        .await;
    hub.give(space.id, galaxy).await;
    hub.reload(space.id).await
}

/// A deployed job of the galaxy, whose runs go on until they are ended.
async fn job(hub: &Hub, galaxy: GalaxyId, name: &str) -> Space {
    let space = hub
        .deployer
        .ensure_space(&name.parse().unwrap(), "script-bash", None, None, hub.user)
        .await
        .unwrap()
        .0;
    let project =
        format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n");
    hub.deploy(
        space.id,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await;
    hub.give(space.id, galaxy).await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    hub.reload(space.id).await
}

async fn going_run(hub: &Hub, space: SpaceId) -> Run {
    let run = hub
        .deployer
        .request_run(space, Some(hub.user))
        .await
        .unwrap();
    hub.until("the run to be going", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.fake.running_runs().contains(&run.id)
    })
    .await;
    run
}

async fn end_run(hub: &Hub, run: &Run) {
    hub.fake.end_run(run.id, RunEnd::Success, Some(0));
    hub.run_ended(run.id).await;
}

async fn asked(hub: &Hub, volume: VolumeId, space: SpaceId, read_only: bool) -> NewMount {
    NewMount {
        volume,
        space,
        revision: hub.reload(space).await.revision,
        path: "/mnt/data".to_owned(),
        read_only,
    }
}

/// Mounts at `/mnt/data` and waits until the instances are replaced.
async fn mount(hub: &Hub, volume: VolumeId, space: SpaceId, read_only: bool) {
    let new = asked(hub, volume, space, read_only).await;
    let (change, _) = hub.deployer.mount(new, hub.user).await.unwrap();
    if let Some(change) = change {
        hub.succeeded(&change).await;
    }
}

async fn unmount(hub: &Hub, volume: VolumeId, space: SpaceId) {
    let revision = hub.reload(space).await.revision;
    let change = hub
        .deployer
        .unmount(volume, space, revision, hub.user)
        .await
        .unwrap();
    if let Some(change) = change {
        hub.succeeded(&change).await;
    }
}

fn ready(hub: &Hub, space: SpaceId) -> InstanceId {
    hub.instances(space, InstanceState::Ready)
        .first()
        .cloned()
        .expect("a ready instance")
}

/// What the instance mounts: the volume, the path and whether read-only.
fn mounts(hub: &Hub, instance: &InstanceId) -> Vec<(VolumeId, String, bool)> {
    hub.spec_of(instance)
        .volumes
        .iter()
        .map(|m| (m.volume_id, m.target.display().to_string(), m.read_only))
        .collect()
}

fn count(hub: &Hub, is: impl Fn(&Call) -> bool) -> usize {
    hub.fake.calls().iter().filter(|call| is(call)).count()
}

fn removals(hub: &Hub) -> usize {
    count(hub, |call| matches!(call, Call::RemoveVolume { .. }))
}

fn measures(hub: &Hub) -> usize {
    count(hub, |call| matches!(call, Call::MeasureVolume { .. }))
}

#[track_caller]
fn refused<T: std::fmt::Debug>(answer: Result<T>, code: ErrorCode, says: &str) {
    let error: Error = answer.unwrap_err();
    assert_eq!(error.code, code, "{error:?}");
    assert!(error.message.contains(says), "{}", error.message);
}

fn full() -> VolumeUse {
    VolumeUse {
        bytes: 11 * MIB,
        files: 3,
        unshared: 1,
        unshared_paths: vec!["secret".into()],
    }
}

fn no_hard_quota(hub: &Hub) {
    hub.fake.set_volume_support(VolumeSupport {
        volumes: true,
        hard_quota: false,
        reason: Some("the file system has no project quotas".to_owned()),
    });
}

/// The other node of a cluster, on the same database. SQLite has one
/// member: there it is the next process of the same node.
async fn other_node(hub: &Hub, mut config: DeployConfig) -> Hub {
    if matches!(&*hub.host.at, StoreAt::Postgres(_)) {
        join_member_as(&hub.store.inner, "node-2", "node-2", false).await;
        config.node_id = "node-2".into();
        config.one_member = false;
    }
    Hub::on(hub.host.clone(), config)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_replaces_the_instances_and_outlives_a_rollback() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let first = hub.active_version(sales.id).await;
    let raw = volume(&hub, galaxy, "raw-files").await;
    assert_eq!(
        (raw.state, raw.method),
        (VolumeState::Ready, QuotaMethod::Hard)
    );
    assert_eq!(hub.fake.volume(raw.id), Some((10 * MIB, true)));
    let old = ready(&hub, sales.id);
    assert_eq!(mounts(&hub, &old), []);

    let new = asked(&hub, raw.id, sales.id, false).await;
    let (change, warnings) = hub.deployer.mount(new.clone(), hub.user).await.unwrap();
    assert!(warnings[0].contains("SQLite"), "{warnings:?}");
    hub.succeeded(&change.expect("an instance runs")).await;
    let now = ready(&hub, sales.id);
    assert_ne!(now, old);
    let mounted = vec![(raw.id, "/mnt/data".to_owned(), false)];
    assert_eq!(mounts(&hub, &now), mounted);
    let env = hub.spec_of(&now).env;
    assert_eq!(env["OPENSEAT_VOLUME_RAW_FILES"], "/mnt/data");
    let said = hub.events.last("volume.mounted").unwrap();
    assert_eq!(
        (said.space_id, said.actor_id),
        (Some(sales.id), Some(hub.user))
    );
    assert_eq!(said.detail["galaxy_id"], galaxy.to_string());

    // The same again changes nothing.
    let again = NewMount {
        revision: hub.reload(sales.id).await.revision,
        ..new
    };
    let (none, _) = hub.deployer.mount(again, hub.user).await.unwrap();
    assert!(none.is_none());
    assert_eq!(hub.events.kinds("volume.mounted").len(), 1);

    // A version of before the mount runs with the mount.
    let project = project("sales", "");
    hub.deploy(sales.id, &fastapi_files(&project, "app = 2\n"))
        .await;
    assert_eq!(mounts(&hub, &ready(&hub, sales.id)), mounted);
    let back = hub
        .deployer
        .activate_version(
            sales.id,
            hub.user,
            u32::try_from(first.number).unwrap(),
            false,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    hub.succeeded(&back).await;
    assert_eq!(mounts(&hub, &ready(&hub, sales.id)), mounted);

    unmount(&hub, raw.id, sales.id).await;
    let last = ready(&hub, sales.id);
    assert_eq!(mounts(&hub, &last), []);
    assert!(
        !hub.spec_of(&last)
            .env
            .contains_key("OPENSEAT_VOLUME_RAW_FILES")
    );
    let revision = hub.reload(sales.id).await.revision;
    refused(
        hub.deployer
            .unmount(raw.id, sales.id, revision, hub.user)
            .await,
        ErrorCode::VolumeNotFound,
        "does not mount",
    );
}

/// The mount is stored before the instances are replaced. When the new one
/// does not become ready the change fails, the old one serves, and it is
/// tried again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_stays_when_the_instances_cannot_be_replaced() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    let old = ready(&hub, sales.id);
    hub.fake.push_behaviour(Behaviour::ExitsAtStart { code: 2 });
    let new = asked(&hub, raw.id, sales.id, false).await;
    let (change, _) = hub.deployer.mount(new, hub.user).await.unwrap();
    let ended = hub.finish_change(&change.unwrap()).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(hub.store.mounts_of_space(sales.id).await.unwrap().len(), 1);
    hub.until("another try", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.instances(sales.id, InstanceState::Ready)
            .iter()
            .any(|i| *i != old && mounts(&hub, i).len() == 1)
    })
    .await;
}

/// The change could not be stored after the mount was: the caller hears no
/// error, and the instances are replaced without a change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_without_its_change_is_carried_out() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    hub.refuse_writes(("no_changes", "no"), "INSERT", "changes", None, None)
        .await;
    let new = asked(&hub, raw.id, sales.id, false).await;
    let (change, _) = hub.deployer.mount(new, hub.user).await.unwrap();
    assert!(change.is_none());
    hub.allow_writes("no_changes", "changes").await;
    hub.until("the mount to be carried out", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.instances(sales.id, InstanceState::Ready)
            .iter()
            .any(|i| mounts(&hub, i).len() == 1)
    })
    .await;
}

/// The Hub stops after the mount was stored and before anything else. The
/// next process gives the space what is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_is_carried_out_by_the_next_process() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    let now = hub.now();
    let mount = openseat_store::model::VolumeMountRow {
        volume_id: raw.id,
        space_id: sales.id,
        created_at: now,
        updated_at: now,
        revision: 1,
        path: "/mnt/data".into(),
        read_only: false,
    };
    hub.store.put_mount(&mount, sales.revision).await.unwrap();
    let next = Hub::on(hub.host.clone(), config());
    next.deployer.recover().await.unwrap();
    let spec = next.deployer.wanted_spec(sales.id).await.unwrap().unwrap();
    assert_eq!(spec.template.volumes().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_that_cannot_be_is_refused_with_its_reason() {
    let (hub, gown, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    let good = asked(&hub, raw.id, sales.id, false).await;
    let at = |path: &str| NewMount {
        path: path.to_owned(),
        ..good.clone()
    };
    let deployer = &hub.deployer;
    for path in ["/data", "/mnt", "/mnt/a/../b", "mnt/a"] {
        refused(
            deployer.mount(at(path), hub.user).await,
            ErrorCode::VolumePathInvalid,
            "",
        );
    }
    let stale = NewMount {
        revision: good.revision - 1,
        ..good.clone()
    };
    refused(
        deployer.mount(stale, hub.user).await,
        ErrorCode::ConflictRevision,
        "changed meanwhile",
    );
    let unknown = NewMount {
        volume: VolumeId::new(),
        ..good.clone()
    };
    refused(
        deployer.mount(unknown, hub.user).await,
        ErrorCode::VolumeNotFound,
        "",
    );

    // A space of another owner, and a volume of another galaxy.
    let mine = hub.space("mine").await;
    let elsewhere = asked(&hub, raw.id, mine.id, false).await;
    refused(
        deployer.mount(elsewhere, hub.user).await,
        ErrorCode::GalaxySpaceNotIn,
        "not in the galaxy",
    );
    let other = galaxy_of(&hub, "research", gown).await;
    let foreign = volume(&hub, other, "raw").await;
    let foreign = asked(&hub, foreign.id, sales.id, false).await;
    refused(
        deployer.mount(foreign, hub.user).await,
        ErrorCode::GalaxySpaceNotIn,
        "",
    );

    // A space that was never deployed is on no backend.
    let bare = hub.space("bare").await;
    hub.give(bare.id, galaxy).await;
    let bare = asked(&hub, raw.id, bare.id, false).await;
    refused(
        deployer.mount(bare, hub.user).await,
        ErrorCode::VolumeBackendMismatch,
        "",
    );

    // Two volumes at one place, and one inside another.
    mount(&hub, raw.id, sales.id, false).await;
    let second = volume(&hub, galaxy, "second").await;
    for path in ["/mnt/data", "/mnt/data/in"] {
        let two = NewMount {
            path: path.to_owned(),
            ..asked(&hub, second.id, sales.id, false).await
        };
        refused(
            deployer.mount(two, hub.user).await,
            ErrorCode::VolumePathInvalid,
            "",
        );
    }
    assert_eq!(hub.store.mounts_of_space(sales.id).await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_has_at_most_eight_volumes() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    for n in 0..9 {
        let v = volume(&hub, galaxy, &format!("v{n}")).await;
        let new = NewMount {
            path: format!("/mnt/v{n}"),
            ..asked(&hub, v.id, sales.id, false).await
        };
        let answer = hub.deployer.mount(new, hub.user).await;
        if n < 8 {
            hub.succeeded(&answer.unwrap().0.unwrap()).await;
        } else {
            refused(answer, ErrorCode::VolumeTooMany, "8");
        }
    }
}

/// While a volume is not one that spaces can use, no unit starts with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_starts_with_a_deleted_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    hub.on_the_database("UPDATE galaxy_volumes SET state = 'deleting', delete_after = 1")
        .await;
    refused(
        hub.deployer.wanted_spec(sales.id).await.map(|_| ()),
        ErrorCode::VolumeNotFound,
        "is deleted",
    );
    // And although it is overdue, it is kept: a space mounts it.
    let report = hub.deployer.tick_volumes().await;
    assert_eq!((report.removed, report.waiting.len()), (0, 1), "{report:?}");
    assert!(hub.fake.volume(raw.id).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_that_cannot_be_made_is_refused_with_its_reason() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let deployer = &hub.deployer;
    let good = new_volume(galaxy, "raw");
    let make = async |new: NewVolume| deployer.create_volume(new, hub.user).await;
    volume(&hub, galaxy, "raw").await;
    refused(
        make(good.clone()).await,
        ErrorCode::ConflictNameTaken,
        "raw",
    );
    let good = new_volume(galaxy, "other");
    let nowhere = NewVolume {
        galaxy: GalaxyId::new(),
        ..good.clone()
    };
    refused(make(nowhere).await, ErrorCode::GalaxyNotFound, "");
    let zero = NewVolume {
        quota: 0,
        ..good.clone()
    };
    refused(make(zero).await, ErrorCode::RequestInvalid, "above 0");
    let huge = NewVolume {
        quota: 1 << 61,
        ..good.clone()
    };
    refused(make(huge).await, ErrorCode::VolumeNoRoom, "");
    let named = NewVolume {
        backend: Some(DEFAULT.to_owned()),
        ..good.clone()
    };
    refused(
        make(named).await,
        ErrorCode::RequestInvalid,
        "only the kind",
    );
    for kind in [BackendKind::Systemd, BackendKind::Kubernetes] {
        let absent = NewVolume {
            kind,
            ..good.clone()
        };
        refused(
            make(absent).await,
            ErrorCode::VolumeUnsupported,
            kind.as_str(),
        );
    }
    no_hard_quota(&hub);
    refused(
        make(good.clone()).await,
        ErrorCode::VolumeQuotaUnavailable,
        "storage.measured_quotas",
    );
    hub.fake.set_volume_support(VolumeSupport {
        volumes: false,
        hard_quota: false,
        reason: Some("no directory".to_owned()),
    });
    refused(
        make(good).await,
        ErrorCode::VolumeUnsupported,
        "no directory",
    );
    assert_eq!(hub.store.volumes_of(galaxy).await.unwrap().len(), 1);
    assert_eq!(hub.events.kinds("volume.create"), ["volume.created"]);
}

/// The backend refuses the hard quota only when it makes the tree. The
/// volume then has a measured one, where that is allowed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_refused_at_the_creation_is_measured() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    let gone = Error::new(ErrorCode::VolumeQuotaUnavailable, "no project quotas");
    hub.fake.set_volume_error("create_volume", Some(gone));
    refused(
        hub.deployer
            .create_volume(new_volume(galaxy, "raw"), hub.user)
            .await,
        ErrorCode::VolumeQuotaUnavailable,
        "no project quotas",
    );
    let quotas: Vec<bool> = hub
        .fake
        .calls()
        .iter()
        .filter_map(|call| match call {
            Call::CreateVolume { hard, .. } => Some(*hard),
            _ => None,
        })
        .collect();
    assert_eq!(quotas, [true, false]);
    assert!(hub.store.volumes_of(galaxy).await.unwrap().is_empty());
}

/// Every step of a creation at which the Hub can stop, and one at which the
/// backend fails: nothing stays of the volume, on whichever node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_while_a_volume_is_made_leaves_nothing() {
    let (hub, _, galaxy) = hub_with(config()).await;
    // The backend fails: the row and the tree go at once.
    let why = Error::new(ErrorCode::StorageNoSpace, "the disk is full");
    hub.fake.set_volume_error("create_volume", Some(why));
    let new = new_volume(galaxy, "raw");
    refused(
        hub.deployer.create_volume(new.clone(), hub.user).await,
        ErrorCode::StorageNoSpace,
        "full",
    );
    hub.fake.set_volume_error("create_volume", None);
    assert!(hub.store.volumes_of(galaxy).await.unwrap().is_empty());
    let said = hub.events.last("volume.create_failed").unwrap();
    assert_eq!(said.reason, Some(ErrorCode::StorageNoSpace));
    assert_eq!(said.detail["volume"]["name"], "raw");

    let next = other_node(&hub, config()).await;
    for made in [false, true] {
        // The row is stored, and the tree made or not, when the Hub stops.
        let held = if made { "step_volume" } else { "insert_volume" };
        if made {
            hub.store.hold(held, 1);
        } else {
            hub.fake.hold_volume_creations(true);
        }
        let deployer = hub.deployer.clone();
        let (user, new) = (hub.user, new.clone());
        let creating = tokio::spawn(async move { deployer.create_volume(new, user).await });
        hub.until("the creation to be under way", || async {
            match &hub.store.volumes_of(galaxy).await.unwrap()[..] {
                [volume] => {
                    !made && count(&hub, |c| matches!(c, Call::CreateVolume { .. })) > 1
                        || made && hub.fake.volume(volume.id).is_some()
                }
                _ => false,
            }
        })
        .await;
        let id = hub.store.volumes_of(galaxy).await.unwrap()[0].id;
        // Another node leaves it alone for as long as it may go on.
        let report = next.deployer.tick_volumes().await;
        assert_eq!((report.lease_held, report.abandoned), (true, 0));
        assert_eq!(row(&hub, id).await.unwrap().state, VolumeState::Creating);
        // So does this node, however long it takes, since it knows.
        // 9 minutes: less than a creation may take.
        hub.clock.advance(9 * MINUTE);
        assert_eq!(hub.deployer.tick_volumes().await.abandoned, 0);
        assert_eq!(removals(&hub), if made { 2 } else { 1 });

        // The other node gives it up once it has taken too long. The
        // creation that then goes on leaves nothing either.
        if made {
            hub.clock.advance(12 * MINUTE);
            let report = next.deployer.tick_volumes().await;
            assert_eq!((report.abandoned, report.removed), (1, 1), "{report:?}");
            assert!(next.events.last("volume.create_failed").is_some());
            hub.store.let_go(held);
        } else {
            hub.fake.hold_volume_creations(false);
            hub.store.let_go(held);
            let made = creating.await.unwrap().unwrap();
            assert_eq!(made.id, id);
            let gone = hub
                .deployer
                .delete_volume(id, made.revision, hub.user)
                .await
                .unwrap();
            assert_eq!(gone.state, VolumeState::Deleting);
            hub.clock.advance(2 * DAY);
            assert_eq!(hub.deployer.tick_volumes().await.removed, 1);
            continue;
        }
        assert!(creating.await.unwrap().is_err());
        assert_eq!(row(&hub, id).await, None);
        assert_eq!(hub.fake.volume(id), None);
    }
}

/// The creation is given up while the backend still makes the tree. What it
/// makes afterwards is removed by the node that asked for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tree_made_after_the_creation_was_given_up_is_removed() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let next = other_node(&hub, config()).await;
    hub.fake.hold_volume_creations(true);
    let deployer = hub.deployer.clone();
    let (user, new) = (hub.user, new_volume(galaxy, "raw"));
    let creating = tokio::spawn(async move { deployer.create_volume(new, user).await });
    hub.until("the creation to be under way", || async {
        count(&hub, |c| matches!(c, Call::CreateVolume { .. })) == 1
    })
    .await;
    let id = hub.store.volumes_of(galaxy).await.unwrap()[0].id;
    // As a node whose clock is ahead finds it.
    hub.clock
        .move_wall(i64::try_from((21 * MINUTE).as_millis()).unwrap());
    // The process that makes it knows that it goes on.
    assert_eq!(hub.deployer.tick_volumes().await.abandoned, 0);
    assert_eq!(next.deployer.tick_volumes().await.removed, 1);
    assert_eq!(row(&hub, id).await, None);
    hub.fake.hold_volume_creations(false);
    assert!(creating.await.unwrap().is_err());
    assert_eq!(hub.fake.volume(id), None);
}

/// The answer of a write is lost, and the write is kept: the volume is made
/// once and is ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_answer_does_not_lose_a_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    for method in ["insert_volume", "step_volume"] {
        hub.store.arm(method, 1);
        let name = method.replace('_', "-");
        let made = volume(&hub, galaxy, &name).await;
        assert_eq!(hub.store.fired(method), 1);
        assert_eq!(made.state, VolumeState::Ready, "{method}");
        assert!(hub.fake.volume(made.id).is_some(), "{method}");
    }
    assert_eq!(removals(&hub), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_volume_comes_back_or_goes() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let deployer = &hub.deployer;
    let now = row(&hub, raw.id).await.unwrap();
    refused(
        deployer.delete_volume(raw.id, now.revision, hub.user).await,
        ErrorCode::VolumeInUse,
        "sales",
    );
    unmount(&hub, raw.id, sales.id).await;
    let now = row(&hub, raw.id).await.unwrap();
    refused(
        deployer
            .delete_volume(raw.id, now.revision + 1, hub.user)
            .await,
        ErrorCode::ConflictRevision,
        "",
    );
    let deleted = deployer
        .delete_volume(raw.id, now.revision, hub.user)
        .await
        .unwrap();
    assert_eq!(deleted.state, VolumeState::Deleting);
    // No space mounts it, and it is not deleted twice.
    let new = asked(&hub, raw.id, sales.id, false).await;
    refused(
        deployer.mount(new, hub.user).await,
        ErrorCode::VolumeNotFound,
        "restore it",
    );
    refused(
        deployer
            .delete_volume(raw.id, deleted.revision, hub.user)
            .await,
        ErrorCode::VolumeNotFound,
        "",
    );

    // It is kept until the hold is over, and comes back until then.
    hub.clock.advance(DAY - MINUTE);
    let report = deployer.tick_volumes().await;
    assert_eq!((report.removed, report.waiting.len()), (0, 0));
    let back = deployer
        .restore_volume(raw.id, deleted.revision, hub.user)
        .await
        .unwrap();
    assert_eq!(back.state, VolumeState::Ready);
    refused(
        deployer
            .restore_volume(raw.id, back.revision, hub.user)
            .await,
        ErrorCode::ConflictRevision,
        "not deleted",
    );
    hub.clock.advance(2 * MINUTE);
    deployer.tick_volumes().await;
    assert!(hub.fake.volume(raw.id).is_some());

    let deleted = deployer
        .delete_volume(raw.id, back.revision, hub.user)
        .await
        .unwrap();
    hub.clock.advance(DAY);
    refused(
        deployer
            .restore_volume(raw.id, deleted.revision, hub.user)
            .await,
        ErrorCode::VolumeNotFound,
        "time is over",
    );
    assert_eq!(removals(&hub), 0);
    // The backend does not remove it yet, then it does.
    hub.fake.busy_volume("remove_volume", 1);
    let report = deployer.tick_volumes().await;
    assert_eq!((report.removed, report.waiting.len()), (0, 1), "{report:?}");
    assert_eq!(
        row(&hub, raw.id).await.unwrap().state,
        VolumeState::Removing
    );
    assert_eq!(deployer.tick_volumes().await.removed, 1);
    assert_eq!(
        (row(&hub, raw.id).await, hub.fake.volume(raw.id)),
        (None, None)
    );
    let kinds = hub.events.kinds("volume.re");
    assert_eq!(kinds, ["volume.restored", "volume.removed"]);
}

/// The Hub stops between any two steps of a removal: the next look, of
/// another node, finishes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_that_was_broken_off_is_finished() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let next = other_node(&hub, config()).await;
    // After the row was `removing`, and after the tree was gone.
    for tree_gone in [false, true] {
        let raw = volume(&hub, galaxy, "raw").await;
        hub.deployer
            .delete_volume(raw.id, raw.revision, hub.user)
            .await
            .unwrap();
        hub.clock.advance(DAY + MINUTE);
        hub.on_the_database("UPDATE galaxy_volumes SET state = 'removing'")
            .await;
        if tree_gone {
            assert!(hub.backends.remove_volume(DEFAULT, raw.id).await.unwrap());
        }
        assert_eq!(next.deployer.tick_volumes().await.removed, 1);
        assert_eq!(
            (row(&hub, raw.id).await, hub.fake.volume(raw.id)),
            (None, None)
        );
    }
    assert_eq!(next.events.kinds("volume.removed").len(), 2);
}

/// A volume whose backend this node does not have is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_without_its_backend_is_kept() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let raw = volume(&hub, galaxy, "raw").await;
    hub.deployer
        .delete_volume(raw.id, raw.revision, hub.user)
        .await
        .unwrap();
    hub.clock.advance(DAY + MINUTE);
    hub.on_the_database("UPDATE galaxy_volumes SET kind = 'systemd'")
        .await;
    let report = hub.deployer.tick_volumes().await;
    assert_eq!((report.removed, report.errors.len()), (0, 1), "{report:?}");
    assert!(row(&hub, raw.id).await.is_some());
    assert_eq!(removals(&hub), 0);
}

/// A run goes on with the volume after the space no longer mounts it. The
/// volume is not removed before the run has ended, and is not even asked of
/// the backend, which may not notice the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_keeps_its_volume_until_it_ends() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let load = job(&hub, galaxy, "load").await;
    hub.deployer.start_runner();
    let raw = volume(&hub, galaxy, "raw").await;
    let new = asked(&hub, raw.id, load.id, false).await;
    let (change, _) = hub.deployer.mount(new, hub.user).await.unwrap();
    assert!(change.is_none(), "a job has no instance to replace");
    let run = going_run(&hub, load.id).await;
    let specs = hub.fake.run_specs();
    assert_eq!(specs.last().unwrap().volumes[0].volume_id, raw.id);
    assert_eq!(
        specs.last().unwrap().env["OPENSEAT_VOLUME_RAW"],
        "/mnt/data"
    );

    unmount(&hub, raw.id, load.id).await;
    let now = row(&hub, raw.id).await.unwrap();
    hub.deployer
        .delete_volume(raw.id, now.revision, hub.user)
        .await
        .unwrap();
    hub.clock.advance(DAY + MINUTE);
    let report = hub.deployer.tick_volumes().await;
    assert_eq!(report.removed, 0);
    assert!(
        report.waiting[0].contains(&run.id.to_string()),
        "{report:?}"
    );
    assert_eq!(removals(&hub), 0);
    assert_eq!(
        row(&hub, raw.id).await.unwrap().state,
        VolumeState::Deleting
    );
    // Not either when a removal was broken off before.
    hub.on_the_database("UPDATE galaxy_volumes SET state = 'removing'")
        .await;
    let report = hub.deployer.tick_volumes().await;
    assert_eq!((report.waiting.len(), removals(&hub)), (1, 0), "{report:?}");

    end_run(&hub, &run).await;
    assert_eq!(hub.deployer.tick_volumes().await.removed, 1);
    // A run after the unmount has no volume.
    let later = going_run(&hub, load.id).await;
    assert!(hub.fake.run_specs().last().unwrap().volumes.is_empty());
    end_run(&hub, &later).await;
}

/// A space that still writes keeps the volume from another writer, by its
/// mount and by its run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_writer_waits_for_the_former() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let load = job(&hub, galaxy, "load").await;
    let sales = service(&hub, galaxy, "sales").await;
    hub.deployer.start_runner();
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, load.id, false).await;
    let run = going_run(&hub, load.id).await;
    let deployer = &hub.deployer;
    let new = asked(&hub, raw.id, sales.id, false).await;
    refused(
        deployer.mount(new.clone(), hub.user).await,
        ErrorCode::VolumeWriterTaken,
        "`load` writes",
    );
    unmount(&hub, raw.id, load.id).await;
    refused(
        deployer.mount(new, hub.user).await,
        ErrorCode::VolumeWriterTaken,
        &run.id.to_string(),
    );
    // A reader need not wait.
    mount(&hub, raw.id, sales.id, true).await;
    let now = row(&hub, raw.id).await.unwrap();
    let shared = VolumeChange {
        shared_writers: Some(true),
        ..VolumeChange::default()
    };
    let (_, warnings) = deployer
        .resize_volume(raw.id, now.revision, shared, hub.user)
        .await
        .unwrap();
    assert!(warnings[0].contains("SQLite"), "{warnings:?}");
    mount(&hub, raw.id, sales.id, false).await;
    // The run writes still: the writers are not made one again.
    let alone = VolumeChange {
        shared_writers: Some(false),
        ..VolumeChange::default()
    };
    let now = row(&hub, raw.id).await.unwrap();
    refused(
        deployer
            .resize_volume(raw.id, now.revision, alone, hub.user)
            .await,
        ErrorCode::VolumeInUse,
        &run.id.to_string(),
    );
    end_run(&hub, &run).await;
    let (now, _) = deployer
        .resize_volume(raw.id, now.revision, alone, hub.user)
        .await
        .unwrap();
    assert!(!now.shared_writers);
}

/// An instance of another node with a number of before the unmount may have
/// the volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_of_another_node_keeps_the_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("an_instance_of_another_node_keeps_the_volume") {
        return;
    }
    hub.deployer.number_specs();
    join_member_as(&hub.store.inner, "node-2", "node-2", false).await;
    let sales = service(&hub, galaxy, "sales").await;
    let board = service(&hub, galaxy, "board").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let wanted = hub.store.make_place(sales.id).await.unwrap();
    let node = NodeId("node-2".into());
    let version = hub.reload(sales.id).await.active_version_id.unwrap();
    let claimed = hub
        .store
        .claim_place(&PlaceClaim {
            node: node.clone(),
            space: sales.id,
            version,
            wanted,
            limits: PlaceLimits {
                min: 0,
                max: 5,
                one: false,
            },
            reason: ClaimReason::Demand,
            user: None,
            short_for_ms: 0,
        })
        .await
        .unwrap();
    assert_eq!(claimed, Claimed::Yes);
    unmount(&hub, raw.id, sales.id).await;
    let new = asked(&hub, raw.id, board.id, false).await;
    refused(
        hub.deployer.mount(new, hub.user).await,
        ErrorCode::VolumeWriterTaken,
        "another node",
    );
    let now = row(&hub, raw.id).await.unwrap();
    hub.deployer
        .delete_volume(raw.id, now.revision, hub.user)
        .await
        .unwrap();
    hub.clock.advance(DAY + MINUTE);
    let report = hub.deployer.tick_volumes().await;
    assert_eq!(report.removed, 0);
    assert!(
        report.waiting.iter().any(|w| w.contains("another node")),
        "{report:?}"
    );
    hub.store
        .release_place(&node, sales.id, version, wanted, None)
        .await
        .unwrap();
    assert_eq!(hub.deployer.tick_volumes().await.removed, 1);
}

/// An instance that this node has not replaced yet keeps the volume, also
/// when a hold is over at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_that_is_not_replaced_keeps_the_volume() {
    let mut config = config();
    config.volumes.hold = Duration::ZERO;
    let (hub, _, galaxy) = hub_with(config).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let old = ready(&hub, sales.id);
    hub.fake.set_behaviour(Behaviour::NeverReady);
    let revision = hub.reload(sales.id).await.revision;
    hub.deployer
        .unmount(raw.id, sales.id, revision, hub.user)
        .await
        .unwrap()
        .unwrap();
    let now = row(&hub, raw.id).await.unwrap();
    hub.deployer
        .delete_volume(raw.id, now.revision, hub.user)
        .await
        .unwrap();
    hub.clock.advance(Duration::from_secs(1));
    let report = hub.deployer.tick_volumes().await;
    assert_eq!((report.removed, report.waiting.len()), (0, 1), "{report:?}");
    assert_eq!((removals(&hub), ready(&hub, sales.id)), (0, old));
    hub.fake.set_behaviour(Behaviour::ReadyAfterProbes(0));
    hub.until("the volume to be removed", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.deployer.tick_volumes().await.removed == 1
    })
    .await;
    assert_eq!(hub.fake.volume(raw.id), None);
}

/// The mount ends while the space is deployed for the first time since. The
/// deployment has read the volumes of before, and its instance is replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_that_ends_during_a_deployment_is_ended() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(3));
    let project = project("sales", "");
    let begun = hub
        .begin(sales.id, &fastapi_files(&project, "app = 2\n"))
        .await;
    hub.until("the deployment's instance", || async {
        !hub.instances(sales.id, InstanceState::Starting).is_empty()
    })
    .await;
    let revision = hub.reload(sales.id).await.revision;
    let change = hub
        .deployer
        .unmount(raw.id, sales.id, revision, hub.user)
        .await
        .unwrap();
    let new = asked(&hub, raw.id, sales.id, false).await;
    refused(
        hub.deployer.mount(new, hub.user).await,
        ErrorCode::DeployInProgress,
        "`sales`",
    );
    hub.finish_as_time_passes(begun.id).await;
    // It waited for the deployment.
    hub.succeeded(&change.unwrap()).await;
    hub.until("an instance without the volume", || async {
        hub.clock.advance(Duration::from_millis(500));
        let ready = hub.instances(sales.id, InstanceState::Ready);
        !ready.is_empty() && ready.iter().all(|i| mounts(&hub, i).is_empty())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_quota_is_seen_and_said() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    assert_eq!(raw.method, QuotaMethod::Measured);
    let deployer = &hub.deployer;
    assert_eq!(deployer.tick_volumes().await.measured, 1);
    // Not again before the interval has passed.
    assert_eq!(deployer.tick_volumes().await.measured, 0);

    hub.fake.set_volume_use(raw.id, full());
    hub.clock.advance(10 * MINUTE);
    assert_eq!(deployer.tick_volumes().await.measured, 1);
    let over = row(&hub, raw.id).await.unwrap();
    assert_eq!(over.state, VolumeState::OverQuota);
    assert_eq!(
        (over.used_bytes, over.unshared_files),
        (Some(11 << 20), Some(1))
    );
    let new = asked(&hub, raw.id, sales.id, false).await;
    refused(
        deployer.mount(new, hub.user).await,
        ErrorCode::VolumeOverQuota,
        "more than its quota",
    );
    let lower = VolumeChange {
        quota: Some(5 * MIB),
        ..VolumeChange::default()
    };
    refused(
        deployer
            .resize_volume(raw.id, over.revision, lower, hub.user)
            .await,
        ErrorCode::VolumeOverQuota,
        "",
    );
    mount(&hub, raw.id, sales.id, true).await;
    // Said once.
    hub.clock.advance(10 * MINUTE);
    deployer.tick_volumes().await;
    assert_eq!(hub.events.kinds("volume.over_quota").len(), 1);

    // A higher quota is measured at once.
    let higher = VolumeChange {
        quota: Some(20 * MIB),
        ..VolumeChange::default()
    };
    let (now, _) = deployer
        .resize_volume(raw.id, over.revision, higher, hub.user)
        .await
        .unwrap();
    assert_eq!(now.state, VolumeState::Ready);

    // Busy says nothing of the volume; a measure that fails says that it
    // may hold more.
    hub.fake.busy_volume("measure_volume", 1);
    refused(
        deployer.measure_volume(raw.id).await,
        ErrorCode::DeployInProgress,
        "",
    );
    assert_eq!(row(&hub, raw.id).await.unwrap().state, VolumeState::Ready);
    let broken = Error::new(ErrorCode::DeployInterrupted, "the disk does not answer");
    hub.fake.set_volume_error("measure_volume", Some(broken));
    assert!(deployer.measure_volume(raw.id).await.is_err());
    let now = row(&hub, raw.id).await.unwrap();
    assert_eq!((now.state, now.used_bytes), (VolumeState::OverQuota, None));
    let said = hub.events.last("volume.over_quota").unwrap();
    assert_eq!(said.detail["message"], "the disk does not answer");
}

/// A hard quota is stored, and set after it. What a crash or a failure
/// leaves unset, the next look sets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hard_quota_that_was_not_set_is_set_later() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let raw = volume(&hub, galaxy, "raw").await;
    let broken = Error::new(ErrorCode::DeployInterrupted, "no answer");
    hub.fake.set_volume_error("resize_volume", Some(broken));
    let change = VolumeChange {
        quota: Some(5 * MIB),
        ..VolumeChange::default()
    };
    let (now, warnings) = hub
        .deployer
        .resize_volume(raw.id, raw.revision, change, hub.user)
        .await
        .unwrap();
    assert_eq!(now.quota_bytes, 5 << 20);
    assert!(warnings[0].contains("no answer"), "{warnings:?}");
    hub.fake.set_volume_error("resize_volume", None);
    assert_eq!(hub.fake.volume(raw.id), Some((10 * MIB, true)));
    hub.deployer.tick_volumes().await;
    assert_eq!(hub.fake.volume(raw.id), Some((5 * MIB, true)));
    // The next process does not know what is set, and sets it.
    hub.on_the_database("UPDATE galaxy_volumes SET quota_bytes = 1048576")
        .await;
    other_node(&hub, config())
        .await
        .deployer
        .tick_volumes()
        .await;
    assert_eq!(hub.fake.volume(raw.id), Some((MIB, true)));
    refused(
        hub.deployer
            .resize_volume(raw.id, raw.revision, change, hub.user)
            .await,
        ErrorCode::ConflictRevision,
        "",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_with_mounts_does_not_change_its_backend() {
    let (hub, b) = Hub::with_backends_a_and_b().await;
    hub.fake.share_moving_with(&b.fake);
    hub.on_the_database("UPDATE backends SET kind = 'process'")
        .await;
    let admin = hub.administrator("adm").await;
    let gown = hub.user("gown").await;
    let galaxy = galaxy_of(&hub, "analytics", gown).await;
    let sales = service(&hub, galaxy, "sales").await;
    hub.fake.write_space_file(sales.id, "notes.txt", "kept");
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let space = hub.reload(sales.id).await;
    let refusal = hub
        .deployer
        .move_refusal(&space, "b", false, Some(admin))
        .await
        .unwrap()
        .expect("a refusal");
    assert_eq!(refusal.code, ErrorCode::VolumeBackendMismatch);
    assert!(refusal.message.contains("`raw`"), "{}", refusal.message);

    // The mount may come between the request and the move. Once the move is
    // under way the store refuses it, so the look right before the first
    // phase is the last one that is needed.
    unmount(&hub, raw.id, sales.id).await;
    b.fake.pause_move_operation("take_space", sales.id, true);
    let request = RebuildRequest {
        spaces: vec![space.name.clone()],
        to_backend: Some("b".into()),
        ..RebuildRequest::default()
    };
    let rebuild = hub
        .deployer
        .start_rebuild(admin, request, &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the move to be under way", || async {
        let now = hub.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
        assert_eq!(now.state, RebuildState::Running, "{now:?}");
        b.fake.waits_in("take_space", sales.id)
    })
    .await;
    let new = asked(&hub, raw.id, sales.id, false).await;
    refused(
        hub.deployer.mount(new, hub.user).await,
        ErrorCode::DeployInProgress,
        "a move",
    );
    b.fake.pause_move_operation("take_space", sales.id, false);
    hub.until("the move to end", || async {
        hub.reload(sales.id).await.backend.as_deref() == Some("b")
    })
    .await;
}

/// A space that leaves its galaxy has none of its volumes: the instance is
/// stopped, and while a run may have one the space does not leave.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_leaves_its_volumes_with_its_galaxy() {
    let (hub, gown, galaxy) = hub_with(config()).await;
    let plain = hub.user("plain").await;
    let load = job(&hub, galaxy, "load").await;
    let sales = service(&hub, galaxy, "sales").await;
    hub.deployer.start_runner();
    let raw = volume(&hub, galaxy, "raw").await;
    let logs = volume(&hub, galaxy, "logs").await;
    mount(&hub, raw.id, load.id, false).await;
    mount(&hub, logs.id, sales.id, false).await;
    for space in [load.id, sales.id] {
        hub.offer(space, plain, gown).await;
    }
    let run = going_run(&hub, load.id).await;
    let to = MoveTo::Offered(plain);
    refused(
        hub.move_space(load.id, to, plain).await,
        ErrorCode::DeployInProgress,
        &run.id.to_string(),
    );
    end_run(&hub, &run).await;
    hub.move_space(load.id, to, plain).await.unwrap();
    assert!(hub.store.mounts_of_space(load.id).await.unwrap().is_empty());
    assert_eq!(hub.events.kinds("volume.unmounted").len(), 1);

    let old = ready(&hub, sales.id);
    hub.fake.set_behaviour(Behaviour::NeverReady);
    hub.move_space(sales.id, to, plain).await.unwrap();
    // Not left to serve until another is ready.
    hub.until("the instance to stop", || async {
        hub.stops().contains(&old)
    })
    .await;
}

/// The run was taken up between the look and the move: it is ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_slipped_into_the_move_is_ended() {
    let (hub, gown, galaxy) = hub_with(config()).await;
    let plain = hub.user("plain").await;
    let load = job(&hub, galaxy, "load").await;
    hub.deployer.start_runner();
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, load.id, false).await;
    hub.offer(load.id, plain, gown).await;
    hub.store.hold("move_space", 1);
    let revision = hub.reload(load.id).await.revision;
    let deployer = hub.deployer.clone();
    let moving = tokio::spawn(async move {
        let to = MoveTo::Offered(plain);
        deployer
            .move_space(load.id, revision, to, plain, None)
            .await
    });
    hub.until("the move", || async { hub.store.held("move_space") == 1 })
        .await;
    let run = going_run(&hub, load.id).await;
    hub.store.let_go("move_space");
    moving.await.unwrap().unwrap();
    assert_eq!(hub.run_ended(run.id).await.state, RunState::Cancelled);
}

/// The lease is of one node: another does nothing meanwhile, and a node
/// that drains does nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_one_node_scans() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    if hub.postgres_only("only_one_node_scans") {
        return;
    }
    no_hard_quota(&hub);
    volume(&hub, galaxy, "raw").await;
    let two = other_node(&hub, measuring()).await;
    let lasts = Duration::from_secs(60);
    let holder = NodeId("node-1".into());
    let held = hub.store.hold_lease(LEASE, &holder, lasts).await.unwrap();
    let Leased::Held(lease) = held else {
        panic!("{held:?}");
    };
    let before = measures(&hub);
    let report = two.deployer.tick_volumes().await;
    assert!(!report.lease_held);
    assert_eq!(measures(&hub), before);
    hub.store.drop_lease(&lease).await.unwrap();
    // Both at once measure it once.
    let (a, b) = tokio::join!(hub.deployer.tick_volumes(), two.deployer.tick_volumes());
    assert_eq!(a.measured + b.measured, 1, "{a:?} {b:?}");
    assert_eq!(measures(&hub), before + 1);
}

/// The space goes to another owner before the change that replaces its
/// instances begins: the change ends, as every change does then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_change_asked_under_the_former_owner_ends() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    hub.store.hold("update_change", 1);
    let new = asked(&hub, raw.id, sales.id, false).await;
    let (change, _) = hub.deployer.mount(new, hub.user).await.unwrap();
    hub.give_back(sales.id).await;
    hub.store.let_go("update_change");
    let ended = hub.finish_change(&change.unwrap()).await;
    assert_eq!(ended.state, ChangeState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::ConflictRevision));
}

/// A node that drains looks after no volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draining_node_does_not_scan() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    volume(&hub, galaxy, "raw").await;
    hub.deployer.begin_drain().await;
    assert!(!hub.deployer.tick_volumes().await.lease_held);
    assert_eq!(measures(&hub), 0);
}

/// A volume of the kind `podman` belongs to one backend and gets a group of
/// that backend's range.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_of_one_backend_gets_a_group_of_its_range() {
    for with_a_range in [false, true] {
        let mut config = config();
        if with_a_range {
            let range = (DEFAULT.to_owned(), [900, 901]);
            config.volumes.groups = [range].into();
        }
        let hub = Hub::with(config).await;
        let kinds = [(DEFAULT.to_owned(), "podman".to_owned())];
        hub.store.sync_backends(&kinds, hub.now()).await.unwrap();
        let galaxy = galaxy_of(&hub, "analytics", hub.user).await;
        let new = |name: &str, backend: Option<&str>| NewVolume {
            kind: BackendKind::Podman,
            backend: backend.map(str::to_owned),
            ..new_volume(galaxy, name)
        };
        let make = async |new: NewVolume| hub.deployer.create_volume(new, hub.user).await;
        refused(
            make(new("a", None)).await,
            ErrorCode::RequestInvalid,
            "name it",
        );
        refused(
            make(new("a", Some("other"))).await,
            ErrorCode::VolumeUnsupported,
            "no backend `other`",
        );
        if !with_a_range {
            let answer = make(new("a", Some(DEFAULT))).await;
            refused(answer, ErrorCode::VolumeUnsupported, "volume_gids");
            continue;
        }
        for (name, group) in [("a", 900), ("b", 901)] {
            let made = make(new(name, Some(DEFAULT))).await.unwrap();
            assert_eq!(made.group_id, Some(group));
        }
        let answer = make(new("c", Some(DEFAULT))).await;
        refused(answer, ErrorCode::VolumeUnsupported, "are taken");
        assert_eq!(hub.store.volumes_of(galaxy).await.unwrap().len(), 2);
    }
}

/// A deployment on another node read the volumes of before and has started
/// nothing yet: its space may still come to write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_begun_before_the_unmount_keeps_the_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let board = service(&hub, galaxy, "board").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let next = other_node(&hub, config()).await;
    hub.backend.hold_prepare(true);
    let project = project("sales", "");
    let changed = format!("{UV_LOCK}\n# another\n");
    let files = [
        ("openseat.toml", project.as_str()),
        ("main.py", MAIN_PY),
        ("uv.lock", changed.as_str()),
    ];
    let begun = hub.begin(sales.id, &files).await;
    let revision = hub.reload(sales.id).await.revision;
    hub.store
        .delete_mount(raw.id, sales.id, revision, hub.now())
        .await
        .unwrap();
    let new = asked(&hub, raw.id, board.id, false).await;
    refused(
        next.deployer.mount(new.clone(), hub.user).await,
        ErrorCode::VolumeWriterTaken,
        "a deployment or a change of space `sales`",
    );
    hub.backend.hold_prepare(false);
    hub.finish(begun.id).await;
    next.deployer.mount(new, hub.user).await.unwrap();
}
