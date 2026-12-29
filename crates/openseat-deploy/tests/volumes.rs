//! Volumes of galaxies (GX3): what a space with volumes is given, and how
//! volumes are made, deleted, restored, measured and removed. Above all:
//! a tree is removed only when the hold is over and nothing uses it.

mod common;

use common::*;
use openseat_deploy::janitor::{Janitor, MemberView, Times};
use openseat_deploy::volumes::LEASE;
use openseat_deploy::{DeployConfig, NewMount, NewVolume, VolumeChange};
use openseat_dispatch::{Acquired, InstanceState, Request};
use openseat_exec::backend::{Backend, VolumeSupport, VolumeUse};
use openseat_exec::fake::{Behaviour, Call, RunBehaviour};
use openseat_store::conformance;
use openseat_store::model::{
    Change, ChangeKind, ChangeState, Leased, MoveTo, NodeId, PlaceClaim, Principal, Run, Space,
    Volume,
};
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, GalaxyRepo, LeaseRepo, MemberRepo, PlacementRepo, VolumeRepo,
};
use openseat_store::testing_postgres::StoreAt;
use openseat_types::api::galaxies::{QuotaMethod, VolumeState};
use openseat_types::api::rebuilds::{RebuildRequest, RebuildState};
use openseat_types::api::runs::RunState;
use openseat_types::config::BackendKind;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{ChangeId, GalaxyId, InstanceId, SpaceId, UserId, VersionId, VolumeId};
use openseat_types::ports::{ClaimReason, Claimed, PlaceLimits};
use openseat_types::spec::RunEnd;
use serde_json::json;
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
    all_joined_long_ago(&hub).await;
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

/// The volume with a quota of so many MiB.
async fn resized(hub: &Hub, id: VolumeId, quota: u64) -> (Volume, Vec<String>) {
    let change = VolumeChange {
        quota: Some(quota * MIB),
        ..VolumeChange::default()
    };
    let revision = row(hub, id).await.unwrap().revision;
    let resized = hub.deployer.resize_volume(id, revision, change, hub.user);
    resized.await.unwrap()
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

fn holding(bytes: u64) -> VolumeUse {
    VolumeUse {
        bytes,
        ..VolumeUse::default()
    }
}

fn no_hard_quota(hub: &Hub) {
    hub.fake.set_volume_support(VolumeSupport {
        volumes: true,
        hard_quota: false,
        reason: Some("the file system has no project quotas".to_owned()),
    });
}

/// Every member that is there joined two hours ago, by the clock of the
/// tests.
async fn all_joined_long_ago(hub: &Hub) {
    let then = hub.now() - 2 * 60 * 60_000;
    hub.on_the_database(&format!("UPDATE nodes SET created_at = {then}"))
        .await;
}

/// The member `node-2` beside this one.
async fn joined_long_ago(hub: &Hub) {
    join_member_as(&hub.store.inner, "node-2", "node-2", false).await;
    all_joined_long_ago(hub).await;
}

/// The other node of a cluster, on the same database. SQLite has one
/// member: there it is the next process of the same node.
async fn other_node(hub: &Hub, mut config: DeployConfig) -> Hub {
    if matches!(&*hub.host.at, StoreAt::Postgres(_)) {
        joined_long_ago(hub).await;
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

/// Who reads the deployments, the events, the logs or the runs of a space need
/// not read its settings: why a unit did not start names no volume and no path
/// of a mount there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn why_a_unit_does_not_start_names_no_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let nightly = job(&hub, galaxy, "nightly").await;
    hub.deployer.start_runner();
    let payroll = volume(&hub, galaxy, "payroll").await;
    for space in [sales.id, nightly.id] {
        mount(&hub, payroll.id, space, true).await;
    }
    let deleted = "UPDATE galaxy_volumes SET state = 'deleting'";
    let ready = "UPDATE galaxy_volumes SET state = 'ready'";
    let moved = "UPDATE volume_mounts SET path = '/var/hidden'";
    let (gone, path) = (ErrorCode::VolumeNotFound, ErrorCode::VolumePathInvalid);
    for (statements, code, why) in [
        (
            &[deleted][..],
            gone,
            "a volume that the space mounts is deleted",
        ),
        (
            &[ready, moved][..],
            path,
            "a mount of the space cannot be used",
        ),
    ] {
        for statement in statements {
            hub.on_the_database(statement).await;
        }
        let names_nothing = |said: &str| {
            for hidden in ["payroll", "/mnt/data", "/var/hidden"] {
                assert!(!said.contains(hidden), "{said}");
            }
        };
        refused(hub.deployer.wanted_spec(sales.id).await, code, why);
        let begun = hub
            .begin(sales.id, &fastapi_files(&project("sales", ""), MAIN_PY))
            .await;
        let ended = hub.finish(begun.id).await;
        let error = hub.deployer.deployment_error(&ended).unwrap();
        assert_eq!(error.code, code);
        assert!(error.message.contains(why), "{}", error.message);
        names_nothing(&format!("{error:?}"));
        names_nothing(&format!("{:?}", hub.deployer.logs().read(begun.id, 0)));

        let run = hub.deployer.request_run(nightly.id, Some(hub.user));
        let run = hub.run_ended(run.await.unwrap().id).await;
        assert_eq!(run.state, RunState::Lost);
        let said = format!("{run:?}");
        assert!(said.contains(why), "{said}");
        names_nothing(&said);
        let events = hub.events.all();
        let of_units = events
            .iter()
            .filter(|event| !event.kind.starts_with("volume."));
        names_nothing(&format!("{:?}", of_units.collect::<Vec<_>>()));
    }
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
        "ask an administrator",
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
        "ask an administrator",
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
    // Said once, of the attempt that was the last.
    assert_eq!(hub.events.kinds("volume.create_failed").len(), 1);
    let said = hub.events.last("volume.create_failed").unwrap();
    assert_eq!(said.reason, Some(ErrorCode::VolumeQuotaUnavailable));
    assert_eq!(hub.deployer.tick_volumes().await.removed, 1);
    assert!(hub.store.volumes_of(galaxy).await.unwrap().is_empty());
}

/// Every step of a creation at which the Hub can stop, and one at which the
/// backend fails: nothing stays of the volume, on whichever node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_while_a_volume_is_made_leaves_nothing() {
    let (hub, _, galaxy) = hub_with(config()).await;
    // The backend fails: the row and the tree go with the next look.
    let why = Error::new(ErrorCode::StorageNoSpace, "the disk is full");
    hub.fake.set_volume_error("create_volume", Some(why));
    let new = new_volume(galaxy, "raw");
    refused(
        hub.deployer.create_volume(new.clone(), hub.user).await,
        ErrorCode::StorageNoSpace,
        "full",
    );
    hub.fake.set_volume_error("create_volume", None);
    assert_eq!(hub.deployer.tick_volumes().await.removed, 1);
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
        hub.until("the late tree to go", || async {
            hub.fake.volume(id).is_none()
        })
        .await;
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
    hub.until("the late tree to go", || async {
        hub.fake.volume(id).is_none()
    })
    .await;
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
    joined_long_ago(&hub).await;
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

    hub.clock.advance(2 * MINUTE);
    hub.until("the measure after the change", || async {
        row(&hub, raw.id).await.unwrap().measured_at == Some(hub.now())
    })
    .await;
    hub.clock.advance(2 * MINUTE);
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
    assert_eq!(said.reason, Some(ErrorCode::DeployInterrupted));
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
    // It is stored with the rebuild and with the deployment, whose readers
    // may not read the settings of the space.
    let said = format!("{refusal:?}");
    assert!(said.contains("mounts 1 volume, which"), "{said}");
    assert!(!said.contains("raw"), "{said}");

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
        assert_eq!(hub.deployer.tick_volumes().await.removed, 1);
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
        "a deployment of space `sales`",
    );
    hub.backend.hold_prepare(false);
    hub.finish(begun.id).await;
    next.deployer.mount(new, hub.user).await.unwrap();
}

/// The refusal of a second writer, for the test's galaxy.
async fn mounted_by(hub: &Hub, on: &Hub, volume: VolumeId, space: SpaceId) -> Result<()> {
    let new = asked(hub, volume, space, false).await;
    on.deployer.mount(new, hub.user).await.map(|_| ())
}

/// Ends the mount in the store alone, as another node would have it.
async fn ended_in_the_store(hub: &Hub, volume: VolumeId, space: SpaceId) {
    let revision = hub.reload(space).await.revision;
    hub.store
        .delete_mount(volume, space, revision, hub.now())
        .await
        .unwrap();
}

/// An instance of the space on the member `node-2`, by the space's number.
async fn placed(hub: &Hub, space: SpaceId) -> (NodeId, VersionId, i64) {
    placed_on(hub, "node-2", space).await
}

async fn placed_on(hub: &Hub, node: &str, space: SpaceId) -> (NodeId, VersionId, i64) {
    let wanted = hub.store.make_place(space).await.unwrap();
    let node = NodeId(node.into());
    let version = hub.reload(space).await.active_version_id.unwrap();
    let claim = PlaceClaim {
        node: node.clone(),
        space,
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
    };
    assert_eq!(hub.store.claim_place(&claim).await.unwrap(), Claimed::Yes);
    (node, version, wanted)
}

async fn former(hub: &Hub, volume: VolumeId) -> usize {
    hub.store.former_users(Some(volume)).await.unwrap().len()
}

/// A space whose instances cannot be replaced holds its own volume, and no
/// other: neither a writer nor a removal waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_is_stuck_holds_only_its_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let bob = hub.user("bob").await;
    let finance = galaxy_of(&hub, "finance", bob).await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let theirs = job(&hub, finance, "theirs").await;
    let raw = volume(&hub, galaxy, "raw").await;
    let ledger = volume(&hub, finance, "ledger").await;
    let old = volume(&hub, finance, "old").await;
    mount(&hub, raw.id, sales.id, false).await;
    hub.fake.set_behaviour(Behaviour::ExitsAtStart { code: 2 });
    let revision = hub.reload(sales.id).await.revision;
    let change = hub
        .deployer
        .unmount(raw.id, sales.id, revision, hub.user)
        .await
        .unwrap();
    hub.finish_change(&change.unwrap()).await;
    refused(
        mounted_by(&hub, &hub, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "space `sales`",
    );
    // Another volume, of a galaxy whose members do not know the space.
    mounted_by(&hub, &hub, ledger.id, theirs.id).await.unwrap();
    hub.deployer
        .delete_volume(old.id, old.revision, hub.user)
        .await
        .unwrap();
    hub.clock.advance(DAY + MINUTE);
    let report = hub.deployer.tick_volumes().await;
    assert_eq!((report.removed, report.waiting.len()), (1, 0), "{report:?}");
}

/// Until this node has carried out the change of a mount, a start may still
/// take the mounts of before, also when nothing runs now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_is_not_carried_out_holds_its_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    hub.dispatcher
        .stop_instance(sales.id, &ready(&hub, sales.id))
        .unwrap();
    hub.until("no instance", || async {
        hub.clock.advance(Duration::from_millis(500));
        let status = hub.dispatcher.status(sales.id).unwrap();
        status.instances.iter().all(|i| i.state.is_terminal())
    })
    .await;
    // The answer of the store does not come back, and the spec with the
    // mounts of now cannot be built.
    hub.store.arm("delete_mount", 1);
    hub.store.arm("version", 8);
    let revision = hub.reload(sales.id).await.revision;
    let lost = hub
        .deployer
        .unmount(raw.id, sales.id, revision, hub.user)
        .await;
    assert!(lost.is_err(), "{lost:?}");
    assert_eq!(former(&hub, raw.id).await, 1);
    refused(
        mounted_by(&hub, &hub, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "still under way",
    );
    let now = row(&hub, raw.id).await.unwrap();
    hub.deployer
        .delete_volume(raw.id, now.revision, hub.user)
        .await
        .unwrap();
    hub.clock.advance(DAY + MINUTE);
    let report = hub.deployer.tick_volumes().await;
    assert!(
        report.waiting.iter().any(|w| w.contains("under way")),
        "{report:?}"
    );
    hub.until("the volume to be removed", || async {
        hub.clock.advance(MINUTE);
        hub.deployer.tick_volumes().await.removed == 1
    })
    .await;
}

/// A move that is refused before it is stored leaves nothing behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_that_is_not_made_holds_no_volume() {
    let (hub, gown, galaxy) = hub_with(config()).await;
    let plain = hub.user("plain").await;
    let load = job(&hub, galaxy, "load").await;
    let next = job(&hub, galaxy, "next").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, load.id, false).await;
    hub.offer(load.id, plain, gown).await;
    hub.store.arm("galaxy_name", 1);
    let moved = hub.move_space(load.id, MoveTo::Offered(plain), plain).await;
    assert!(moved.is_err());
    ended_in_the_store(&hub, raw.id, load.id).await;
    mounted_by(&hub, &hub, raw.id, next.id).await.unwrap();
}

/// What another node still has of a space without an instance of it starts
/// nothing: a start there asks the store first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spec_without_an_instance_holds_no_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("a_spec_without_an_instance_holds_no_volume") {
        return;
    }
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let two = other_node(&hub, config()).await;
    two.deployer.number_specs();
    two.deployer.respec(sales.id).await;
    let status = two.dispatcher.status(sales.id).unwrap();
    assert_eq!((status.volumes.len(), status.instances.len()), (1, 0));
    unmount(&hub, raw.id, sales.id).await;
    mounted_by(&hub, &two, raw.id, load.id).await.unwrap();
    assert_eq!(former(&hub, raw.id).await, 0);
}

/// A change that no node goes on with counts for as long as a change may
/// take, and not for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_left_behind_holds_a_volume_for_its_time() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let load = job(&hub, galaxy, "load").await;
    let next = job(&hub, galaxy, "next").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, load.id, false).await;
    let left = Change {
        id: ChangeId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        space_id: load.id,
        user_id: hub.user,
        kind: ChangeKind::Settings,
        state: ChangeState::Pending,
        error_code: None,
        finished_at: None,
        note: None,
    };
    hub.store.insert_change(&left).await.unwrap();
    unmount(&hub, raw.id, load.id).await;
    refused(
        mounted_by(&hub, &hub, raw.id, next.id).await,
        ErrorCode::VolumeWriterTaken,
        "a change of space `load`",
    );
    hub.clock.advance(60 * MINUTE);
    mounted_by(&hub, &hub, raw.id, next.id).await.unwrap();
}

/// Another node is behind with a space that never had the volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_instance_of_another_space_holds_no_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("an_older_instance_of_another_space_holds_no_volume") {
        return;
    }
    hub.deployer.number_specs();
    joined_long_ago(&hub).await;
    let sales = service(&hub, galaxy, "sales").await;
    placed(&hub, sales.id).await;
    hub.deployer.restart(sales.id, hub.user).await.unwrap();
    hub.store.raise_wanted(sales.id, 0).await.unwrap();
    let raw = volume(&hub, galaxy, "raw").await;
    hub.deployer
        .delete_volume(raw.id, raw.revision, hub.user)
        .await
        .unwrap();
    hub.clock.advance(DAY + MINUTE);
    let report = hub.deployer.tick_volumes().await;
    assert_eq!(report.removed, 1, "{report:?}");
}

/// What a deleted space ran on another node is not known any more: its
/// volume waits for a set time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_space_holds_its_volume_for_a_time() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let load = job(&hub, galaxy, "load").await;
    let next = job(&hub, galaxy, "next").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, load.id, false).await;
    hub.deployer
        .delete_space(load.id, Some(hub.user))
        .await
        .unwrap();
    refused(
        mounted_by(&hub, &hub, raw.id, next.id).await,
        ErrorCode::VolumeWriterTaken,
        "a space that was deleted",
    );
    hub.clock.advance(59 * MINUTE);
    hub.deployer.tick_volumes().await;
    assert_eq!(former(&hub, raw.id).await, 1);
    hub.clock.advance(2 * MINUTE);
    // The look forgets it, asked or not.
    hub.deployer.tick_volumes().await;
    assert_eq!(former(&hub, raw.id).await, 0);
    mounted_by(&hub, &hub, raw.id, next.id).await.unwrap();
}

/// The same for a node that was declared gone: its places are not counted
/// any more, and its instances may run on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_declared_gone_holds_a_volume_for_a_time() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("a_node_declared_gone_holds_a_volume_for_a_time") {
        return;
    }
    hub.deployer.number_specs();
    joined_long_ago(&hub).await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    placed(&hub, sales.id).await;
    unmount(&hub, raw.id, sales.id).await;
    let now = hub.now();
    hub.on_the_database("DELETE FROM placement_entries").await;
    hub.on_the_database(&format!(
        "UPDATE nodes SET state = 'gone', ended_why = 'silent', ended_at = {now}, \
         cleaned_at = {now} WHERE id = 'node-2'"
    ))
    .await;
    refused(
        mounted_by(&hub, &hub, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "the node `node-2`",
    );
    hub.clock.advance(61 * MINUTE);
    mounted_by(&hub, &hub, raw.id, load.id).await.unwrap();
}

/// A space that left the galaxy still writes until its instances are gone,
/// and its name is not said to the galaxy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_that_left_is_waited_for() {
    let (hub, gown, galaxy) = hub_with(config()).await;
    if hub.postgres_only("a_space_that_left_is_waited_for") {
        return;
    }
    hub.deployer.number_specs();
    joined_long_ago(&hub).await;
    let plain = hub.user("plain").await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let (node, version, wanted) = placed(&hub, sales.id).await;
    hub.offer(sales.id, plain, gown).await;
    let to = MoveTo::Offered(plain);
    hub.move_space(sales.id, to, plain).await.unwrap();
    hub.until("this node's instance to be replaced", || async {
        hub.clock.advance(Duration::from_millis(500));
        let ready = hub.instances(sales.id, InstanceState::Ready);
        !ready.is_empty() && ready.iter().all(|i| mounts(&hub, i).is_empty())
    })
    .await;
    let error = mounted_by(&hub, &hub, raw.id, load.id).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::VolumeWriterTaken);
    assert!(error.message.contains("another node"), "{}", error.message);
    assert!(!error.message.contains("sales"), "{}", error.message);
    hub.store
        .release_place(&node, sales.id, version, wanted, None)
        .await
        .unwrap();
    // One that started since has a later number, and not the volume.
    let (_, _, later) = placed(&hub, sales.id).await;
    assert!(later > wanted);
    mounted_by(&hub, &hub, raw.id, load.id).await.unwrap();
}

/// Instances that are started for one user each do not keep the volume for
/// as long as the user's session is open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_own_instance_gives_the_volume_up() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let ada = hub.user("ada").await;
    let sales = hub.space("sales").await;
    let project = project("sales", "[session]\nidentity = \"start\"\n");
    hub.deploy(sales.id, &fastapi_files(&project, MAIN_PY))
        .await;
    hub.give(sales.id, galaxy).await;
    let raw = volume(&hub, galaxy, "raw").await;
    // By the change, and by what replaces the instances without one.
    for with_a_change in [true, false] {
        mount(&hub, raw.id, sales.id, false).await;
        let dispatcher = hub.dispatcher.clone();
        let session = tokio::spawn(async move {
            let request = Request {
                user: Some(ada),
                user_name: Some("ada".to_owned()),
                websocket: true,
                ..Request::held()
            };
            dispatcher.acquire(sales.id, request).await
        });
        hub.until("the user's instance", || async {
            hub.clock.advance(Duration::from_millis(500));
            session.is_finished()
        })
        .await;
        let Acquired::Granted(open) = session.await.unwrap() else {
            panic!("no session");
        };
        let old = open.instance().instance_id.clone();
        assert_eq!(mounts(&hub, &old).len(), 1);
        if with_a_change {
            unmount(&hub, raw.id, sales.id).await;
        } else {
            ended_in_the_store(&hub, raw.id, sales.id).await;
            hub.deployer.respec(sales.id).await;
        }
        hub.until("the instance to stop", || async {
            hub.stops().contains(&old)
        })
        .await;
        drop(open);
    }
}

/// A call that hangs costs the other volumes its time, once: no second one
/// is made for the same volume, and a removal stays `removing`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_hangs_does_not_stop_the_look() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let gone = volume(&hub, galaxy, "gone").await;
    let first = volume(&hub, galaxy, "first").await;
    let second = volume(&hub, galaxy, "second").await;
    hub.deployer
        .delete_volume(gone.id, gone.revision, hub.user)
        .await
        .unwrap();
    hub.clock.advance(DAY + MINUTE);
    for held in [gone.id, first.id] {
        hub.backend.hold_volume(held, true);
    }
    let looked = |what: &'static str| {
        let deployer = hub.deployer.clone();
        let hub = &hub;
        async move {
            let looking = tokio::spawn(async move { deployer.tick_volumes().await });
            hub.until(what, || async {
                hub.clock.advance(Duration::from_secs(10));
                looking.is_finished()
            })
            .await;
            looking.await.unwrap()
        }
    };
    let report = looked("the look to go on").await;
    assert_eq!((report.removed, report.measured), (0, 1), "{report:?}");
    assert_eq!(report.errors.len(), 2, "{report:?}");
    let state = || async { row(&hub, gone.id).await.map(|v| v.state) };
    assert_eq!(state().await, Some(VolumeState::Removing));
    hub.clock.advance(10 * MINUTE);
    looked("the next look").await;
    for held in [gone.id, first.id] {
        assert_eq!(hub.backend.volume_calls(held), 1);
    }
    assert!(hub.backend.volume_calls(second.id) > 1);
    for held in [gone.id, first.id] {
        hub.backend.hold_volume(held, false);
    }
    hub.until("both to be looked after", || async {
        hub.clock.advance(MINUTE);
        hub.deployer.tick_volumes().await;
        let measured = row(&hub, first.id).await.unwrap().measured_at;
        state().await.is_none() && measured.is_some()
    })
    .await;
}

/// The lease goes to another node in the middle of a look: nothing more is
/// begun.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_ends_with_its_lease() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let first = volume(&hub, galaxy, "first").await;
    let second = volume(&hub, galaxy, "second").await;
    hub.backend.hold_volume(first.id, true);
    let deployer = hub.deployer.clone();
    let looking = tokio::spawn(async move { deployer.tick_volumes().await });
    hub.until("the first measure", || async {
        hub.backend.volume_calls(first.id) == 1
    })
    .await;
    hub.on_the_database("DELETE FROM leases WHERE name = 'volumes'")
        .await;
    // The lease is renewed by the time of the computer.
    tokio::time::sleep(Duration::from_secs(12)).await;
    hub.backend.hold_volume(first.id, false);
    let report = looking.await.unwrap();
    assert!(report.stopped, "{report:?}");
    assert_eq!(hub.backend.volume_calls(second.id), 0);
}

/// One look that fails does not end the looks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_looks_go_on_after_an_error() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let raw = volume(&hub, galaxy, "raw").await;
    hub.store.arm("volumes_in", 2);
    hub.store.arm("former_users", 1);
    hub.deployer.start_volumes();
    hub.until("a measure", || async {
        hub.clock.advance(MINUTE);
        hub.backend.volume_calls(raw.id) > 0
    })
    .await;
    assert_eq!(hub.store.fired("volumes_in"), 2);
}

/// Another process may have set another quota: what this one set counts for
/// an hour, and only for the row it was set from.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_hard_quota_heals() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let raw = volume(&hub, galaxy, "raw").await;
    let right = Some((10 * MIB, true));
    let spoil = || async {
        Backend::resize_volume(&hub.fake, raw.id, 3 * MIB, true)
            .await
            .unwrap();
    };
    hub.deployer.tick_volumes().await;
    spoil().await;
    hub.deployer.tick_volumes().await;
    assert_eq!(hub.fake.volume(raw.id), Some((3 * MIB, true)));
    hub.clock.advance(61 * MINUTE);
    hub.deployer.tick_volumes().await;
    assert_eq!(hub.fake.volume(raw.id), right, "after an hour");
    // Changed twice by another node, to the same number.
    spoil().await;
    hub.on_the_database("UPDATE galaxy_volumes SET revision = revision + 2")
        .await;
    hub.deployer.tick_volumes().await;
    assert_eq!(hub.fake.volume(raw.id), right, "after a change");
}

/// Two changes at once, of two nodes: the one stored last is in force.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_quota_stored_last_is_in_force() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let raw = volume(&hub, galaxy, "raw").await;
    let two = other_node(&hub, config()).await;
    let to = |quota| VolumeChange {
        quota: Some(quota),
        ..VolumeChange::default()
    };
    hub.backend.hold_volume(raw.id, true);
    let (deployer, user) = (hub.deployer.clone(), hub.user);
    let one = tokio::spawn(async move {
        deployer
            .resize_volume(raw.id, raw.revision, to(5 * MIB), user)
            .await
    });
    hub.until("the first to be set", || async {
        hub.backend.volume_calls(raw.id) == 1
    })
    .await;
    let is = row(&hub, raw.id).await.unwrap();
    // Stored, and lost before it was set.
    two.store
        .resize_volume(raw.id, is.revision, 7 * MIB, None, hub.now())
        .await
        .unwrap();
    hub.backend.hold_volume(raw.id, false);
    one.await.unwrap().unwrap();
    assert_eq!(hub.fake.volume(raw.id), Some((7 * MIB, true)));
}

/// A removal that waits or fails for longer than a day is said once, with
/// its reason, whichever node looks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_that_does_not_come_is_said_once() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let load = job(&hub, galaxy, "load").await;
    hub.deployer.start_runner();
    let used = volume(&hub, galaxy, "used").await;
    let broken = volume(&hub, galaxy, "broken").await;
    mount(&hub, used.id, load.id, false).await;
    let run = going_run(&hub, load.id).await;
    unmount(&hub, used.id, load.id).await;
    for volume in [&used, &broken] {
        let now = row(&hub, volume.id).await.unwrap();
        hub.deployer
            .delete_volume(volume.id, now.revision, hub.user)
            .await
            .unwrap();
    }
    let error = Error::new(ErrorCode::DeployInterrupted, "the disk does not answer");
    hub.fake.set_volume_error("remove_volume", Some(error));
    let said = || hub.events.kinds("volume.removal_delayed").len();
    hub.clock.advance(DAY + MINUTE);
    hub.deployer.tick_volumes().await;
    hub.clock.advance(DAY - 2 * MINUTE);
    hub.deployer.tick_volumes().await;
    assert_eq!(said(), 0);
    hub.clock.advance(3 * MINUTE);
    for _ in 0..2 {
        hub.deployer.tick_volumes().await;
    }
    assert_eq!(said(), 2);
    let all = hub.events.all();
    let of = |volume: &Volume| {
        let mut found = all.iter().filter(|e| {
            e.kind == "volume.removal_delayed" && e.detail["volume"]["id"] == volume.id.to_string()
        });
        found.next().unwrap()
    };
    assert_eq!(of(&used).reason, Some(ErrorCode::VolumeInUse));
    let why = of(&used).detail["message"].as_str().unwrap().to_owned();
    assert!(why.contains(&run.id.to_string()), "{why}");
    assert_eq!(of(&broken).reason, Some(ErrorCode::DeployInterrupted));
    // The next process says it with the same id, and the store keeps one.
    let two = other_node(&hub, config()).await;
    two.deployer.tick_volumes().await;
    let again = two.events.last("volume.removal_delayed").unwrap();
    assert!(all.iter().any(|e| e.id == again.id));
    end_run(&hub, &run).await;
}

/// A deletion and a restoration are said although the caller went away, and
/// although the answer of the store was lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_event_is_lost_with_its_caller() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let raw = volume(&hub, galaxy, "raw").await;
    for (at, held) in [
        ("volume.deleted", "delete_volume"),
        ("volume.restored", "restore_volume"),
    ] {
        let revision = row(&hub, raw.id).await.unwrap().revision;
        let (deployer, user) = (hub.deployer.clone(), hub.user);
        hub.store.hold(held, 1);
        let asking = tokio::spawn(async move {
            if held == "delete_volume" {
                deployer.delete_volume(raw.id, revision, user).await
            } else {
                deployer.restore_volume(raw.id, revision, user).await
            }
        });
        hub.until("the write", || async { hub.store.held(held) == 1 })
            .await;
        asking.abort();
        assert!(asking.await.is_err());
        hub.store.let_go(held);
        hub.until(at, || async { hub.events.kinds(at).len() == 1 })
            .await;
    }
    let revision = row(&hub, raw.id).await.unwrap().revision;
    hub.store.arm("delete_volume", 1);
    let deleted = hub.deployer.delete_volume(raw.id, revision, hub.user).await;
    let deleted = deleted.unwrap();
    hub.store.arm("restore_volume", 1);
    hub.deployer
        .restore_volume(raw.id, deleted.revision, hub.user)
        .await
        .unwrap();
    for kind in ["volume.deleted", "volume.restored"] {
        assert_eq!(hub.events.kinds(kind).len(), 2, "{kind}");
    }
    // A creation that failed, whose end was stored and not answered.
    let broken = Error::new(ErrorCode::DeployInterrupted, "no answer");
    hub.fake.set_volume_error("create_volume", Some(broken));
    hub.store.arm("step_volume", 1);
    let failed = hub
        .deployer
        .create_volume(new_volume(galaxy, "logs"), hub.user)
        .await;
    assert!(failed.is_err());
    let said = hub.events.last("volume.create_failed").unwrap();
    assert_eq!(said.reason, Some(ErrorCode::DeployInterrupted));
}

/// The first deployment is under way when the mount ends: it has read the
/// mounts of before, and its instance is replaced when it has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_that_ends_during_the_first_deployment_is_ended() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = hub.space("sales").await;
    hub.give(sales.id, galaxy).await;
    hub.store
        .record_space_backend(sales.id, DEFAULT)
        .await
        .unwrap();
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    hub.fake.push_behaviour(Behaviour::ReadyAfterProbes(3));
    let project = project("sales", "");
    let begun = hub.begin(sales.id, &fastapi_files(&project, MAIN_PY)).await;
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
    assert!(change.is_none());
    hub.finish_as_time_passes(begun.id).await;
    hub.until("an instance without the volume", || async {
        hub.clock.advance(Duration::from_millis(500));
        let ready = hub.instances(sales.id, InstanceState::Ready);
        !ready.is_empty() && ready.iter().all(|i| mounts(&hub, i).is_empty())
    })
    .await;
}

/// A copy to another database starts the numbers of the places again: a
/// place of now is no unit of before, and what ran before is waited for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_copy_the_places_of_now_hold_no_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let one_node = hub.postgres_only("the part with another node");
    hub.deployer.number_specs();
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    unmount(&hub, raw.id, sales.id).await;
    hub.on_the_database("UPDATE space_placement SET wanted = 0")
        .await;
    // What a copy makes of the rows it takes along.
    let (max, now) = (i64::MAX, hub.now());
    hub.on_the_database(&format!(
        "UPDATE volume_former_users SET wanted = {max}, ended_at = {now}"
    ))
    .await;
    if !one_node {
        joined_long_ago(&hub).await;
        placed(&hub, sales.id).await;
    }
    refused(
        mounted_by(&hub, &hub, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "more minutes",
    );
    hub.clock.advance(61 * MINUTE);
    mounted_by(&hub, &hub, raw.id, load.id).await.unwrap();
}

/// With numbers, the instances of this node hold the volume until they are
/// replaced, whether or not the change goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_that_is_not_replaced_holds_its_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    hub.deployer.number_specs();
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    hub.fake.set_behaviour(Behaviour::ExitsAtStart { code: 2 });
    let revision = hub.reload(sales.id).await.revision;
    let change = hub
        .deployer
        .unmount(raw.id, sales.id, revision, hub.user)
        .await
        .unwrap();
    hub.finish_change(&change.unwrap()).await;
    refused(
        mounted_by(&hub, &hub, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "instances of space `sales`",
    );
}

/// Who only read it holds no writer back, and a removal all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_former_reader_holds_a_removal_only() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let load = job(&hub, galaxy, "load").await;
    let next = job(&hub, galaxy, "next").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, load.id, true).await;
    hub.clock.advance(DAY);
    hub.deployer
        .delete_space(load.id, Some(hub.user))
        .await
        .unwrap();
    mounted_by(&hub, &hub, raw.id, next.id).await.unwrap();
    ended_in_the_store(&hub, raw.id, next.id).await;
    let deleted = hub.store.volume(raw.id).await.unwrap().unwrap();
    let until = hub.now();
    hub.store
        .delete_volume(raw.id, deleted.revision, until, until)
        .await
        .unwrap();
    let report = hub.deployer.tick_volumes().await;
    assert_eq!((report.removed, report.waiting.len()), (0, 1), "{report:?}");
}

/// A space that only reads from now on is no writer once its instances of
/// before are gone, although those of now have the volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_of_now_holds_no_writer_back() {
    let (hub, _, galaxy) = hub_with(config()).await;
    hub.deployer.number_specs();
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let old = ready(&hub, sales.id);
    mount(&hub, raw.id, sales.id, true).await;
    hub.until("the writer to stop", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.stops().contains(&old)
    })
    .await;
    assert_eq!(mounts(&hub, &ready(&hub, sales.id)).len(), 1);
    mounted_by(&hub, &hub, raw.id, load.id).await.unwrap();
}

/// The member `id` of the name `name`, in the place of `earlier` when its
/// process stopped a moment ago.
async fn rejoined(hub: &Hub, id: &str, name: &str, earlier: Option<&str>) {
    use openseat_store::model::{HostMark, JoinRule, Joined, NewMember, Release};
    let member = NewMember {
        id: NodeId(id.to_owned()),
        name: name.to_owned(),
        release: Release {
            text: "test".to_owned(),
            serial: openseat_types::release::SERIAL,
        },
        platform: "test".to_owned(),
        fingerprints: Default::default(),
        host: HostMark {
            boot_id: "test".to_owned(),
            lock_dev: 0,
            lock_ino: 0,
            pid: std::process::id(),
            process_started: 0,
        },
        proof: "test".to_owned(),
    };
    let rule = JoinRule {
        node_timeout: Duration::from_secs(30),
        succeeds: earlier.map(|id| NodeId(id.to_owned())),
    };
    let joined = hub.store.join_member(&member, &rule).await.unwrap();
    assert!(matches!(joined, Joined::Member(_)), "{joined:?}");
    let now = hub.now();
    hub.on_the_database(&format!(
        "UPDATE nodes SET state = 'active', created_at = {now} WHERE id = '{id}'"
    ))
    .await;
    // The database's clock is not the one of the tests.
    hub.on_the_database(&format!(
        "UPDATE nodes SET created_at = {now} - 1 WHERE created_at >= {now} AND id <> '{id}'"
    ))
    .await;
}

/// The Hub of the member `id`.
fn as_member(hub: &Hub, id: &str) -> Hub {
    let mut config = config();
    config.node_id = id.into();
    config.one_member = !matches!(&*hub.host.at, StoreAt::Postgres(_));
    let next = Hub::on(hub.host.clone(), config);
    next.deployer.number_specs();
    next
}

/// Everything of the member `node-2` in the store is over, as after its
/// cleaning; it ended as `why` a moment ago.
async fn ended(hub: &Hub, state: &str, why: &str) {
    let now = hub.now();
    hub.on_the_database("DELETE FROM placement_entries").await;
    hub.on_the_database(&format!(
        "UPDATE nodes SET state = '{state}', ended_why = '{why}', ended_at = {now}, \
         created_at = {now} - 1000, cleaned_at = {now} WHERE id = 'node-2'"
    ))
    .await;
}

async fn stopped(hub: &Hub, on: &Hub, space: SpaceId, instance: &InstanceId) {
    on.dispatcher.stop_instance(space, instance).unwrap();
    hub.until("the instance to stop", || async {
        hub.clock.advance(Duration::from_millis(500));
        let status = on.dispatcher.status(space).unwrap();
        status.instances.iter().all(|i| i.state.is_terminal())
    })
    .await;
}

/// A restart of a node: its new process adopts the instance of before
/// without a place, and only it knows that the instance still drains.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_restarted_is_waited_for() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("a_node_that_restarted_is_waited_for") {
        return;
    }
    hub.deployer.number_specs();
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let old = ready(&hub, sales.id);
    let me = hub.deployer.node_id();
    let claim = PlaceClaim {
        node: NodeId(me.clone()),
        space: sales.id,
        version: hub.reload(sales.id).await.active_version_id.unwrap(),
        wanted: hub.store.make_place(sales.id).await.unwrap(),
        limits: PlaceLimits {
            min: 0,
            max: 5,
            one: false,
        },
        reason: ClaimReason::Demand,
        user: None,
        short_for_ms: 0,
    };
    assert_eq!(hub.store.claim_place(&claim).await.unwrap(), Claimed::Yes);
    // The process ends before it has replaced the instance.
    ended_in_the_store(&hub, raw.id, sales.id).await;
    let two = other_node(&hub, config()).await;
    two.deployer.number_specs();
    rejoined(&hub, "node-1b", "node-1", Some(&me)).await;
    let next = as_member(&hub, "node-1b");
    let specs = next.deployer.wanted_specs().await.unwrap();
    let adopted = next.dispatcher.adopt(specs.wanted).await.unwrap();
    assert_eq!(adopted.draining, std::slice::from_ref(&old));
    // The comparison of the places: the instance has none.
    let node = NodeId("node-1b".into());
    hub.store
        .set_own_entries(&node, &[], &openseat_types::ports::Unseen::default())
        .await
        .unwrap();
    refused(
        mounted_by(&hub, &two, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "`node-1`",
    );
    refused(
        mounted_by(&hub, &next, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "instances of space `sales`",
    );
    stopped(&hub, &next, sales.id, &old).await;
    refused(
        mounted_by(&hub, &two, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "`node-1`",
    );
    // The node itself knows.
    mounted_by(&hub, &next, raw.id, load.id).await.unwrap();
}

/// A node that comes back just before its hour is over drains its
/// instances from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_comes_back_late_has_its_own_hour() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("a_node_that_comes_back_late_has_its_own_hour") {
        return;
    }
    hub.deployer.number_specs();
    joined_long_ago(&hub).await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    unmount(&hub, raw.id, sales.id).await;
    ended(&hub, "gone", "silent").await;
    hub.clock.advance(50 * MINUTE);
    rejoined(&hub, "node-2b", "node-2", None).await;
    hub.clock.advance(59 * MINUTE);
    refused(
        mounted_by(&hub, &hub, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "`node-2`",
    );
    hub.clock.advance(2 * MINUTE);
    mounted_by(&hub, &hub, raw.id, load.id).await.unwrap();
}

/// A node that stopped and left its instances running is waited for until
/// it has been back for an hour, and for a day at most.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_left_instances_running_is_waited_for() {
    for comes_back in ["for good", "for a moment", "never"] {
        let (hub, _, galaxy) = hub_with(config()).await;
        if hub.postgres_only("a_node_that_left_instances_running_is_waited_for") {
            return;
        }
        hub.deployer.number_specs();
        joined_long_ago(&hub).await;
        let sales = service(&hub, galaxy, "sales").await;
        let load = job(&hub, galaxy, "load").await;
        let raw = volume(&hub, galaxy, "raw").await;
        mount(&hub, raw.id, sales.id, false).await;
        unmount(&hub, raw.id, sales.id).await;
        ended(&hub, "left", "stopped_running").await;
        hub.clock.advance(2 * 60 * MINUTE);
        let waits = || async {
            refused(
                mounted_by(&hub, &hub, raw.id, load.id).await,
                ErrorCode::VolumeWriterTaken,
                "`node-2`",
            );
        };
        waits().await;
        if comes_back == "for a moment" {
            rejoined(&hub, "node-2b", "node-2", None).await;
            hub.clock.advance(10 * MINUTE);
            let now = hub.now();
            hub.on_the_database(&format!(
                "UPDATE nodes SET state = 'left', ended_why = 'stopped', ended_at = {now} \
                 WHERE id = 'node-2b'"
            ))
            .await;
            hub.clock.advance(DAY - 131 * MINUTE);
            waits().await;
            hub.clock.advance(2 * MINUTE);
        } else if comes_back == "for good" {
            rejoined(&hub, "node-2b", "node-2", None).await;
            hub.clock.advance(59 * MINUTE);
            waits().await;
            hub.clock.advance(2 * MINUTE);
        } else {
            hub.clock.advance(DAY - 121 * MINUTE);
            waits().await;
            hub.clock.advance(2 * MINUTE);
        }
        mounted_by(&hub, &hub, raw.id, load.id).await.unwrap();
    }
}

/// After a start this node does not know what it runs until its backend has
/// listed the instances and each has a spec.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn instances_that_are_held_hold_their_volume() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let old = ready(&hub, sales.id);
    ended_in_the_store(&hub, raw.id, sales.id).await;
    let waits = |on: &Hub| {
        let (on, hub) = (on.deployer.clone(), &hub);
        async move {
            let new = asked(hub, raw.id, load.id, false).await;
            refused(
                on.mount(new, hub.user).await.map(|_| ()),
                ErrorCode::VolumeWriterTaken,
                "space `sales`",
            );
        }
    };
    // The spec of the space cannot be read.
    let next = Hub::on(hub.host.clone(), config());
    let report = next.dispatcher.adopt_with(Vec::new(), vec![sales.id]).await;
    assert_eq!(report.unwrap().kept, std::slice::from_ref(&old));
    waits(&next).await;
    // The backend does not answer.
    let next = Hub::on(hub.host.clone(), config());
    let specs = next.deployer.wanted_specs().await.unwrap();
    hub.fake
        .fail_list(Some(Error::new(ErrorCode::StorageNoSpace, "no answer")));
    let report = next.dispatcher.adopt(specs.wanted).await.unwrap();
    assert_eq!(report.held.len(), 1);
    waits(&next).await;
    hub.fake.fail_list(None);
    let report = next.dispatcher.adopt_held().await;
    assert_eq!(report.draining, std::slice::from_ref(&old));
    waits(&next).await;
    stopped(&hub, &next, sales.id, &old).await;
    mounted_by(&hub, &next, raw.id, load.id).await.unwrap();
}

struct Judge(NodeId);

impl MemberView for Judge {
    fn id(&self) -> NodeId {
        self.0.clone()
    }
    fn beats_on_time(&self, _: i64) -> bool {
        true
    }
    fn can_work(&self) -> bool {
        true
    }
}

/// The janitor declares a node gone, and cleans after it, while its places
/// are being read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_declared_gone_during_the_question_is_seen() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("a_node_declared_gone_during_the_question_is_seen") {
        return;
    }
    hub.deployer.number_specs();
    joined_long_ago(&hub).await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    placed(&hub, sales.id).await;
    unmount(&hub, raw.id, sales.id).await;
    tokio::time::sleep(Duration::from_millis(1700)).await;

    hub.store.hold("entries_of", 1);
    let new = asked(&hub, raw.id, load.id, false).await;
    let (deployer, user) = (hub.deployer.clone(), hub.user);
    let asking = tokio::spawn(async move { deployer.mount(new, user).await.map(|_| ()) });
    hub.until("the question", || async {
        hub.store.held("entries_of") == 1
    })
    .await;
    let view: std::sync::Arc<dyn MemberView> =
        std::sync::Arc::new(Judge(NodeId(hub.deployer.node_id())));
    let times = Times {
        node_timeout: Duration::from_millis(1500),
        run_grace: Duration::from_secs(120),
    };
    let mut janitor = Janitor::with_clock(
        &hub.deployer,
        &view,
        times,
        std::sync::Arc::new(|| Duration::from_secs(10_000)),
    );
    let report = janitor.pass().await;
    assert_eq!(report.cleaned.len(), 1, "{report:?}");
    hub.store.let_go("entries_of");
    refused(
        asking.await.unwrap(),
        ErrorCode::VolumeWriterTaken,
        "`node-2`",
    );
    assert_eq!(former(&hub, raw.id).await, 1);
}

/// The space mounted the volume again and gave it up again while it was
/// being asked about: what was found is of the mount of before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_end_during_the_question_is_seen() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let load = job(&hub, galaxy, "load").await;
    let next = job(&hub, galaxy, "next").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, load.id, false).await;
    ended_in_the_store(&hub, raw.id, load.id).await;
    hub.store.hold("forget_former_user", 1);
    let new = asked(&hub, raw.id, next.id, false).await;
    let (deployer, user) = (hub.deployer.clone(), hub.user);
    let asking = tokio::spawn(async move { deployer.mount(new, user).await.map(|_| ()) });
    hub.until("the question", || async {
        hub.store.held("forget_former_user") == 1
    })
    .await;
    hub.clock.advance(MINUTE);
    mount(&hub, raw.id, load.id, false).await;
    ended_in_the_store(&hub, raw.id, load.id).await;
    hub.store.let_go("forget_former_user");
    refused(
        asking.await.unwrap(),
        ErrorCode::VolumeWriterTaken,
        "space `load`",
    );
    assert_eq!(former(&hub, raw.id).await, 1);
    // Asked again, nothing is left.
    mounted_by(&hub, &hub, raw.id, next.id).await.unwrap();
}

/// Another node ended the mount while this one deployed: the version has
/// the spec without the volume already, and the user's instance of before
/// has the volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_own_instance_goes_after_an_unmount_during_a_deployment() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let ada = hub.user("ada").await;
    let sales = hub.space("sales").await;
    let project = project("sales", "[session]\nidentity = \"start\"\n");
    hub.deploy(sales.id, &fastapi_files(&project, MAIN_PY))
        .await;
    hub.give(sales.id, galaxy).await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let dispatcher = hub.dispatcher.clone();
    let session = tokio::spawn(async move {
        let request = Request {
            user: Some(ada),
            user_name: Some("ada".to_owned()),
            websocket: true,
            ..Request::held()
        };
        dispatcher.acquire(sales.id, request).await
    });
    hub.until("the user's instance", || async {
        hub.clock.advance(Duration::from_millis(500));
        session.is_finished()
    })
    .await;
    let Acquired::Granted(open) = session.await.unwrap() else {
        panic!("no session");
    };
    let old = open.instance().instance_id.clone();
    hub.backend.hold_prepare(true);
    let changed = format!("{UV_LOCK}\n# another\n");
    let files = [
        ("openseat.toml", project.as_str()),
        ("main.py", MAIN_PY),
        ("uv.lock", changed.as_str()),
    ];
    let begun = hub.begin(sales.id, &files).await;
    ended_in_the_store(&hub, raw.id, sales.id).await;
    hub.backend.hold_prepare(false);
    hub.finish_as_time_passes(begun.id).await;
    assert!(!hub.stops().contains(&old), "the session is open");
    hub.deployer.respec(sales.id).await;
    hub.until("the instance to stop", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.stops().contains(&old)
    })
    .await;
    drop(open);
}

/// A look ends in time to look for removals again, and the volumes that kept
/// it waiting are last in the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_does_not_wait_for_every_call_that_hangs() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let mut all = Vec::new();
    for name in ["a", "b", "c", "d", "e"] {
        all.push(volume(&hub, galaxy, name).await);
    }
    all.sort_by_key(|v| v.id);
    for held in &all[..4] {
        hub.backend.hold_volume(held.id, true);
    }
    let deployer = hub.deployer.clone();
    let looking = tokio::spawn(async move { deployer.tick_volumes().await });
    let begun = hub.now();
    hub.until("the look to end", || async {
        hub.clock.advance(Duration::from_secs(10));
        looking.is_finished()
    })
    .await;
    let report = looking.await.unwrap();
    assert_eq!((report.errors.len(), report.measured), (3, 0), "{report:?}");
    assert!(hub.now() - begun < 40 * 60_000, "it took too long");
    // The calls end without an answer, and the next ones hang as well.
    let why = Error::new(ErrorCode::VolumeUnsupported, "it does not answer");
    hub.fake.set_volume_error("measure_volume", Some(why));
    for held in &all[..4] {
        hub.backend.hold_volume(held.id, false);
    }
    hub.until("the calls to end", || async {
        let calls = hub.fake.calls();
        let ended = calls
            .iter()
            .filter(|c| matches!(c, Call::MeasureVolume { .. }));
        ended.count() == 3
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    hub.fake.set_volume_error("measure_volume", None);
    for held in &all[..3] {
        hub.backend.hold_volume(held.id, true);
    }
    // The ones that nothing kept waiting are first now.
    let deployer = hub.deployer.clone();
    let looking = tokio::spawn(async move { deployer.tick_volumes().await });
    hub.until("the next look to end", || async {
        hub.clock.advance(Duration::from_secs(10));
        looking.is_finished()
    })
    .await;
    let report = looking.await.unwrap();
    assert_eq!((report.errors.len(), report.measured), (3, 2), "{report:?}");
    for held in &all[..3] {
        assert_eq!(hub.backend.volume_calls(held.id), 2);
        hub.backend.hold_volume(held.id, false);
    }
}

/// A removal that becomes due while volumes are measured does not wait for
/// all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_comes_between_the_measures() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let mut all = Vec::new();
    for name in ["a", "b", "c"] {
        all.push(volume(&hub, galaxy, name).await);
    }
    all.sort_by_key(|v| v.id);
    let [first, second, due] = &all[..] else {
        panic!("three volumes");
    };
    for held in [first, second] {
        hub.backend.hold_volume(held.id, true);
    }
    let deployer = hub.deployer.clone();
    let looking = tokio::spawn(async move { deployer.tick_volumes().await });
    hub.until("the first measure", || async {
        hub.backend.volume_calls(first.id) == 1
    })
    .await;
    let is = row(&hub, due.id).await.unwrap();
    let now = hub.now();
    hub.store
        .delete_volume(due.id, is.revision, now, now)
        .await
        .unwrap();
    hub.backend.hold_volume(first.id, false);
    hub.until("the removal", || async {
        row(&hub, due.id).await.is_none()
    })
    .await;
    hub.backend.hold_volume(second.id, false);
    let report = looking.await.unwrap();
    assert_eq!((report.removed, report.measured), (1, 2), "{report:?}");
}

/// A former mount that cannot be asked about keeps no other one waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_former_mount_that_fails_does_not_stop_the_rest() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let load = job(&hub, galaxy, "load").await;
    let mut volumes = Vec::new();
    for name in ["a", "b", "c"] {
        let raw = volume(&hub, galaxy, name).await;
        mount(&hub, raw.id, load.id, false).await;
        ended_in_the_store(&hub, raw.id, load.id).await;
        volumes.push(raw);
    }
    hub.store.arm("entries_of", 1);
    let report = hub.deployer.tick_volumes().await;
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert_eq!(hub.store.former_users(None).await.unwrap().len(), 1);
}

/// Why a backend has no volumes or quotas can name directories of the host.
/// Who makes a volume is told whom to ask.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backends_reason_stays_with_the_administrator() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let raw = volume(&hub, galaxy, "raw").await;
    let secret = "/a/secret/directory is not there";
    let told = |answer: Error, code| {
        assert_eq!(answer.code, code);
        assert!(!answer.message.contains("secret"), "{}", answer.message);
        for part in ["administrator", "`openseat-hub check`"] {
            assert!(answer.message.contains(part), "{}", answer.message);
        }
    };
    let make = || async {
        let new = new_volume(galaxy, "next");
        hub.deployer.create_volume(new, hub.user).await.unwrap_err()
    };
    for (volumes, code) in [
        (false, ErrorCode::VolumeUnsupported),
        (true, ErrorCode::VolumeQuotaUnavailable),
    ] {
        hub.fake.set_volume_support(VolumeSupport {
            volumes,
            hard_quota: false,
            reason: Some(secret.to_owned()),
        });
        told(make().await, code);
    }
    // The backend finds out only when it is asked for the work.
    hub.fake.set_volume_support(VolumeSupport {
        volumes: true,
        hard_quota: true,
        reason: None,
    });
    for code in [
        ErrorCode::VolumeUnsupported,
        ErrorCode::VolumeQuotaUnavailable,
    ] {
        let why = Error::new(code, secret);
        hub.fake
            .set_volume_error("create_volume", Some(why.clone()));
        told(make().await, code);
        let said = hub.events.last("volume.create_failed").unwrap();
        assert!(!said.detail.to_string().contains("secret"), "{said:?}");
        assert_eq!(hub.deployer.tick_volumes().await.removed, 1);
        hub.fake.set_volume_error("measure_volume", Some(why));
        let answer = hub.deployer.measure_volume(raw.id).await;
        told(answer.unwrap_err(), code);
        hub.clock.advance(2 * MINUTE);
    }
    let why = Error::new(ErrorCode::VolumeUnsupported, secret);
    hub.fake.set_volume_error("resize_volume", Some(why));
    let change = VolumeChange {
        quota: Some(20 * MIB),
        ..VolumeChange::default()
    };
    let revision = row(&hub, raw.id).await.unwrap().revision;
    let (_, warnings) = hub
        .deployer
        .resize_volume(raw.id, revision, change, hub.user)
        .await
        .unwrap();
    assert!(warnings[0].contains("administrator"), "{warnings:?}");
    assert!(!warnings[0].contains("secret"), "{warnings:?}");
}

/// A file system that does not answer says nothing of what a volume holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_measure_that_nobody_could_make_changes_nothing() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let raw = volume(&hub, galaxy, "raw").await;
    hub.fake.set_volume_use(raw.id, holding(MIB));
    hub.deployer.measure_volume(raw.id).await.unwrap();
    let before = row(&hub, raw.id).await.unwrap();
    let why = Error::new(ErrorCode::VolumeUnsupported, "it does not answer");
    hub.fake.set_volume_error("measure_volume", Some(why));
    hub.clock.advance(DAY);
    let report = hub.deployer.tick_volumes().await;
    assert_eq!((report.errors.len(), report.measured), (1, 0), "{report:?}");
    assert_eq!(row(&hub, raw.id).await.unwrap(), before);
    // It is looked at again as soon as it answers.
    hub.fake.set_volume_error("measure_volume", None);
    assert_eq!(hub.deployer.tick_volumes().await.measured, 1);
}

/// On some backends one walk through a volume runs at a time: a removal that
/// had to give way is tried again while the look goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_that_was_busy_is_tried_again_soon() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let due = volume(&hub, galaxy, "due").await;
    let other = volume(&hub, galaxy, "other").await;
    let now = hub.now();
    hub.store
        .delete_volume(due.id, due.revision, now, now)
        .await
        .unwrap();
    hub.fake.busy_volume("remove_volume", 1);
    let report = hub.deployer.tick_volumes().await;
    assert_eq!((report.removed, report.measured), (1, 1), "{report:?}");
    // With nothing else to do it waits for the next look.
    let now = hub.now();
    let other = row(&hub, other.id).await.unwrap();
    hub.store
        .delete_volume(other.id, other.revision, now, now)
        .await
        .unwrap();
    hub.fake.busy_volume("remove_volume", 1);
    let report = hub.deployer.tick_volumes().await;
    assert_eq!((report.removed, report.waiting.len()), (0, 1));
    assert_eq!(hub.deployer.tick_volumes().await.removed, 1);
}

/// Somebody who changes a volume again and again has it walked through once,
/// and what was found is held against each quota.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_is_not_measured_again_and_again() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let raw = volume(&hub, galaxy, "raw").await;
    hub.fake.set_volume_use(raw.id, holding(15 * MIB));
    let walks = || {
        let calls = hub.fake.calls();
        let walks = calls
            .iter()
            .filter(|c| matches!(c, Call::MeasureVolume { .. }));
        walks.count()
    };
    let resize = |quota: u64| {
        let (hub, id) = (&hub, raw.id);
        async move {
            let change = VolumeChange {
                quota: Some(quota * MIB),
                ..VolumeChange::default()
            };
            let revision = row(hub, id).await.unwrap().revision;
            let resized = hub.deployer.resize_volume(id, revision, change, hub.user);
            resized.await.unwrap().0.state
        }
    };
    assert_eq!(resize(20).await, VolumeState::Ready);
    assert_eq!(resize(12).await, VolumeState::OverQuota);
    assert_eq!(resize(21).await, VolumeState::Ready);
    hub.deployer.measure_volume(raw.id).await.unwrap();
    assert_eq!(walks(), 1);
    // After a while it is worth another look, which the changes asked for.
    hub.clock.advance(2 * MINUTE);
    hub.until("the measure after the changes", || async {
        row(&hub, raw.id).await.unwrap().measured_at == Some(hub.now())
    })
    .await;
    hub.deployer.measure_volume(raw.id).await.unwrap();
    assert_eq!(walks(), 2);

    // While one is going none is begun beside it.
    hub.clock.advance(2 * MINUTE);
    hub.backend.hold_volume(raw.id, true);
    let calls = hub.backend.volume_calls(raw.id);
    let deployer = hub.deployer.clone();
    let first = tokio::spawn(async move { deployer.measure_volume(raw.id).await });
    hub.until("the measure", || async {
        hub.backend.volume_calls(raw.id) == calls + 1
    })
    .await;
    let second = hub.deployer.measure_volume(raw.id);
    let second = tokio::time::timeout(Duration::from_secs(10), second).await;
    refused(
        second.expect("a second walk was begun"),
        ErrorCode::DeployInProgress,
        "is being measured",
    );
    // It took five minutes and failed: that stands for one.
    let broken = Error::new(ErrorCode::DeployInterrupted, "no answer");
    hub.fake.set_volume_error("measure_volume", Some(broken));
    hub.clock.advance(5 * MINUTE);
    hub.backend.hold_volume(raw.id, false);
    assert!(first.await.unwrap().is_err());
    hub.fake.set_volume_error("measure_volume", None);
    assert!(hub.deployer.measure_volume(raw.id).await.is_err());
    assert_eq!(hub.backend.volume_calls(raw.id), calls + 1);
    hub.clock.advance(Duration::from_secs(61));
    hub.backend.hold_volume(raw.id, true);
    let deployer = hub.deployer.clone();
    let first = tokio::spawn(async move { deployer.measure_volume(raw.id).await });
    hub.until("the next measure", || async {
        hub.backend.volume_calls(raw.id) == calls + 2
    })
    .await;
    let calls = calls + 1;
    // What a walk of five minutes found stands for as long.
    hub.clock.advance(5 * MINUTE);
    hub.backend.hold_volume(raw.id, false);
    first.await.unwrap().unwrap();
    hub.clock.advance(4 * MINUTE);
    hub.deployer.measure_volume(raw.id).await.unwrap();
    assert_eq!(hub.backend.volume_calls(raw.id), calls + 1);
    hub.clock.advance(2 * MINUTE);
    hub.deployer.measure_volume(raw.id).await.unwrap();
    assert_eq!(hub.backend.volume_calls(raw.id), calls + 2);
}

/// What a volume holds is known of the moment its measure began, also when
/// somebody else is told of it later; and a change of the quota has it measured
/// again as soon as that may be, without a look.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_measure_is_of_the_moment_it_began() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let raw = volume(&hub, galaxy, "raw").await;
    hub.fake.set_volume_use(raw.id, holding(4 * MIB));
    let begun = hub.now();
    hub.backend.hold_volume(raw.id, true);
    let calls = hub.backend.volume_calls(raw.id);
    let deployer = hub.deployer.clone();
    let first = tokio::spawn(async move { deployer.measure_volume(raw.id).await });
    hub.until("the measure", || async {
        hub.backend.volume_calls(raw.id) == calls + 1
    })
    .await;
    hub.clock.advance(Duration::from_secs(20));
    hub.backend.hold_volume(raw.id, false);
    first.await.unwrap().unwrap();
    let now = row(&hub, raw.id).await.unwrap();
    assert_eq!(
        now.measured_at,
        Some(begun),
        "what came later may be missed"
    );

    hub.fake.set_volume_use(raw.id, holding(30 * MIB));
    hub.clock.advance(Duration::from_secs(30));
    for quota in [20, 3] {
        assert_eq!(measures(&hub), 1);
        let (changed, _) = resized(&hub, raw.id, quota).await;
        let over = quota == 3;
        assert_eq!(changed.state == VolumeState::OverQuota, over, "{changed:?}");
        assert_eq!(changed.used_bytes, Some(4 << 20));
        assert_eq!(changed.measured_at, Some(begun));
        assert_eq!(changed.updated_at, hub.now());
    }
    hub.clock.advance(Duration::from_secs(29));
    hub.breathe().await;
    assert_eq!(measures(&hub), 1, "the backend is spared for a while");
    hub.clock.advance(Duration::from_secs(1));
    hub.until("the measure after the change", || async {
        row(&hub, raw.id).await.unwrap().used_bytes == Some(30 << 20)
    })
    .await;
    let now = row(&hub, raw.id).await.unwrap();
    assert_eq!(now.measured_at, Some(hub.now()));
    hub.clock.advance(5 * MINUTE);
    hub.breathe().await;
    assert_eq!(measures(&hub), 2, "two changes, and one measure after them");
}

/// What this node found a while ago does not take the place of what another
/// one found since, by clocks that may differ; the state is that of the newest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_measure_does_not_replace_a_newer_one() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let raw = volume(&hub, galaxy, "raw").await;
    hub.fake.set_volume_use(raw.id, holding(4 * MIB));
    hub.deployer.measure_volume(raw.id).await.unwrap();
    hub.clock.advance(Duration::from_secs(10));
    hub.fake.set_volume_use(raw.id, holding(30 * MIB));
    let other = other_node(&hub, measuring()).await;
    other.deployer.measure_volume(raw.id).await.unwrap();
    let newest = row(&hub, raw.id).await.unwrap();
    assert_eq!(
        (newest.used_bytes, newest.measured_at),
        (Some(30 << 20), Some(hub.now()))
    );
    let (changed, _) = resized(&hub, raw.id, 20).await;
    assert_eq!(changed.used_bytes, newest.used_bytes);
    assert_eq!(changed.measured_at, newest.measured_at);
    assert_eq!(changed.state, VolumeState::OverQuota);

    // The clock of the node that measured last is behind this one's by a
    // little, and its row looks older than what this node keeps.
    let stored = async |at: i64| {
        hub.on_the_database(&format!(
            "UPDATE galaxy_volumes SET used_bytes = 7, measured_at = {at}"
        ))
        .await;
    };
    stored(hub.now() - 40_000).await;
    hub.deployer.measure_volume(raw.id).await.unwrap();
    let kept = row(&hub, raw.id).await.unwrap();
    assert_eq!(kept.used_bytes, Some(7));

    // A walk made now counts, although the clock of the other was ahead; and
    // a time that no clock can have is not believed.
    for ahead in [30_000, 3_600_000] {
        hub.clock.advance(2 * MINUTE);
        hub.until("the measure after the change", || async {
            row(&hub, raw.id).await.unwrap().used_bytes == Some(30 << 20)
        })
        .await;
        hub.clock.advance(2 * MINUTE);
        stored(hub.now() + ahead).await;
        hub.deployer.measure_volume(raw.id).await.unwrap();
        let now = row(&hub, raw.id).await.unwrap();
        assert_eq!(now.used_bytes, Some(30 << 20), "{ahead}");
        assert_eq!(now.measured_at, Some(hub.now()), "{ahead}");
    }
}

/// A removal may have to wait for its turn on the backend and then walk
/// twice: a regular one is not taken for one that hangs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_removal_is_waited_for() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let remove = |name: &'static str, minutes: u32| {
        let hub = &hub;
        async move {
            let due = volume(hub, galaxy, name).await;
            let now = hub.now();
            hub.store
                .delete_volume(due.id, due.revision, now, now)
                .await
                .unwrap();
            hub.backend.hold_volume(due.id, true);
            let deployer = hub.deployer.clone();
            let looking = tokio::spawn(async move { deployer.tick_volumes().await });
            hub.until("the removal", || async {
                hub.backend.volume_calls(due.id) == 1
            })
            .await;
            for _ in 0..minutes * 6 {
                hub.clock.advance(Duration::from_secs(10));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            hub.backend.hold_volume(due.id, false);
            looking.await.unwrap()
        }
    };
    let report = remove("long", 16).await;
    assert_eq!((report.removed, report.errors.len()), (1, 0), "{report:?}");
    let report = remove("hangs", 21).await;
    assert_eq!((report.removed, report.errors.len()), (0, 1), "{report:?}");
}

/// Volumes that each take long, and none that hangs: the look ends all the
/// same, and the next one goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_ends_after_its_time() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    no_hard_quota(&hub);
    let mut all = Vec::new();
    for name in ["a", "b", "c", "d", "e"] {
        all.push(volume(&hub, galaxy, name).await);
    }
    all.sort_by_key(|v| v.id);
    for held in &all[..4] {
        hub.backend.hold_volume(held.id, true);
    }
    let deployer = hub.deployer.clone();
    let looking = tokio::spawn(async move { deployer.tick_volumes().await });
    for held in &all[..4] {
        hub.until("the measure", || async {
            hub.backend.volume_calls(held.id) == 1
        })
        .await;
        hub.clock.advance(9 * MINUTE);
        hub.backend.hold_volume(held.id, false);
    }
    let report = looking.await.unwrap();
    assert_eq!((report.errors.len(), report.measured), (0, 4), "{report:?}");
    // It begins with the one that had no turn, though others are due again.
    hub.deployer.tick_volumes().await;
    let measured = |c: &Call| match c {
        Call::MeasureVolume { volume } => Some(*volume),
        _ => None,
    };
    let order: Vec<_> = hub.fake.calls().iter().filter_map(measured).collect();
    assert_eq!(order[4], all[4].id);
}

/// A node whose Hub starts again knows its own units once it has adopted
/// them: no volume waits for the time after a start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_does_not_wait_for_its_own_earlier_start() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let old = ready(&hub, sales.id);
    let postgres = matches!(&*hub.host.at, StoreAt::Postgres(_));
    if !postgres {
        rejoined(&hub, "node-1", "node-1", None).await;
    }
    placed_on(&hub, "node-1", sales.id).await;
    ended_in_the_store(&hub, raw.id, sales.id).await;
    let now = hub.now();
    let ended_at = |state: &str, why: &str, at: i64| {
        format!(
            "UPDATE nodes SET state = '{state}', ended_why = '{why}', ended_at = {at} \
             WHERE id = 'node-1'"
        )
    };
    let earlier = |state: &str, why: &str| ended_at(state, why, now);
    // The member of before, a place of it that nobody has cleaned, and the
    // member of now.
    let two = if postgres {
        Some(other_node(&hub, config()).await)
    } else {
        None
    };
    // A join deletes a member that ended a day ago, by the database's clock,
    // which is years ahead of the one of the tests.
    let later = now + 100 * 365 * 24 * 60 * 60_000;
    hub.on_the_database(&ended_at("left", "stopped_running", later))
        .await;
    rejoined(&hub, "node-1b", "node-1", None).await;
    hub.on_the_database(&earlier("left", "stopped_running"))
        .await;
    assert!(hub.store.members().await.unwrap().iter().any(|(m, _)| {
        m.id.0 == "node-1" && m.ended_why == Some(openseat_store::model::EndedWhy::StoppedRunning)
    }));
    let next = as_member(&hub, "node-1b");
    let specs = next.deployer.wanted_specs().await.unwrap();
    let adopted = next.dispatcher.adopt(specs.wanted).await.unwrap();
    assert_eq!(adopted.draining, std::slice::from_ref(&old));
    refused(
        mounted_by(&hub, &next, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "instances of space `sales`",
    );
    stopped(&hub, &next, sales.id, &old).await;
    if let Some(two) = &two {
        // Another node cannot know it, however the member ended.
        for (state, why) in [("gone", "silent"), ("left", "stopped_running")] {
            hub.on_the_database(&earlier(state, why)).await;
            refused(
                mounted_by(&hub, two, raw.id, load.id).await,
                ErrorCode::VolumeWriterTaken,
                "`node-1`",
            );
        }
        // An earlier member of another name is another node.
        let ended = |why: &str| {
            format!(
                "UPDATE nodes SET state = 'left', ended_why = '{why}', ended_at = {now}, \
                 created_at = created_at - 60000 WHERE id = 'node-2'"
            )
        };
        hub.on_the_database(&ended("stopped_running")).await;
        refused(
            mounted_by(&hub, &next, raw.id, load.id).await,
            ErrorCode::VolumeWriterTaken,
            "`node-2`",
        );
        hub.on_the_database(&ended("stopped")).await;
    }
    mounted_by(&hub, &next, raw.id, load.id).await.unwrap();
}

/// A new host with the name of a node that was cut off is another node: the
/// old one may still write. On SQLite one node has the database.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_host_of_the_name_waits_for_the_old_one() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let postgres = matches!(&*hub.host.at, StoreAt::Postgres(_));
    if !postgres {
        rejoined(&hub, "node-1", "node-1", None).await;
    }
    let far = hub.now() + 100 * 365 * 24 * 60 * 60_000;
    hub.on_the_database(&format!(
        "UPDATE nodes SET state = 'gone', ended_why = 'silent', ended_at = {far} \
         WHERE id = 'node-1'"
    ))
    .await;
    rejoined(&hub, "node-1b", "node-1", None).await;
    let next = as_member(&hub, "node-1b");
    for (n, (state, why, placed)) in [
        ("gone", "silent", false),
        ("left", "stopped_running", false),
        ("left", "stopped_running", true),
    ]
    .into_iter()
    .enumerate()
    {
        let sales = service(&hub, galaxy, &format!("sales-{n}")).await;
        let load = job(&hub, galaxy, &format!("load-{n}")).await;
        let raw = volume(&hub, galaxy, &format!("raw-{n}")).await;
        mount(&hub, raw.id, sales.id, false).await;
        if placed {
            hub.on_the_database(
                "UPDATE nodes SET name = 'old', state = 'active', ended_why = NULL, ended_at = NULL \
                 WHERE id = 'node-1'",
            )
            .await;
            placed_on(&hub, "node-1", sales.id).await;
        }
        ended_in_the_store(&hub, raw.id, sales.id).await;
        let now = hub.now();
        let old = |[boot, dev, ino]: [&str; 3]| {
            format!(
                "UPDATE nodes SET name = 'node-1', state = '{state}', ended_why = '{why}', ended_at = {now}, \
                 created_at = {now} - 7200000, boot_id = '{boot}', lock_dev = '{dev}', \
                 lock_ino = '{ino}' WHERE id = 'node-1'"
            )
        };
        let boot = |id: &str| format!("UPDATE nodes SET boot_id = '{id}' WHERE id = 'node-1b'");
        if postgres {
            for (mark, own) in [
                (["test", "0", "0"], "other"),
                (["", "0", "0"], ""),
                (["test", "7", "0"], "test"),
                (["test", "0", "7"], "test"),
            ] {
                hub.on_the_database(&old(mark)).await;
                hub.on_the_database(&boot(own)).await;
                refused(
                    mounted_by(&hub, &next, raw.id, load.id).await,
                    ErrorCode::VolumeWriterTaken,
                    "`node-1`",
                );
            }
            // The same host knows what it runs.
            hub.on_the_database(&old(["test", "0", "0"])).await;
            hub.on_the_database(&boot("test")).await;
        } else {
            hub.on_the_database(&old(["test", "0", "7"])).await;
        }
        mounted_by(&hub, &next, raw.id, load.id).await.unwrap();
    }
}

/// A node waits for another one, and not for the name it has itself: a
/// member of its own name that came after it is another process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_waits_for_a_later_member_of_its_name() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("a_node_waits_for_a_later_member_of_its_name") {
        return;
    }
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    unmount(&hub, raw.id, sales.id).await;
    joined_long_ago(&hub).await;
    ended(&hub, "gone", "silent").await;
    let now = hub.now();
    hub.on_the_database(&format!(
        "UPDATE nodes SET name = 'node-1', created_at = {now} + 5 WHERE id = 'node-2'"
    ))
    .await;
    hub.on_the_database(&format!(
        "UPDATE nodes SET created_at = {now} WHERE id = 'node-1'"
    ))
    .await;
    refused(
        mounted_by(&hub, &hub, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "`node-1`",
    );
}

/// The writers are no longer shared, while another space that wrote unmounts
/// between the question and the write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writers_are_not_parted_while_a_former_one_may_write() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let mut new = new_volume(galaxy, "raw");
    new.shared_writers = true;
    let raw = hub.deployer.create_volume(new, hub.user).await.unwrap();
    mount(&hub, raw.id, load.id, false).await;
    hub.store.hold("set_shared_writers", 1);
    let off = VolumeChange {
        shared_writers: Some(false),
        ..VolumeChange::default()
    };
    let (deployer, user) = (hub.deployer.clone(), hub.user);
    let asking = tokio::spawn(async move {
        deployer
            .resize_volume(raw.id, raw.revision, off, user)
            .await
    });
    hub.until("the write", || async {
        hub.store.held("set_shared_writers") == 1
    })
    .await;
    mount(&hub, raw.id, sales.id, false).await;
    ended_in_the_store(&hub, raw.id, sales.id).await;
    hub.store.let_go("set_shared_writers");
    refused(
        asking.await.unwrap(),
        ErrorCode::VolumeInUse,
        "space `sales`",
    );
    let before = row(&hub, raw.id).await.unwrap();
    assert!(before.shared_writers);
    // Refused as a whole: the quota is not changed either.
    let both = VolumeChange {
        quota: Some(20 << 20),
        shared_writers: Some(false),
    };
    let answer = hub
        .deployer
        .resize_volume(raw.id, before.revision, both, hub.user)
        .await;
    refused(answer, ErrorCode::VolumeInUse, "space `sales`");
    assert_eq!(row(&hub, raw.id).await, Some(before));
}

/// A creation that fails does not wait until what was made is removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_creation_that_fails_is_answered_at_once() {
    let (hub, _, galaxy) = hub_with(measuring()).await;
    for (n, code) in [
        ErrorCode::StorageNoSpace,
        // Tried again with a measured quota when the tree is soon gone.
        ErrorCode::VolumeQuotaUnavailable,
    ]
    .into_iter()
    .enumerate()
    {
        hub.fake.hold_volume_creations(true);
        let (deployer, user) = (hub.deployer.clone(), hub.user);
        let new = new_volume(galaxy, "raw");
        let creating = tokio::spawn(async move { deployer.create_volume(new, user).await });
        hub.until("the creation", || async {
            count(&hub, |c| matches!(c, Call::CreateVolume { .. })) == n + 1
        })
        .await;
        let id = hub.store.volumes_of(galaxy).await.unwrap()[0].id;
        hub.backend.hold_volume(id, true);
        let error = Error::new(code, "it cannot");
        hub.fake.set_volume_error("create_volume", Some(error));
        hub.fake.hold_volume_creations(false);
        let begun = hub.now();
        hub.until("the answer", || async {
            if n == 1 {
                hub.clock.advance(Duration::from_secs(1));
            }
            creating.is_finished()
        })
        .await;
        assert!(hub.now() - begun < 30_000);
        refused(
            creating.await.unwrap(),
            code,
            "what was made of it is removed",
        );
        assert_eq!(row(&hub, id).await.unwrap().state, VolumeState::Removing);
        assert_eq!(hub.events.kinds("volume.create_failed").len(), n + 1);
        // The look removes it, and no call is made beside another.
        if n == 1 {
            tokio::time::timeout(Duration::from_secs(20), hub.deployer.tick_volumes())
                .await
                .expect("the look waits for a removal of its own");
            assert_eq!(hub.backend.volume_calls(id), 1);
        }
        hub.backend.hold_volume(id, false);
        hub.until("the removal", || async {
            hub.deployer.tick_volumes().await;
            row(&hub, id).await.is_none()
        })
        .await;
        hub.fake.set_volume_error("create_volume", None);
    }
}

/// The event of a removal that waits says for which node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_removal_names_the_node_it_waits_for() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("a_late_removal_names_the_node_it_waits_for") {
        return;
    }
    joined_long_ago(&hub).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    unmount(&hub, raw.id, sales.id).await;
    let revision = row(&hub, raw.id).await.unwrap().revision;
    hub.deployer
        .delete_volume(raw.id, revision, hub.user)
        .await
        .unwrap();
    hub.clock.advance(DAY + 60 * MINUTE);
    ended(&hub, "left", "stopped_running").await;
    hub.clock.advance(DAY - 30 * MINUTE);
    let report = hub.deployer.tick_volumes().await;
    assert_eq!((report.removed, report.waiting.len()), (0, 1), "{report:?}");
    let said = hub.events.last("volume.removal_delayed").unwrap();
    assert_eq!(said.reason, Some(ErrorCode::VolumeInUse));
    let why = said.detail["message"].as_str().unwrap();
    assert!(why.contains("the node `node-2` stopped"), "{why}");
}

/// Whether a node was here before is not always known: the database was
/// copied, or its earlier member ended more than a day ago. So every node
/// that has just joined counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_counts_for_its_first_hour() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("a_node_counts_for_its_first_hour") {
        return;
    }
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    unmount(&hub, raw.id, sales.id).await;
    // The copy was made two hours ago.
    let (max, then) = (i64::MAX, hub.now() - 120 * 60_000);
    hub.on_the_database(&format!(
        "UPDATE volume_former_users SET wanted = {max}, ended_at = {then}"
    ))
    .await;
    rejoined(&hub, "node-2", "node-2", None).await;
    hub.clock.advance(59 * MINUTE);
    refused(
        mounted_by(&hub, &hub, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "`node-2`",
    );
    hub.clock.advance(2 * MINUTE);
    mounted_by(&hub, &hub, raw.id, load.id).await.unwrap();
}

/// A node says with its heartbeat that it may run what no place shows, such
/// as the instances of a backend that has not answered since its start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_may_run_something_unseen_is_waited_for() {
    let (hub, _, galaxy) = hub_with(config()).await;
    if hub.postgres_only("a_node_that_may_run_something_unseen_is_waited_for") {
        return;
    }
    joined_long_ago(&hub).await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    unmount(&hub, raw.id, sales.id).await;
    let says = |text: &'static str| {
        let hub = &hub;
        async move {
            hub.on_the_database("DELETE FROM node_beats WHERE node_id = 'node-2'")
                .await;
            hub.on_the_database(&format!(
                "INSERT INTO node_beats (node_id, beat_at, published) VALUES ('node-2', 1, {text})"
            ))
            .await;
        }
    };
    says("'{\"can_start\":true,\"unseen\":true}'").await;
    for _ in 0..2 {
        refused(
            mounted_by(&hub, &hub, raw.id, load.id).await,
            ErrorCode::VolumeWriterTaken,
            "the node `node-2` says",
        );
        hub.clock.advance(3 * 60 * MINUTE);
    }
    // An older node says nothing of it.
    says("'{\"can_start\":true}'").await;
    mounted_by(&hub, &hub, raw.id, load.id).await.unwrap();
}

/// Until its first adoption has ended a node does not know what it runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_has_not_adopted_yet_knows_nothing() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let load = job(&hub, galaxy, "load").await;
    let raw = volume(&hub, galaxy, "raw").await;
    mount(&hub, raw.id, sales.id, false).await;
    let old = ready(&hub, sales.id);
    ended_in_the_store(&hub, raw.id, sales.id).await;
    let next = Hub::starting(hub.host.clone(), config());
    refused(
        mounted_by(&hub, &next, raw.id, load.id).await,
        ErrorCode::VolumeWriterTaken,
        "before its start",
    );
    let specs = next.deployer.wanted_specs().await.unwrap();
    next.dispatcher.adopt(specs.wanted).await.unwrap();
    stopped(&hub, &next, sales.id, &old).await;
    mounted_by(&hub, &next, raw.id, load.id).await.unwrap();
}

/// The answer of the store to a mount is lost, and the write is kept: it is
/// asked once, and the mount is there once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_whose_answer_is_lost_is_stored_once() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let sales = service(&hub, galaxy, "sales").await;
    let raw = volume(&hub, galaxy, "raw").await;
    let asked = hub.store.calls("put_mount");
    hub.store.arm("put_mount", 1);
    refused(
        mounted_by(&hub, &hub, raw.id, sales.id).await,
        ErrorCode::StorageDatabaseUnavailable,
        "",
    );
    assert_eq!(hub.store.fired("put_mount"), 1);
    assert_eq!(hub.store.calls("put_mount"), asked + 1);
    let mounts = hub.store.mounts_of_volume(raw.id).await.unwrap();
    assert_eq!(mounts.len(), 1, "{mounts:?}");
}

/// The quota is stored and the writers are refused: the error says what was
/// made, for who tells a person of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_made_in_part_says_so() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let raw = volume(&hub, galaxy, "raw").await;
    let both = VolumeChange {
        quota: Some(20 << 20),
        shared_writers: Some(true),
    };
    let alone = VolumeChange {
        quota: None,
        ..both
    };
    for (change, made) in [(alone, None), (both, Some(true))] {
        hub.store.arm_conflict("set_shared_writers", 1);
        let now = row(&hub, raw.id).await.unwrap();
        // The fault keeps its write: the volume is as before for the next.
        let error = hub
            .deployer
            .resize_volume(raw.id, now.revision, change, hub.user)
            .await
            .unwrap_err();
        let detail = error
            .detail
            .as_ref()
            .and_then(|d| d["quota_made"].as_bool());
        assert_eq!(detail, made, "{error:?}");
        let now = row(&hub, raw.id).await.unwrap();
        let off = VolumeChange {
            quota: None,
            shared_writers: Some(false),
        };
        let done = hub
            .deployer
            .resize_volume(raw.id, now.revision, off, hub.user);
        done.await.unwrap();
    }
    assert_eq!(row(&hub, raw.id).await.unwrap().quota_bytes, 20 << 20);
}

/// A creation that failed says that nothing was made beside what its error
/// says already.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_creation_keeps_the_detail_of_its_error() {
    let (hub, _, galaxy) = hub_with(config()).await;
    for (own, want) in [
        (
            json!({ "place": "the pool" }),
            json!({ "place": "the pool", "made": false }),
        ),
        // One that can hold no more is as it was.
        (json!("full"), json!("full")),
    ] {
        let error = Error::new(ErrorCode::StorageNoSpace, "it cannot").with_detail(own);
        hub.fake.set_volume_error("create_volume", Some(error));
        let new = new_volume(galaxy, "raw");
        let failed = hub.deployer.create_volume(new, hub.user).await.unwrap_err();
        assert_eq!(failed.detail, Some(want), "{failed:?}");
        hub.until("the name to be free", || async {
            hub.deployer.tick_volumes().await;
            hub.store.volumes_of(galaxy).await.unwrap().is_empty()
        })
        .await;
    }
}

/// The quota is stored and not yet in force, and then the writers are
/// refused: the error says both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_made_in_part_says_that_its_quota_is_not_in_force() {
    let (hub, _, galaxy) = hub_with(config()).await;
    let raw = volume(&hub, galaxy, "raw").await;
    let error = Error::new(ErrorCode::InstanceLost, "no answer");
    hub.fake.set_volume_error("resize_volume", Some(error));
    hub.store.arm_conflict("set_shared_writers", 1);
    let both = VolumeChange {
        quota: Some(20 << 20),
        shared_writers: Some(true),
    };
    let resized = hub
        .deployer
        .resize_volume(raw.id, raw.revision, both, hub.user);
    let said = resized.await.unwrap_err().message;
    assert!(said.contains("and not the writers"), "{said}");
    assert!(said.contains("not in force yet"), "{said}");
}
