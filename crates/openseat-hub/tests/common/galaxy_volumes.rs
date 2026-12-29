//! Volumes of a galaxy for the tests of the dashboard.

use crate::plain_hub::PlainHub;

/// Room for them, for the end of the configuration.
pub const ROOM: &str = "[galaxies.default_bounds]\nvolume_quota = \"200GiB\"\n";

/// Gives `analytics` six volumes, written straight to the store: `shared`,
/// which the first space writes and the second one reads; `fast` with an enforced quota;
/// `full`, which holds too much; `blind`, which could not be measured; `new`,
/// which is being made; and `old`, which is deleted.
pub fn add_volumes(hub: &PlainHub, spaces: [&str; 2]) {
    use openseat_store::model::{QuotaMethod, Volume, VolumeMountRow, VolumeState, VolumeStep};
    use openseat_store::repo::{BackendRepo, GalaxyRepo, SpaceRepo, VolumeRepo};
    const GIB: u64 = 1024 * 1024 * 1024;
    const AT: i64 = 1_798_000_000_000;
    hub.recover();
    let store = &hub.app.store;
    hub.runtime.block_on(async {
        let galaxy = store.galaxy_by_name("analytics").await.unwrap().unwrap().id;
        let made = |group_id, project_id| VolumeStep::Made {
            group_id,
            project_id,
        };
        let holds = |used_bytes, unshared| VolumeStep::Measured {
            used_bytes,
            unshared_files: Some(unshared),
            at: AT,
            replaces: AT,
        };
        let counted = QuotaMethod::Measured;
        for (name, kind, quota, method, steps) in [
            (
                "shared",
                "process",
                50,
                counted,
                vec![made(None, None), holds(Some(41 * GIB / 2), 3)],
            ),
            (
                "fast",
                "systemd",
                10,
                QuotaMethod::Hard,
                vec![made(Some(7001), Some(7002))],
            ),
            (
                "full",
                "process",
                1,
                counted,
                vec![made(None, None), holds(Some(3 * GIB / 2), 0)],
            ),
            (
                "blind",
                "process",
                2,
                counted,
                vec![made(None, None), holds(None, 0)],
            ),
            ("new", "process", 4, counted, vec![]),
            ("old", "process", 3, counted, vec![made(None, None)]),
        ] {
            let mut volume = Volume {
                id: openseat_types::id::VolumeId::new(),
                created_at: AT,
                updated_at: AT,
                revision: 1,
                galaxy_id: galaxy,
                name: name.into(),
                kind: kind.into(),
                backend: None,
                quota_bytes: i64::try_from(quota * GIB).unwrap(),
                method,
                shared_writers: name == "fast",
                state: VolumeState::Creating,
                group_id: None,
                project_id: None,
                used_bytes: None,
                unshared_files: None,
                measured_at: None,
                delete_after: None,
            };
            store.insert_volume(&volume, None).await.unwrap();
            for step in steps {
                volume = store
                    .step_volume(volume.id, volume.state, step, AT)
                    .await
                    .unwrap();
            }
            if name == "old" {
                let until = 4_102_444_800_000;
                store
                    .delete_volume(volume.id, volume.revision, until, AT)
                    .await
                    .unwrap();
            }
            for (space, read_only) in [(spaces[0], false), (spaces[1], true)] {
                if name != "shared" {
                    continue;
                }
                let id = store.space_by_name(space).await.unwrap().unwrap().id;
                store.record_space_backend(id, "testing").await.unwrap();
                let space = store.space(id).await.unwrap().unwrap();
                let mount = VolumeMountRow {
                    volume_id: volume.id,
                    space_id: id,
                    created_at: AT,
                    updated_at: AT,
                    revision: 1,
                    path: "/mnt/shared".into(),
                    read_only,
                };
                store.put_mount(&mount, space.revision).await.unwrap();
            }
        }
    });
}
