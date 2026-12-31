//! The volumes of galaxies and the spaces that mount them (§5 of the design
//! of galaxies, GX-23, GX-24, GX-29, GX-30, GX-67, GX-68).

use super::{T0, galaxy, galaxy_member, move_events, space, user};
use crate::model::{
    CHANGE_RUNS_AT_MOST_MS, ChangeKind, ChangeState, FormerUser, Galaxy, Millis, MountEnd, MoveTo,
    Owner, Principal, QuotaMethod, Space, SpaceOffer, User, VOLUME_BEFORE_A_BACKEND,
    VOLUME_OF_ANOTHER_GALAXY, VOLUME_ON_ANOTHER_BACKEND, Volume, VolumeMountRow, VolumeState,
    VolumeStep,
};
use crate::repo::{Store, StoreError, StoreResult};
use openseat_types::api::rebuilds::{RebuildSpaceState, RebuildState};
use openseat_types::event::Event;
use openseat_types::id::{GalaxyId, SpaceId, VolumeId};
use std::sync::atomic::{AtomicU32, Ordering};

/// When the hold of a volume that is deleted here is over.
const HELD: Millis = T0 + 1000;

/// That a tree was made, with a group and a project no volume had before.
pub(crate) fn made() -> VolumeStep {
    static NEXT: AtomicU32 = AtomicU32::new(100_000);
    let id = Some(NEXT.fetch_add(1, Ordering::Relaxed));
    VolumeStep::Made {
        group_id: id,
        project_id: id,
    }
}

/// The backends of these cases, by name and kind.
const BACKENDS: [(&str, &str); 4] = [
    ("local", "process"),
    ("units", "systemd"),
    ("gpu", "podman"),
    ("other", "podman"),
];

/// A galaxy with room for `volumes` volumes of `quota` bytes together, the
/// account that owns it, and the backends.
pub(crate) async fn storage<S: Store>(
    store: &S,
    name: &str,
    volumes: u32,
    quota: u64,
) -> (User, Galaxy) {
    let owner = user(&format!("{name}-owner"));
    store.insert_user(&owner).await.unwrap();
    let mut made = galaxy(name);
    made.bounds.max_volumes = volumes;
    made.bounds.volume_quota = quota;
    let member = galaxy_member(&made, Principal::User(owner.id), "owner");
    store.insert_galaxy(&made, &member, 99).await.unwrap();
    let backends = BACKENDS.map(|(name, kind)| (name.to_owned(), kind.to_owned()));
    assert_eq!(store.sync_backends(&backends, T0).await.unwrap(), []);
    (owner, made)
}

/// A new volume of the galaxy, of the kind `systemd` and a measured quota.
pub(crate) fn volume(of: &Galaxy, name: &str, quota: i64) -> Volume {
    Volume {
        id: VolumeId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        galaxy_id: of.id,
        name: name.to_owned(),
        kind: "systemd".to_owned(),
        backend: None,
        quota_bytes: quota,
        method: QuotaMethod::Measured,
        shared_writers: false,
        state: VolumeState::Creating,
        group_id: None,
        project_id: None,
        used_bytes: None,
        unshared_files: None,
        measured_at: None,
        delete_after: None,
    }
}

/// A volume that is stored and `ready`.
pub(crate) async fn ready<S: Store>(store: &S, new: &Volume) -> Volume {
    store.insert_volume(new, None).await.unwrap();
    store
        .step_volume(new.id, VolumeState::Creating, made(), T0)
        .await
        .unwrap()
}

/// A space of the galaxy on `backend`, as stored.
pub(crate) async fn space_on<S: Store>(
    store: &S,
    of: &Galaxy,
    owner: &User,
    name: &str,
    backend: &str,
) -> Space {
    let mut made = space(name, owner);
    made.owner = Owner::Galaxy(of.id);
    store.insert_space_in_galaxy(&made, owner.id).await.unwrap();
    store.record_space_backend(made.id, backend).await.unwrap();
    store.space(made.id).await.unwrap().unwrap()
}

pub(crate) fn mount(volume: VolumeId, space: SpaceId, read_only: bool) -> VolumeMountRow {
    VolumeMountRow {
        volume_id: volume,
        space_id: space,
        created_at: T0 + 5,
        updated_at: T0 + 5,
        revision: 1,
        path: "/mnt/shared".to_owned(),
        read_only,
    }
}

/// Mounts at the space's revision now.
async fn put<S: Store>(store: &S, mount: &VolumeMountRow) -> StoreResult<Space> {
    let is = store.space(mount.space_id).await?.unwrap().revision;
    store.put_mount(mount, is).await
}

/// Whether the volume stands where the case left it: nothing was written.
async fn unchanged<S: Store>(store: &S, volume: &Volume) {
    assert_eq!(
        store.volume(volume.id).await.unwrap().as_ref(),
        Some(volume)
    );
}

/// A volume that was brought to `state` as the Hub does it.
async fn in_state<S: Store>(store: &S, of: &Galaxy, name: &str, state: VolumeState) -> Volume {
    let new = volume(of, name, 10);
    if state == VolumeState::Creating {
        store.insert_volume(&new, None).await.unwrap();
        return new;
    }
    let made = ready(store, &new).await;
    let id = made.id;
    let measured = |used| VolumeStep::Measured {
        used_bytes: Some(used),
        unshared_files: Some(0),
        at: T0,
        replaces: i64::MAX,
    };
    let deleted = || async {
        store
            .delete_volume(id, made.revision, HELD, T0)
            .await
            .unwrap()
    };
    match state {
        VolumeState::Ready => made,
        VolumeState::OverQuota => store
            .step_volume(id, VolumeState::Ready, measured(11), T0)
            .await
            .unwrap(),
        VolumeState::Deleting => deleted().await,
        VolumeState::Removing => {
            deleted().await;
            store
                .step_volume(id, VolumeState::Deleting, VolumeStep::Remove, HELD)
                .await
                .unwrap()
        }
        _ => unreachable!("not a case"),
    }
}

/// Every step from every state goes where the figure of §5 says, and is
/// refused everywhere else; the state that was read decides too.
pub async fn a_volume_goes_only_through_its_states<S: Store>(store: &S) {
    use VolumeState::{Creating, Deleting, OverQuota, Ready, Removing};
    let (_, analytics) = storage(store, "analytics", 100, 10_000).await;
    let states = [Creating, Ready, OverQuota, Deleting, Removing];
    let measured = |used| VolumeStep::Measured {
        used_bytes: used,
        unshared_files: Some(3),
        at: T0,
        replaces: i64::MAX,
    };
    // Each step, with where it leads from each state it has: a state, or no
    // row.
    type Leads = &'static [(VolumeState, Option<VolumeState>)];
    let mut n = 0;
    for state in states {
        let steps: [(VolumeStep, Leads); 7] = [
            (made(), &[(Creating, Some(Ready))]),
            (VolumeStep::Abandoned, &[(Creating, Some(Removing))]),
            (
                measured(Some(10)),
                &[(Ready, Some(Ready)), (OverQuota, Some(Ready))],
            ),
            (
                measured(Some(11)),
                &[(Ready, Some(OverQuota)), (OverQuota, Some(OverQuota))],
            ),
            (
                measured(None),
                &[(Ready, Some(OverQuota)), (OverQuota, Some(OverQuota))],
            ),
            (VolumeStep::Remove, &[(Deleting, Some(Removing))]),
            (VolumeStep::Removed, &[(Removing, None)]),
        ];
        for (step, leads) in steps {
            n += 1;
            let at = in_state(store, &analytics, &format!("v{n}"), state).await;
            assert_eq!(at.state, state);
            unchanged(store, &at).await;
            // From a state it is not in.
            for other in states.into_iter().filter(|s| *s != state) {
                assert_eq!(
                    store.step_volume(at.id, other, step, HELD + 5).await,
                    Err(StoreError::Conflict),
                    "{step:?} of a volume that is {state:?}, not {other:?}"
                );
            }
            unchanged(store, &at).await;
            let answer = store.step_volume(at.id, state, step, HELD + 5).await;
            match leads.iter().find(|(from, _)| *from == state) {
                None => {
                    assert_eq!(answer, Err(StoreError::Conflict), "{step:?} from {state:?}");
                    unchanged(store, &at).await;
                }
                Some((_, None)) => {
                    assert_eq!(answer.unwrap(), at, "{step:?} from {state:?}");
                    assert_eq!(store.volume(at.id).await.unwrap(), None);
                }
                Some((_, Some(to))) => {
                    let after = answer.unwrap();
                    assert_eq!(after.state, *to, "{step:?} from {state:?}");
                    let raised = i64::from(*to != state);
                    assert_eq!(after.revision, at.revision + raised);
                    if let VolumeStep::Measured { used_bytes, .. } = step {
                        let used = used_bytes.map(|used| i64::try_from(used).unwrap());
                        assert_eq!((after.used_bytes, after.unshared_files), (used, Some(3)));
                        assert_eq!(after.measured_at, Some(T0));
                    }
                    unchanged(store, &after).await;
                }
            }
        }
    }
}

/// A measure is of the moment it names, whenever it is stored. It replaces the
/// stored one up to the time it names, to the millisecond; one that stays is
/// what the state is by, of the quota of now.
pub async fn a_newer_measure_of_a_volume_stays<S: Store>(store: &S) {
    let (_, analytics) = storage(store, "analytics", 9, 1000).await;
    let new = ready(store, &volume(&analytics, "data", 10)).await;
    let measured = |used, at, replaces| VolumeStep::Measured {
        used_bytes: used,
        unshared_files: used,
        at,
        replaces,
    };
    let step = |state, step| store.step_volume(new.id, state, step, HELD);
    // The first one replaces nothing.
    let first = step(VolumeState::Ready, measured(Some(5), T0 + 9, 0)).await;
    let first = first.unwrap();
    let want = Volume {
        used_bytes: Some(5),
        unshared_files: Some(5),
        measured_at: Some(T0 + 9),
        ..new.clone()
    };
    assert_eq!(first, want);
    for used in [Some(50), None] {
        let older = step(VolumeState::Ready, measured(used, T0 + 8, T0 + 8)).await;
        assert_eq!(older.unwrap(), first);
    }
    unchanged(store, &first).await;
    let lower = store
        .resize_volume(new.id, first.revision, 4, None, T0 + 10)
        .await
        .unwrap();
    let over = step(VolumeState::Ready, measured(Some(1), T0 + 8, T0 + 8)).await;
    let over = over.unwrap();
    let want = Volume {
        state: VolumeState::OverQuota,
        revision: lower.revision + 1,
        updated_at: HELD,
        ..lower
    };
    assert_eq!(over, want);
    let newer = step(VolumeState::OverQuota, measured(Some(1), T0 + 8, T0 + 9)).await;
    let newer = newer.unwrap();
    assert_eq!(
        (newer.state, newer.used_bytes, newer.measured_at),
        (VolumeState::Ready, Some(1), Some(T0 + 8))
    );
    unchanged(store, &newer).await;
}

/// A deleted volume is held until its time, to the millisecond: restored
/// before it and removed from it on. Every change of a person asks for the
/// revision read, and a change that the state does not have is refused.
pub async fn a_volume_is_held_for_its_time<S: Store>(store: &S) {
    let (_, analytics) = storage(store, "analytics", 9, 1000).await;
    let deleting = in_state(store, &analytics, "data", VolumeState::Deleting).await;
    let id = deleting.id;
    assert_eq!(deleting.delete_after, Some(HELD));
    let remove = |now| store.step_volume(id, VolumeState::Deleting, VolumeStep::Remove, now);
    let is = deleting.revision;
    assert_eq!(remove(HELD - 1).await, Err(StoreError::Conflict));
    for (revision, now) in [(is, HELD), (is - 1, HELD - 1)] {
        assert_eq!(
            store.restore_volume(id, revision, now).await,
            Err(StoreError::Conflict)
        );
    }
    // Deleted already; and no longer one to change.
    for answer in [
        store.delete_volume(id, is, HELD, T0).await,
        store.resize_volume(id, is, 5, None, T0).await,
        store.set_shared_writers(id, is, true, T0).await,
    ] {
        assert_eq!(answer, Err(StoreError::Conflict));
    }
    unchanged(store, &deleting).await;
    let back = store.restore_volume(id, is, HELD - 1).await.unwrap();
    assert_eq!(
        back,
        Volume {
            state: VolumeState::Ready,
            delete_after: None,
            revision: is + 1,
            updated_at: HELD - 1,
            ..deleting
        }
    );
    unchanged(store, &back).await;
    // Not restored when it is not deleted, and not once it is `removing`.
    assert_eq!(
        store.restore_volume(id, back.revision, T0).await,
        Err(StoreError::Conflict)
    );
    let gone = in_state(store, &analytics, "gone", VolumeState::Removing).await;
    assert_eq!(
        store.restore_volume(gone.id, gone.revision, T0).await,
        Err(StoreError::Conflict)
    );
    // Its name and its quota are free once the row is gone, not before.
    let again = volume(&analytics, "gone", 10);
    assert_eq!(
        store.insert_volume(&again, None).await,
        Err(StoreError::NameTaken)
    );
    let counted = store.galaxy_counts(analytics.id).await.unwrap();
    assert_eq!((counted.volumes, counted.quota_used), (2, 20));
    store
        .step_volume(gone.id, VolumeState::Removing, VolumeStep::Removed, HELD)
        .await
        .unwrap();
    store.insert_volume(&again, None).await.unwrap();

    let nothing = VolumeId::new();
    for answer in [
        store
            .step_volume(nothing, VolumeState::Creating, made(), T0)
            .await,
        store.resize_volume(nothing, 1, 5, None, T0).await,
        store.set_shared_writers(nothing, 1, true, T0).await,
        store.delete_volume(nothing, 1, HELD, T0).await,
        store.restore_volume(nothing, 1, T0).await,
    ] {
        assert_eq!(answer, Err(StoreError::NotFound));
    }
}

/// A new row is that of a volume to be made, and is stored once; the lists
/// have their order.
pub async fn a_volume_is_stored_as_it_was_asked<S: Store>(store: &S) {
    let (_, analytics) = storage(store, "analytics", 9, 1000).await;
    let (_, finance) = storage(store, "finance", 9, 1000).await;
    let good = volume(&analytics, "shared", 10);
    let bad = [
        Volume {
            state: VolumeState::Ready,
            ..good.clone()
        },
        Volume {
            quota_bytes: 0,
            ..good.clone()
        },
        Volume {
            method: QuotaMethod::Unknown,
            ..good.clone()
        },
        Volume {
            kind: "kubernetes".to_owned(),
            ..good.clone()
        },
        Volume {
            backend: Some("units".to_owned()),
            ..good.clone()
        },
        Volume {
            kind: "podman".to_owned(),
            ..good.clone()
        },
        Volume {
            group_id: Some(70_000),
            ..good.clone()
        },
        Volume {
            project_id: Some(7),
            ..good.clone()
        },
        Volume {
            delete_after: Some(HELD),
            ..good.clone()
        },
    ];
    for row in &bad {
        let answer = store.insert_volume(row, None).await;
        assert!(matches!(answer, Err(StoreError::Invalid(_))), "{row:?}");
    }
    assert_eq!(
        store
            .insert_volume(
                &Volume {
                    galaxy_id: GalaxyId::new(),
                    ..good.clone()
                },
                None
            )
            .await,
        Err(StoreError::NotFound)
    );
    for _ in 0..2 {
        store.insert_volume(&good, None).await.unwrap();
    }
    let other = Volume {
        quota_bytes: 11,
        ..good.clone()
    };
    assert_eq!(
        store.insert_volume(&other, None).await,
        Err(StoreError::Conflict)
    );
    // The name is one of the galaxy's.
    let theirs = Volume {
        created_at: T0 - 1,
        kind: "podman".to_owned(),
        backend: Some("gpu".to_owned()),
        method: QuotaMethod::Hard,
        shared_writers: true,
        ..volume(&finance, "shared", 10)
    };
    store.insert_volume(&theirs, None).await.unwrap();
    let second = ready(store, &volume(&analytics, "archive", 10)).await;
    assert_eq!(
        store.volumes_of(analytics.id).await.unwrap(),
        [second.clone(), good.clone()]
    );
    let by_name = |galaxy, name| store.volume_by_name(galaxy, name);
    assert_eq!(
        by_name(finance.id, "shared").await.unwrap(),
        Some(theirs.clone())
    );
    assert_eq!(by_name(finance.id, "archive").await.unwrap(), None);
    use VolumeState::{Creating, Ready, Removing, Unknown};
    let within = |states: &'static [VolumeState]| store.volumes_in(states);
    assert_eq!(within(&[Creating]).await.unwrap(), [theirs, good]);
    assert_eq!(within(&[Ready, Removing]).await.unwrap(), [second]);
    assert_eq!(within(&[Creating, Ready]).await.unwrap().len(), 3);
    assert_eq!(within(&[Unknown]).await.unwrap(), []);
    assert_eq!(within(&[]).await.unwrap(), []);
    // A galaxy with a volume stays.
    assert_eq!(
        store.delete_galaxy(finance.id, 1).await,
        Err(StoreError::InUse)
    );
}

fn at_limit(bound: &'static str, max: u64) -> StoreError {
    StoreError::AtLimit { bound, max }
}

/// `max_volumes`, `volume_quota` and the room of the disk hold for a new
/// volume and for a larger one, which counts with the difference. A smaller
/// one is always taken, and a bound that was lowered takes nothing away.
pub async fn bounds_and_room_hold<S: Store>(store: &S) {
    let (_, analytics) = storage(store, "analytics", 2, 100).await;
    let (_, finance) = storage(store, "finance", 1000, u64::MAX).await;
    let one = ready(store, &volume(&analytics, "one", 60)).await;
    let two = volume(&analytics, "two", 41);
    assert_eq!(
        store.insert_volume(&two, None).await,
        Err(at_limit("volume_quota", 100))
    );
    let two = ready(
        store,
        &Volume {
            quota_bytes: 40,
            ..two
        },
    )
    .await;
    assert_eq!(
        store
            .insert_volume(&volume(&analytics, "three", 1), None)
            .await,
        Err(at_limit("max_volumes", 2))
    );
    // Room is counted over every galaxy.
    let theirs = volume(&finance, "theirs", 50);
    assert_eq!(
        store.insert_volume(&theirs, Some(149)).await,
        Err(StoreError::NoRoom)
    );
    store.insert_volume(&theirs, Some(150)).await.unwrap();

    // A resize counts the difference.
    let resize = |volume: &Volume, quota, room| {
        let (id, revision) = (volume.id, volume.revision);
        async move { store.resize_volume(id, revision, quota, room, T0 + 7).await }
    };
    assert_eq!(
        resize(&one, 61, None).await,
        Err(at_limit("volume_quota", 100))
    );
    let two = resize(&two, 30, Some(1)).await.unwrap();
    assert_eq!((two.quota_bytes, two.updated_at), (30, T0 + 7));
    assert_eq!(resize(&one, 70, Some(149)).await, Err(StoreError::NoRoom));
    unchanged(store, &one).await;
    let larger = resize(&one, 70, Some(150)).await.unwrap();
    assert_eq!(larger.revision, one.revision + 1);
    unchanged(store, &larger).await;
    // The revision read, and a quota there can be.
    assert_eq!(resize(&one, 10, None).await, Err(StoreError::Conflict));
    for quota in [0, u64::MAX] {
        let answer = resize(&larger, quota, None).await;
        assert!(matches!(answer, Err(StoreError::Invalid(_))), "{answer:?}");
    }

    // Lowered below what there is.
    let mut lowered = store.galaxy(analytics.id).await.unwrap().unwrap();
    lowered.bounds.volume_quota = 5;
    lowered.bounds.max_volumes = 1;
    store.update_galaxy(&lowered).await.unwrap();
    let smaller = resize(&larger, 50, None).await.unwrap();
    assert_eq!(
        resize(&smaller, 51, None).await,
        Err(at_limit("volume_quota", 5))
    );
    let counts = store.galaxy_counts(analytics.id).await.unwrap();
    assert_eq!((counts.volumes, counts.quota_used), (2, 80));

    // A volume that is over its quota does not get a lower one.
    let measured = VolumeStep::Measured {
        used_bytes: Some(51),
        unshared_files: None,
        at: T0,
        replaces: i64::MAX,
    };
    let over = store
        .step_volume(smaller.id, VolumeState::Ready, measured, T0)
        .await
        .unwrap();
    assert_eq!(resize(&over, 49, None).await, Err(StoreError::Conflict));

    // Whatever the galaxy's bound says, a hundred; and the sum stays one the
    // database can hold.
    let rest = i64::MAX - 80 - 50;
    assert_eq!(
        store
            .insert_volume(&volume(&finance, "huge", rest + 1), None)
            .await,
        Err(StoreError::NoRoom)
    );
    for n in 1..100 {
        let new = volume(&finance, &format!("v{n}"), 1);
        store.insert_volume(&new, None).await.unwrap();
    }
    assert_eq!(
        store
            .insert_volume(&volume(&finance, "v100", 1), None)
            .await,
        Err(at_limit("max_volumes", 100))
    );
}

/// The store gives a `podman` volume the lowest free group of its backend,
/// once, and takes no group and no project twice.
pub async fn a_group_and_a_project_are_of_one_volume<S: Store>(store: &S) {
    let (_, analytics) = storage(store, "analytics", 99, 1000).await;
    let podman = |name: &str, backend: &str| Volume {
        kind: "podman".to_owned(),
        backend: Some(backend.to_owned()),
        ..volume(&analytics, name, 1)
    };
    let mut held = Vec::new();
    for (name, backend, group) in [
        ("a", "gpu", Some(7)),
        ("b", "gpu", Some(8)),
        // Another backend has its own.
        ("c", "other", Some(7)),
        ("d", "gpu", Some(9)),
        ("e", "gpu", None),
    ] {
        let new = podman(name, backend);
        store.insert_volume(&new, None).await.unwrap();
        for _ in 0..2 {
            let answer = store.allocate_volume_group(new.id, 7, 9).await.unwrap();
            assert_eq!(answer, group, "{name}");
        }
        let stored = store.volume(new.id).await.unwrap().unwrap();
        assert_eq!(stored.group_id, group.map(i64::from));
        held.push(new.id);
    }
    // It keeps its group, whatever the range is now.
    let again = store.allocate_volume_group(held[0], 20, 30).await;
    assert_eq!(again.unwrap(), Some(7));
    // One that is abandoned has its group until its row is gone, which is
    // when its tree is, and a creation that reports late changes nothing.
    let made = |group_id, project_id| VolumeStep::Made {
        group_id,
        project_id,
    };
    let left = store
        .step_volume(held[1], VolumeState::Creating, VolumeStep::Abandoned, T0)
        .await
        .unwrap();
    assert_eq!(
        (left.state, left.group_id, left.delete_after),
        (VolumeState::Removing, Some(8), None)
    );
    for late in [made(Some(8), None), made(None, None)] {
        assert_eq!(
            store
                .step_volume(held[1], VolumeState::Creating, late, T0)
                .await,
            Err(StoreError::Conflict)
        );
    }
    let none = store.allocate_volume_group(held[4], 7, 9).await;
    assert_eq!(none.unwrap(), None);
    store
        .step_volume(held[1], VolumeState::Removing, VolumeStep::Removed, T0)
        .await
        .unwrap();
    let freed = store.allocate_volume_group(held[4], 7, 9).await;
    assert_eq!(freed.unwrap(), Some(8));
    // An empty range has none.
    let new = podman("f", "gpu");
    store.insert_volume(&new, None).await.unwrap();
    assert_eq!(
        store.allocate_volume_group(new.id, 5, 4).await.unwrap(),
        None
    );

    let make = |id, step| store.step_volume(id, VolumeState::Creating, step, T0 + 1);
    // Not another group than the one it was given.
    assert!(matches!(
        make(held[0], made(Some(8), None)).await,
        Err(StoreError::Invalid(_))
    ));
    let stored = make(held[0], made(None, Some(100))).await.unwrap();
    assert_eq!((stored.group_id, stored.project_id), (Some(7), Some(100)));
    // Once it is abandoned it is allocated none.
    let bare = podman("bare", "gpu");
    store.insert_volume(&bare, None).await.unwrap();
    store
        .step_volume(bare.id, VolumeState::Creating, VolumeStep::Abandoned, T0)
        .await
        .unwrap();
    assert_eq!(
        store.allocate_volume_group(bare.id, 7, 99).await,
        Err(StoreError::Conflict)
    );

    // `systemd`: the helper chooses. A group of the kind, and a project of
    // any volume, belong to one.
    let (one, two) = (volume(&analytics, "one", 1), volume(&analytics, "two", 1));
    for new in [&one, &two] {
        store.insert_volume(new, None).await.unwrap();
        assert!(matches!(
            store.allocate_volume_group(new.id, 7, 9).await,
            Err(StoreError::Invalid(_))
        ));
    }
    make(one.id, made(Some(7), Some(101))).await.unwrap();
    for taken in [
        made(Some(7), Some(102)),
        made(Some(9), Some(101)),
        made(Some(9), Some(100)),
    ] {
        assert_eq!(
            make(two.id, taken).await,
            Err(StoreError::VolumeIdTaken),
            "{taken:?}"
        );
        unchanged(store, &two).await;
    }
    make(two.id, made(Some(9), Some(102))).await.unwrap();
    assert_eq!(
        store.allocate_volume_group(VolumeId::new(), 7, 9).await,
        Err(StoreError::NotFound)
    );
}

/// A volume becomes `ready` only with the ids that its kind shares it and
/// keeps its quota by.
pub async fn a_volume_is_made_with_the_ids_of_its_kind<S: Store>(store: &S) {
    let (_, analytics) = storage(store, "analytics", 99, 1000).await;
    let mut n = 0;
    for (kind, method, group, project, good) in [
        ("systemd", QuotaMethod::Measured, None, None, false),
        ("systemd", QuotaMethod::Measured, None, Some(1), false),
        ("systemd", QuotaMethod::Measured, Some(1), None, true),
        ("systemd", QuotaMethod::Hard, Some(2), None, false),
        ("systemd", QuotaMethod::Hard, None, Some(2), false),
        ("systemd", QuotaMethod::Hard, Some(2), Some(2), true),
        ("podman", QuotaMethod::Measured, None, None, false),
        ("podman", QuotaMethod::Hard, None, Some(3), false),
        ("podman", QuotaMethod::Measured, Some(3), None, true),
        ("podman", QuotaMethod::Hard, Some(4), None, true),
        ("process", QuotaMethod::Measured, None, None, true),
    ] {
        n += 1;
        let new = Volume {
            kind: kind.to_owned(),
            backend: (kind == "podman").then(|| "gpu".to_owned()),
            method,
            ..volume(&analytics, &format!("v{n}"), 1)
        };
        store.insert_volume(&new, None).await.unwrap();
        let step = VolumeStep::Made {
            group_id: group,
            project_id: project,
        };
        let answer = store
            .step_volume(new.id, VolumeState::Creating, step, T0)
            .await;
        let what = format!("{kind} {method:?} {step:?}");
        if good {
            assert_eq!(answer.unwrap().state, VolumeState::Ready, "{what}");
        } else {
            assert!(
                matches!(answer, Err(StoreError::Invalid(_))),
                "{what}: {answer:?}"
            );
            unchanged(store, &new).await;
        }
    }
}

/// One space writes to a volume, unless its writers are shared; that is not
/// turned off while two write.
pub async fn one_writer_unless_they_are_shared<S: Store>(store: &S) {
    let (ada, analytics) = storage(store, "analytics", 9, 1000).await;
    let shared = ready(store, &volume(&analytics, "shared", 10)).await;
    let mut spaces = Vec::new();
    for name in ["ingest", "board", "report"] {
        spaces.push(space_on(store, &analytics, &ada, name, "units").await.id);
    }
    let rw = |n: usize| mount(shared.id, spaces[n], false);
    let ro = |n: usize| mount(shared.id, spaces[n], true);
    put(store, &rw(0)).await.unwrap();
    assert_eq!(put(store, &rw(1)).await, Err(StoreError::WriterTaken));
    assert_eq!(store.mounts_of_space(spaces[1]).await.unwrap(), []);
    // To read, and then not to write either.
    put(store, &ro(1)).await.unwrap();
    assert_eq!(put(store, &rw(1)).await, Err(StoreError::WriterTaken));
    let mut want = vec![rw(0), ro(1)];
    want.sort_by_key(|m| m.space_id.to_string());
    assert_eq!(store.mounts_of_volume(shared.id).await.unwrap(), want);

    let switch = |of: &Volume, on| {
        let (id, revision) = (of.id, of.revision);
        async move { store.set_shared_writers(id, revision, on, T0 + 8).await }
    };
    let open = switch(&shared, true).await.unwrap();
    assert_eq!(
        open,
        Volume {
            shared_writers: true,
            revision: shared.revision + 1,
            updated_at: T0 + 8,
            ..shared.clone()
        }
    );
    unchanged(store, &open).await;
    assert_eq!(switch(&shared, false).await, Err(StoreError::Conflict));
    put(store, &rw(1)).await.unwrap();
    assert_eq!(switch(&open, false).await, Err(StoreError::Conflict));
    unchanged(store, &open).await;
    // With one writer left it is.
    put(store, &ro(0)).await.unwrap();
    // The other one may still write by the mount of before.
    assert_eq!(switch(&open, false).await, Err(StoreError::Conflict));
    for former in store.former_users(Some(shared.id)).await.unwrap() {
        assert!(store.forget_former_user(&former).await.unwrap());
    }
    switch(&open, false).await.unwrap();
    assert_eq!(put(store, &rw(2)).await, Err(StoreError::WriterTaken));
    // The one that writes may change its path.
    let elsewhere = VolumeMountRow {
        path: "/mnt/elsewhere".to_owned(),
        ..rw(1)
    };
    put(store, &elsewhere).await.unwrap();
}

/// Everything a refused mount could have changed of a space.
async fn of_a_mount<S: Store>(store: &S, space: SpaceId) -> impl PartialEq + std::fmt::Debug {
    (
        store.space(space).await.unwrap(),
        store.mounts_of_space(space).await.unwrap(),
        store.wanted_of(&[space]).await.unwrap(),
    )
}

/// A volume is mounted in a space of its galaxy on its backend, and such a
/// space goes to no backend that does not keep the volume.
pub async fn a_mount_needs_its_galaxy_and_its_backend<S: Store>(store: &S) {
    let (ada, analytics) = storage(store, "analytics", 9, 1000).await;
    let (bob, finance) = storage(store, "finance", 9, 1000).await;
    let units = ready(store, &volume(&analytics, "units", 10)).await;
    let gpu = Volume {
        kind: "podman".to_owned(),
        backend: Some("gpu".to_owned()),
        ..volume(&analytics, "gpu", 10)
    };
    let gpu = ready(store, &gpu).await;
    let ingest = space_on(store, &analytics, &ada, "ingest", "units").await;
    let board = space_on(store, &analytics, &ada, "board", "gpu").await;

    let refused = |space: SpaceId, volume: VolumeId, why: &'static str| async move {
        let before = of_a_mount(store, space).await;
        assert_eq!(
            put(store, &mount(volume, space, true)).await,
            Err(StoreError::Invalid(why))
        );
        assert_eq!(of_a_mount(store, space).await, before);
    };
    let ledger = space_on(store, &finance, &bob, "ledger", "units").await;
    refused(ledger.id, units.id, VOLUME_OF_ANOTHER_GALAXY).await;
    let mine = space("mine", &ada);
    store.insert_space(&mine).await.unwrap();
    store.record_space_backend(mine.id, "units").await.unwrap();
    refused(mine.id, units.id, VOLUME_OF_ANOTHER_GALAXY).await;
    // Another kind, and another `podman`.
    refused(board.id, units.id, VOLUME_ON_ANOTHER_BACKEND).await;
    refused(ingest.id, gpu.id, VOLUME_ON_ANOTHER_BACKEND).await;
    let render = space_on(store, &analytics, &ada, "render", "other").await;
    refused(render.id, gpu.id, VOLUME_ON_ANOTHER_BACKEND).await;
    // A backend that is not recorded, and none yet.
    let odd = space_on(store, &analytics, &ada, "odd", "nowhere").await;
    refused(odd.id, units.id, VOLUME_ON_ANOTHER_BACKEND).await;
    let mut fresh = space("fresh", &ada);
    fresh.owner = Owner::Galaxy(analytics.id);
    store.insert_space_in_galaxy(&fresh, ada.id).await.unwrap();
    refused(fresh.id, units.id, VOLUME_BEFORE_A_BACKEND).await;

    // Where it belongs it is mounted, and moves the space's numbers.
    let wanted = |id| async move { store.wanted_of(&[id]).await.unwrap()[0].1 };
    let was = wanted(ingest.id).await;
    let mounted = put(store, &mount(units.id, ingest.id, false))
        .await
        .unwrap();
    assert_eq!(
        mounted,
        Space {
            revision: ingest.revision + 1,
            updated_at: T0 + 5,
            ..ingest.clone()
        }
    );
    assert_eq!(store.space(ingest.id).await.unwrap(), Some(mounted.clone()));
    assert_eq!(wanted(ingest.id).await, was + 1);
    put(store, &mount(gpu.id, board.id, false)).await.unwrap();

    // The backend stays with the mount, by either way to change it.
    for (id, from, to) in [
        (ingest.id, "units", "gpu"),
        (ingest.id, "units", "nowhere"),
        (board.id, "gpu", "other"),
    ] {
        let before = of_a_mount(store, id).await;
        let no = StoreError::Invalid(VOLUME_ON_ANOTHER_BACKEND);
        assert_eq!(
            store.set_space_backend(id, from, to).await,
            Err(no.clone()),
            "{from} to {to}"
        );
        let now = store.space(id).await.unwrap().unwrap();
        assert_eq!(store.update_space_moved(&now, from, to).await, Err(no));
        assert_eq!(of_a_mount(store, id).await, before);
    }
    let is = store.space(board.id).await.unwrap().unwrap().revision;
    store
        .delete_mount(gpu.id, board.id, is, T0 + 6)
        .await
        .unwrap();
    store
        .set_space_backend(board.id, "gpu", "other")
        .await
        .unwrap();

    // What is not there.
    let nothing = mount(VolumeId::new(), ingest.id, true);
    assert_eq!(put(store, &nothing).await, Err(StoreError::NotFound));
    let nowhere = mount(units.id, SpaceId::new(), true);
    assert_eq!(
        store.put_mount(&nowhere, 1).await,
        Err(StoreError::NotFound)
    );
}

/// A space gets no mount while a deployment, a change or a move of its
/// backend is under way, and gets it once that is over: a mount that came
/// between the start on another backend and the write of that backend would
/// hold the move for good.
pub async fn a_space_with_work_under_way_gets_no_mount<S: Store>(store: &S) {
    use crate::model::DeploymentState::{
        Activating, Converting, Migrating, Planning, Queued, Restoring, Starting, Succeeded,
    };
    let (ada, analytics) = storage(store, "analytics", 9, 1000).await;
    let data = ready(store, &volume(&analytics, "data", 10)).await;
    let ingest = space_on(store, &analytics, &ada, "ingest", "units").await;
    let id = ingest.id;
    // Work on another space holds nothing here.
    let other = space_on(store, &analytics, &ada, "other", "units").await;
    let restart = super::change(&other, &ada, ChangeKind::Restart);
    store.insert_change(&restart).await.unwrap();
    let at = |now| VolumeMountRow {
        updated_at: now,
        ..mount(data.id, id, true)
    };
    let refused = |what: &'static str, now: Millis| async move {
        let before = of_a_mount(store, id).await;
        assert_eq!(
            put(store, &at(now)).await,
            Err(StoreError::InProgress),
            "{what}"
        );
        assert_eq!(of_a_mount(store, id).await, before, "{what}");
    };
    let mounted_and_ended = |what: &'static str, now: Millis| async move {
        let with = put(store, &at(now)).await;
        let with = with.unwrap_or_else(|e| panic!("{what}: {e}"));
        store
            .delete_mount(data.id, id, with.revision, now)
            .await
            .unwrap();
    };

    let files = super::bundle(&ingest, "sha256:ingest");
    store.insert_bundle(&files).await.unwrap();
    let mut now = super::deployment(&files, &ada);
    store.lock_space(&now).await.unwrap();
    for state in [
        Queued, Converting, Planning, Restoring, Migrating, Starting, Activating,
    ] {
        let was = std::mem::replace(&mut now.state, state);
        if was != state {
            now = store.update_deployment(&now, was).await.unwrap();
        }
        refused("a deployment", T0 + 9).await;
    }
    now.state = Succeeded;
    now.finished_at = Some(T0 + 8);
    store.update_deployment(&now, Activating).await.unwrap();
    mounted_and_ended("a deployment that is over", T0 + 9).await;

    // A move of the backend, from its first phase until its row ends.
    let mut to_local = super::backends::rebuild(&ada);
    to_local.to_backend = Some("local".to_owned());
    let mut row = super::backends::rebuild_space(&to_local, &ingest, 0);
    store
        .insert_rebuild(&to_local, &[row.clone()])
        .await
        .unwrap();
    mounted_and_ended("a move before its turn", T0 + 9).await;
    row.state = RebuildSpaceState::Deploying;
    row.phase = Some("stopping".to_owned());
    store.update_rebuild_space(&row, T0 + 1).await.unwrap();
    refused("a phase", T0 + 9).await;
    // So the move can end what it began.
    store.set_space_backend(id, "units", "local").await.unwrap();
    refused("a phase on the new backend", T0 + 9).await;
    store.set_space_backend(id, "local", "units").await.unwrap();
    store
        .finish_rebuild(to_local.id, RebuildState::Cancelled, T0 + 2)
        .await
        .unwrap();
    refused("a phase of a rebuild that is over", T0 + 9).await;
    row.phase = None;
    row.state = RebuildSpaceState::Failed;
    store.update_rebuild_space(&row, T0 + 3).await.unwrap();
    mounted_and_ended("a move that is over", T0 + 9).await;

    // A change, in each state before its end, and one left behind.
    let mut change = super::change(&ingest, &ada, ChangeKind::Settings);
    store.insert_change(&change).await.unwrap();
    for state in [ChangeState::Pending, ChangeState::Applying] {
        let was = std::mem::replace(&mut change.state, state);
        if was != state {
            change = store.update_change(&change, was).await.unwrap();
        }
        let until = change.updated_at + CHANGE_RUNS_AT_MOST_MS;
        refused("a change", until - 1).await;
        mounted_and_ended("a change left behind", until).await;
    }
    let was = std::mem::replace(&mut change.state, ChangeState::Succeeded);
    change.finished_at = Some(T0 + 8);
    store.update_change(&change, was).await.unwrap();
    mounted_and_ended("a change that is over", T0 + 9).await;
}

/// A mount is written at the space's revision, once for a volume and a path,
/// and a space has eight.
pub async fn a_space_has_eight_mounts_at_paths_of_their_own<S: Store>(store: &S) {
    let (ada, analytics) = storage(store, "analytics", 20, 1000).await;
    let ingest = space_on(store, &analytics, &ada, "ingest", "units").await;
    let id = ingest.id;
    let mut volumes = Vec::new();
    for n in 0..9 {
        volumes.push(ready(store, &volume(&analytics, &format!("v{n}"), 1)).await);
    }
    let at = |n: usize, path: &str| VolumeMountRow {
        path: path.to_owned(),
        ..mount(volumes[n].id, id, true)
    };
    let first = at(0, "/mnt/b");
    for wrong in [ingest.revision - 1, ingest.revision + 1] {
        assert_eq!(
            store.put_mount(&first, wrong).await,
            Err(StoreError::Conflict)
        );
    }
    let now = put(store, &first).await.unwrap();
    // The one it has writes nothing.
    assert_eq!(put(store, &first).await.unwrap(), now);
    assert_eq!(
        put(store, &at(1, "/mnt/b")).await,
        Err(StoreError::NameTaken)
    );
    put(store, &at(1, "/mnt/a")).await.unwrap();
    // Another path and mode, in the row that is there.
    let changed = VolumeMountRow {
        updated_at: T0 + 9,
        created_at: T0 + 9,
        read_only: false,
        ..at(0, "/mnt/c")
    };
    put(store, &changed).await.unwrap();
    assert_eq!(
        put(store, &at(0, "/mnt/a")).await,
        Err(StoreError::NameTaken)
    );
    assert_eq!(
        store.mounts_of_space(id).await.unwrap(),
        [
            (at(1, "/mnt/a"), volumes[1].clone()),
            (
                VolumeMountRow {
                    created_at: T0 + 5,
                    revision: 2,
                    ..changed
                },
                volumes[0].clone()
            ),
        ]
    );
    for n in 2..8 {
        put(store, &at(n, &format!("/mnt/v{n}"))).await.unwrap();
    }
    assert_eq!(
        put(store, &at(8, "/mnt/v8")).await,
        Err(StoreError::TooMany)
    );
    // A change of one of the eight is no ninth.
    put(store, &at(7, "/mnt/v9")).await.unwrap();

    // The end of one, at the revision read.
    let now = store.space(id).await.unwrap().unwrap();
    let end = |volume, revision| store.delete_mount(volume, id, revision, T0 + 20);
    assert_eq!(
        end(volumes[7].id, now.revision - 1).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        end(volumes[8].id, now.revision).await,
        Err(StoreError::NotFound)
    );
    let wanted = store.wanted_of(&[id]).await.unwrap()[0].1;
    let after = end(volumes[7].id, now.revision).await.unwrap();
    assert_eq!(
        after,
        Space {
            revision: now.revision + 1,
            updated_at: T0 + 20,
            ..now
        }
    );
    assert_eq!(store.wanted_of(&[id]).await.unwrap()[0].1, wanted + 1);
    assert_eq!(store.mounts_of_volume(volumes[7].id).await.unwrap(), []);
    put(store, &at(8, "/mnt/v8")).await.unwrap();
    assert_eq!(
        store
            .delete_mount(volumes[0].id, SpaceId::new(), 1, T0)
            .await,
        Err(StoreError::NotFound)
    );
}

/// A volume is not deleted while a space mounts it, and not mounted when it
/// is not there to be used; one that is over its quota gets no new writer.
pub async fn a_volume_in_use_stays<S: Store>(store: &S) {
    let (ada, analytics) = storage(store, "analytics", 9, 1000).await;
    let ingest = space_on(store, &analytics, &ada, "ingest", "units")
        .await
        .id;
    let board = space_on(store, &analytics, &ada, "board", "units").await.id;
    let data = ready(store, &volume(&analytics, "data", 10)).await;
    let delete = |of: &Volume| {
        let (id, revision) = (of.id, of.revision);
        async move { store.delete_volume(id, revision, HELD, T0 + 2).await }
    };
    put(store, &mount(data.id, ingest, false)).await.unwrap();
    assert_eq!(delete(&data).await, Err(StoreError::InUse));
    unchanged(store, &data).await;
    let is = store.space(ingest).await.unwrap().unwrap().revision;
    store
        .delete_mount(data.id, ingest, is, T0 + 6)
        .await
        .unwrap();
    let stale = Volume {
        revision: data.revision - 1,
        ..data.clone()
    };
    assert_eq!(delete(&stale).await, Err(StoreError::Conflict));
    let deleting = delete(&data).await.unwrap();
    assert_eq!(
        (deleting.state, deleting.delete_after, deleting.updated_at),
        (VolumeState::Deleting, Some(HELD), T0 + 2)
    );
    let refused = |volume: VolumeId| async move {
        for read_only in [true, false] {
            assert_eq!(
                put(store, &mount(volume, ingest, read_only)).await,
                Err(StoreError::Conflict)
            );
        }
    };
    refused(data.id).await;
    for (name, state) in [
        ("making", VolumeState::Creating),
        ("going", VolumeState::Removing),
    ] {
        refused(in_state(store, &analytics, name, state).await.id).await;
    }
    let back = store
        .restore_volume(data.id, deleting.revision, T0 + 3)
        .await
        .unwrap();
    put(store, &mount(data.id, ingest, false)).await.unwrap();

    // Over its quota: a reader comes, no writer does, and the one that
    // writes stays and may change its path.
    let measured = VolumeStep::Measured {
        used_bytes: Some(11),
        unshared_files: Some(0),
        at: T0,
        replaces: i64::MAX,
    };
    let over = store
        .step_volume(back.id, VolumeState::Ready, measured, T0 + 4)
        .await
        .unwrap();
    store
        .set_shared_writers(over.id, over.revision, true, T0 + 4)
        .await
        .unwrap();
    assert_eq!(
        put(store, &mount(data.id, board, false)).await,
        Err(StoreError::Conflict)
    );
    put(store, &mount(data.id, board, true)).await.unwrap();
    let moved = VolumeMountRow {
        path: "/mnt/data".to_owned(),
        ..mount(data.id, ingest, false)
    };
    put(store, &moved).await.unwrap();

    // A space that is deleted leaves the volume free.
    for space in [ingest, board] {
        let is = store.space(space).await.unwrap().unwrap().revision;
        store.delete_space_cascade(space, is).await.unwrap();
    }
    assert_eq!(store.mounts_of_volume(data.id).await.unwrap(), []);
    let now = store.volume(data.id).await.unwrap().unwrap();
    let gone = delete(&now).await.unwrap();
    assert_eq!(gone.state, VolumeState::Deleting);
}

/// Every write that ends a mount, or takes the right to write from it, says
/// with it whose units may still have the volume, and up to which number.
pub async fn a_mount_that_ends_leaves_its_former_user<S: Store>(store: &S) {
    let (ada, analytics) = storage(store, "analytics", 9, 1000).await;
    let data = ready(store, &volume(&analytics, "data", 10)).await;
    let logs = ready(store, &volume(&analytics, "logs", 10)).await;
    let ingest = space_on(store, &analytics, &ada, "ingest", "units").await;
    let ingest = ingest.id;
    let number = || async { store.wanted_of(&[ingest]).await.unwrap()[0].1 };
    let row = |volume: &Volume, wrote, wanted, ended_at, why| FormerUser {
        volume_id: volume.id,
        space_id: ingest,
        wrote,
        wanted,
        ended_at,
        why,
    };
    let of = |volume: &Volume| {
        let id = volume.id;
        async move { store.former_users(Some(id)).await.unwrap() }
    };

    // A mount, another path of it, the same again, and the right to write
    // end nothing.
    put(store, &mount(data.id, ingest, true)).await.unwrap();
    let moved = VolumeMountRow {
        path: "/mnt/data".to_owned(),
        ..mount(data.id, ingest, true)
    };
    put(store, &moved).await.unwrap();
    put(store, &moved).await.unwrap();
    let writes = VolumeMountRow {
        read_only: false,
        ..moved.clone()
    };
    put(store, &writes).await.unwrap();
    assert_eq!(store.former_users(None).await.unwrap(), []);

    // Read-only now, and what was refused before says nothing.
    let before = number().await;
    assert_eq!(store.put_mount(&moved, 1).await, Err(StoreError::Conflict));
    assert_eq!(store.former_users(None).await.unwrap(), []);
    put(store, &moved).await.unwrap();
    assert_eq!(number().await, before + 1);
    let narrowed = row(&data, true, before, T0 + 5, MountEnd::ReadOnly);
    assert_eq!(of(&data).await, std::slice::from_ref(&narrowed));

    // Unmounted: the readers of before are a row of their own. Another
    // volume of the space has none.
    let other = VolumeMountRow {
        path: "/mnt/logs".to_owned(),
        ..mount(logs.id, ingest, false)
    };
    put(store, &other).await.unwrap();
    let before = number().await;
    let is = store.space(ingest).await.unwrap().unwrap().revision;
    assert_eq!(
        store.delete_mount(data.id, ingest, is - 1, T0 + 6).await,
        Err(StoreError::Conflict)
    );
    store
        .delete_mount(data.id, ingest, is, T0 + 6)
        .await
        .unwrap();
    let read = row(&data, false, before, T0 + 6, MountEnd::Unmounted);
    assert_eq!(of(&data).await, [narrowed.clone(), read.clone()]);
    assert_eq!(of(&logs).await, []);

    // The same kind of end again takes the place of the row of before.
    put(store, &writes).await.unwrap();
    let before = number().await;
    let is = store.space(ingest).await.unwrap().unwrap().revision;
    store
        .delete_mount(data.id, ingest, is, T0 + 9)
        .await
        .unwrap();
    let wrote = row(&data, true, before, T0 + 9, MountEnd::Unmounted);
    assert_eq!(of(&data).await, [read, wrote]);

    // Out of the galaxy: the mounts that were left end, and only those.
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let is = store.space(ingest).await.unwrap().unwrap().revision;
    let before = number().await;
    let kept = of(&data).await;
    let offer = SpaceOffer {
        space_id: ingest,
        created_at: T0 + 15,
        updated_at: T0 + 15,
        revision: 1,
        to_user: bob.id,
        by_user: ada.id,
        expires_at: T0 + 100,
    };
    store.put_offer(&offer).await.unwrap();
    let to = MoveTo::Offered(bob.id);
    let moved = store
        .move_space(ingest, is, to, T0 + 20, &move_events(ingest))
        .await
        .unwrap();
    assert_eq!(moved.ended_mounts, [logs.id]);
    assert_eq!(of(&data).await, kept);
    let left = row(&logs, true, before, T0 + 20, MountEnd::Left);
    assert_eq!(of(&logs).await, [left]);

    // Deleted: every row that the space has counts from then on, by each of
    // the ways to delete a space.
    for (n, name) in ["one", "two", "three"].into_iter().enumerate() {
        let made = space_on(store, &analytics, &ada, name, "units").await;
        let bucket = ready(store, &volume(&analytics, name, 10)).await;
        for read_only in [false, true] {
            put(store, &mount(bucket.id, made.id, read_only))
                .await
                .unwrap();
        }
        let is = store.space(made.id).await.unwrap().unwrap().revision;
        match n {
            0 => {
                // It goes only without a rule.
                let creator = Principal::User(ada.id);
                store.delete_access_rule(made.id, creator).await.unwrap();
                store.delete_space(made.id, is).await.unwrap();
            }
            1 => store.delete_space_cascade(made.id, is).await.unwrap(),
            _ => {
                let event = Event::new("space.deleted", T0 + 30).space(made.id);
                assert!(
                    store
                        .delete_space_leaving(made.id, is, &[], &event)
                        .await
                        .unwrap()
                );
            }
        }
        let rows = of(&bucket).await;
        let wrote: Vec<_> = rows.iter().map(|r| (r.wrote, r.why)).collect();
        assert_eq!(
            wrote,
            [(false, MountEnd::Deleted), (true, MountEnd::Deleted)],
            "{name}"
        );
        assert!(rows[0].wanted > rows[1].wanted);
        if n == 2 {
            assert!(rows.iter().all(|r| r.ended_at == T0 + 30));
        } else {
            // No time is given to these: it is the clock's.
            assert!(
                rows.iter()
                    .all(|r| r.ended_at > 1_700_000_000_000 && r.ended_at != T0 + 5)
            );
        }
    }
}

/// A row is deleted only as it was read, and with its volume.
pub async fn a_former_user_is_forgotten_once<S: Store>(store: &S) {
    let (ada, analytics) = storage(store, "analytics", 9, 1000).await;
    let data = ready(store, &volume(&analytics, "data", 10)).await;
    let ingest = space_on(store, &analytics, &ada, "ingest", "units")
        .await
        .id;
    let ended = |at| async move {
        put(store, &mount(data.id, ingest, false)).await.unwrap();
        let is = store.space(ingest).await.unwrap().unwrap().revision;
        store.delete_mount(data.id, ingest, is, at).await.unwrap();
        store.former_users(Some(data.id)).await.unwrap().remove(0)
    };
    let first = ended(T0 + 6).await;
    let second = ended(T0 + 7).await;
    assert!(!store.forget_former_user(&first).await.unwrap());
    let reader = FormerUser {
        wrote: false,
        ..second.clone()
    };
    assert!(!store.forget_former_user(&reader).await.unwrap());
    assert_eq!(
        store.former_users(None).await.unwrap(),
        std::slice::from_ref(&second)
    );
    assert!(store.forget_former_user(&second).await.unwrap());
    assert!(!store.forget_former_user(&second).await.unwrap());
    assert_eq!(store.former_users(None).await.unwrap(), []);

    // With the volume its rows go.
    ended(T0 + 8).await;
    let is = store.volume(data.id).await.unwrap().unwrap();
    store
        .delete_volume(data.id, is.revision, HELD, T0)
        .await
        .unwrap();
    for (from, step) in [
        (VolumeState::Deleting, VolumeStep::Remove),
        (VolumeState::Removing, VolumeStep::Removed),
    ] {
        store.step_volume(data.id, from, step, HELD).await.unwrap();
    }
    assert_eq!(store.volume(data.id).await.unwrap(), None);
    assert_eq!(store.former_users(None).await.unwrap(), []);
}

/// A hard quota is the file system's to keep: a scan never finds such a
/// volume over it.
pub async fn a_hard_quota_is_never_over<S: Store>(store: &S) {
    let (_, analytics) = storage(store, "analytics", 9, 1000).await;
    let hard = Volume {
        method: QuotaMethod::Hard,
        ..volume(&analytics, "hard", 10)
    };
    let hard = ready(store, &hard).await;
    for used_bytes in [Some(11), None, Some(u64::MAX)] {
        let step = VolumeStep::Measured {
            used_bytes,
            unshared_files: None,
            at: T0,
            replaces: i64::MAX,
        };
        let after = store
            .step_volume(hard.id, VolumeState::Ready, step, T0 + 3)
            .await
            .unwrap();
        assert_eq!(
            after,
            Volume {
                used_bytes: used_bytes.map(|used| i64::try_from(used).unwrap_or(i64::MAX)),
                measured_at: Some(T0),
                ..hard.clone()
            }
        );
    }
}

/// A state, or a method, that a newer release wrote reads as unknown, and
/// nothing changes such a volume.
#[cfg(feature = "testing")]
pub async fn a_volume_of_a_newer_release_is_left(store: &crate::HubStore) {
    use crate::repo::VolumeRepo;
    let (ada, analytics) = storage(store, "analytics", 9, 1000).await;
    let id = crate::testing_galaxies::insert_raw_volume(store, analytics.id, "data", "frozen", 40)
        .await
        .unwrap();
    let frozen = store.volume(id).await.unwrap().unwrap();
    assert_eq!(frozen.state, VolumeState::Unknown);
    let no = Err(StoreError::Conflict);
    for step in [
        made(),
        VolumeStep::Abandoned,
        VolumeStep::Remove,
        VolumeStep::Removed,
        VolumeStep::Measured {
            used_bytes: Some(1),
            unshared_files: None,
            at: T0,
            replaces: i64::MAX,
        },
    ] {
        for from in [VolumeState::Unknown, VolumeState::Ready] {
            assert_eq!(store.step_volume(id, from, step, T0).await, no);
        }
    }
    assert_eq!(store.resize_volume(id, 1, 5, None, T0).await, no);
    assert_eq!(store.set_shared_writers(id, 1, true, T0).await, no);
    assert_eq!(store.delete_volume(id, 1, HELD, T0).await, no);
    assert_eq!(store.restore_volume(id, 1, T0).await, no);
    let ingest = space_on(store, &analytics, &ada, "ingest", "local").await;
    assert_eq!(
        put(store, &mount(id, ingest.id, true)).await,
        Err(StoreError::Conflict)
    );
    unchanged(store, &frozen).await;
}

/// Who wrote to a volume and may still do so keeps the next writer out, in
/// the write of the mount itself, until the row is forgotten.
pub async fn a_former_writer_keeps_the_next_one_out<S: Store>(store: &S) {
    let (ada, analytics) = storage(store, "analytics", 9, 1000).await;
    let data = ready(store, &volume(&analytics, "data", 10)).await;
    let one = space_on(store, &analytics, &ada, "one", "units").await.id;
    let two = space_on(store, &analytics, &ada, "two", "units").await.id;
    let is = |space| async move { store.space(space).await.unwrap().unwrap().revision };
    let ended = |space, read_only| async move {
        put(store, &mount(data.id, space, read_only)).await.unwrap();
        store
            .delete_mount(data.id, space, is(space).await, T0 + 6)
            .await
            .unwrap();
    };
    // One that only read keeps nobody out.
    ended(two, true).await;
    ended(one, false).await;
    let writes = mount(data.id, two, false);
    let answer = store.put_mount(&writes, is(two).await).await;
    assert_eq!(answer, Err(StoreError::WriterTaken));
    // The space itself mounts it again, and another one reads.
    ended(one, false).await;
    put(store, &mount(data.id, two, true)).await.unwrap();
    // The reader does not become a writer either.
    let answer = store.put_mount(&writes, is(two).await).await;
    assert_eq!(answer, Err(StoreError::WriterTaken));
    // With shared writers nobody is asked about.
    let row = store.volume(data.id).await.unwrap().unwrap();
    let row = store
        .set_shared_writers(data.id, row.revision, true, T0)
        .await
        .unwrap();
    put(store, &writes).await.unwrap();
    // One writer now, and one that may still write: not turned off.
    let off = || store.set_shared_writers(data.id, row.revision, false, T0);
    assert_eq!(off().await, Err(StoreError::Conflict));
    let same = store.volume(data.id).await.unwrap().unwrap();
    assert_eq!(same, row);
    // Without a writer there is nobody to keep apart: the next one is
    // refused when it comes. The row of the writer itself is no other one.
    put(store, &mount(data.id, two, true)).await.unwrap();
    off().await.unwrap();
    // Forgotten: the row of its own does not keep it out.
    for row in store.former_users(Some(data.id)).await.unwrap() {
        if row.space_id == one {
            assert!(store.forget_former_user(&row).await.unwrap());
        }
    }
    put(store, &writes).await.unwrap();
    let row = store.volume(data.id).await.unwrap().unwrap();
    let row = store
        .set_shared_writers(data.id, row.revision, true, T0)
        .await
        .unwrap();
    assert_eq!(store.former_users(Some(data.id)).await.unwrap().len(), 2);
    // Nor does one that only read.
    let three = space_on(store, &analytics, &ada, "three", "units").await.id;
    ended(three, true).await;
    store
        .set_shared_writers(data.id, row.revision, false, T0)
        .await
        .unwrap();
}

/// A space with several volumes leaves a row for each, whichever way it
/// goes.
pub async fn every_mount_of_a_space_leaves_its_row<S: Store>(store: &S) {
    let (ada, analytics) = storage(store, "analytics", 9, 1000).await;
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    for (n, name) in ["moved", "deleted"].into_iter().enumerate() {
        let made = space_on(store, &analytics, &ada, name, "units").await;
        let mut volumes = Vec::new();
        for (at, read_only) in [("a", false), ("b", true)] {
            let of = volume(&analytics, &format!("{name}-{at}"), 10);
            let bucket = ready(store, &of).await;
            let row = VolumeMountRow {
                path: format!("/mnt/{at}"),
                ..mount(bucket.id, made.id, read_only)
            };
            put(store, &row).await.unwrap();
            volumes.push((bucket.id, !read_only));
        }
        let is = store.space(made.id).await.unwrap().unwrap().revision;
        let why = if n == 0 {
            let offer = SpaceOffer {
                space_id: made.id,
                created_at: T0,
                updated_at: T0,
                revision: 1,
                to_user: bob.id,
                by_user: ada.id,
                expires_at: T0 + 100,
            };
            store.put_offer(&offer).await.unwrap();
            let to = MoveTo::Offered(bob.id);
            store
                .move_space(made.id, is, to, T0 + 20, &move_events(made.id))
                .await
                .unwrap();
            MountEnd::Left
        } else {
            store.delete_space_cascade(made.id, is).await.unwrap();
            MountEnd::Deleted
        };
        for (id, wrote) in volumes {
            let rows = store.former_users(Some(id)).await.unwrap();
            assert_eq!(rows.len(), 1, "{name}");
            assert_eq!((rows[0].wrote, rows[0].why), (wrote, why), "{name}");
        }
    }
}
