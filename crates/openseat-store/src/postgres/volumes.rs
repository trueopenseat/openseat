//! `galaxy_volumes` and `volume_mounts` (migration 40), and
//! `volume_former_users` (migration 41).
//!
//! The order of the locks: the guard of all volumes (`VOLUMES`), the row of
//! the galaxy, the row of the space, the row of the volume, and the space's
//! placement row. No write takes `VOLUMES` and a space. A new mount holds the
//! space and the volume, so a volume that is locked gets none; a mount ends
//! under the space's lock alone, which can only make room.
//!
//! What each change does to a row, and what refuses a mount, is in
//! [`crate::model`], the same for both databases.

use super::galaxies::{lock_galaxy, work_under_way};
use super::spaces::{LOCK_SPACE, SPACE, space_from};
use super::tx::{End, Tx, TxResult};
use super::{PgStore, get, parsed, repeated_insert, sql, word};
use crate::model::{
    FormerUser, Millis, MountEnd, MountFacts, Space, Volume, VolumeMountRow, VolumeState,
    VolumeStep, VolumeSums, lowest_free, mount_end, mount_end_text, quota_method,
    quota_method_text, volume_state, volume_state_text, writers_of, writes_now,
};
use crate::repo::{StoreError, StoreResult, VolumeRepo};
use openseat_types::id::{GalaxyId, SpaceId, VolumeId};
use sqlx::postgres::PgRow;

/// The scope of the advisory guard of all volumes (kind K): the sum of their
/// quotas, and the groups and the projects that each has alone.
pub(crate) const VOLUMES: (&str, &str) = ("volumes", "");
/// The guard of what is decided over one volume (kind O).
pub(crate) const LOCK_VOLUME: &str =
    "SELECT id FROM galaxy_volumes WHERE id = $1 FOR NO KEY UPDATE";

const VOLUME: &str = "SELECT * FROM galaxy_volumes WHERE id = $1";
const DELETE_VOLUME: &str = "DELETE FROM galaxy_volumes WHERE id = $1";
const FORGET_VOLUME: &str = "DELETE FROM volume_former_users WHERE volume_id = $1";
const MOUNTS_OF_SPACE: &str = "SELECT * FROM volume_mounts WHERE space_id = $1 ORDER BY path";
const MOUNTS_OF_VOLUME: &str = "SELECT * FROM volume_mounts WHERE volume_id = $1 ORDER BY space_id";
/// The mounts of a space, each with its volume, by path.
const MOUNTED: &str = "SELECT v.*, m.space_id, m.path, m.read_only, m.created_at AS mounted_at,
        m.updated_at AS mount_updated_at, m.revision AS mount_revision
     FROM volume_mounts m JOIN galaxy_volumes v ON v.id = m.volume_id
     WHERE m.space_id = $1 ORDER BY m.path";

const FORMER_USERS: &str = "SELECT * FROM volume_former_users
     WHERE $1::text IS NULL OR volume_id = $1 ORDER BY ended_at, volume_id, space_id, wrote";
/// Stores who may still have a volume by the mounts of the space that end or
/// narrow with this transaction: those of one volume, or all. The number is
/// the last one before the write, so a write that raises it does so first;
/// no unit of a later number reads the mounts of before.
const REMEMBER_FORMER_USER: &str = "INSERT INTO volume_former_users
        (volume_id, space_id, wrote, wanted, ended_at, why)
     SELECT m.volume_id, m.space_id, NOT m.read_only,
        COALESCE((SELECT wanted FROM space_placement WHERE space_id = $1), 0) - $3, $4, $5
     FROM volume_mounts m WHERE m.space_id = $1 AND ($2::text IS NULL OR m.volume_id = $2)
     ORDER BY m.volume_id
     ON CONFLICT (volume_id, space_id, wrote) DO UPDATE SET wanted = excluded.wanted,
        ended_at = excluded.ended_at, why = excluded.why";
/// The rows that a deleted space had count from its deletion on.
const FORMER_USERS_DELETED: &str = "UPDATE volume_former_users SET ended_at = $2, why = $3
     WHERE space_id = $1";
/// Only the row that was read.
const FORGET_FORMER_USER: &str = "DELETE FROM volume_former_users
     WHERE volume_id = $1 AND space_id = $2 AND wrote = $3 AND wanted = $4 AND ended_at = $5";

fn volume_from(row: &PgRow) -> StoreResult<Volume> {
    Ok(Volume {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        galaxy_id: parsed(row, "galaxy_id")?,
        name: get(row, "name")?,
        kind: get(row, "kind")?,
        backend: get(row, "backend")?,
        quota_bytes: get(row, "quota_bytes")?,
        method: word(row, "method", quota_method)?,
        shared_writers: get(row, "shared_writers")?,
        state: word(row, "state", volume_state)?,
        group_id: get(row, "group_id")?,
        project_id: get(row, "project_id")?,
        used_bytes: get(row, "used_bytes")?,
        unshared_files: get(row, "unshared_files")?,
        measured_at: get(row, "measured_at")?,
        delete_after: get(row, "delete_after")?,
    })
}

fn mount_from(row: &PgRow) -> StoreResult<VolumeMountRow> {
    Ok(VolumeMountRow {
        volume_id: parsed(row, "volume_id")?,
        space_id: parsed(row, "space_id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        path: get(row, "path")?,
        read_only: get(row, "read_only")?,
    })
}

fn former_from(row: &PgRow) -> StoreResult<FormerUser> {
    Ok(FormerUser {
        volume_id: parsed(row, "volume_id")?,
        space_id: parsed(row, "space_id")?,
        wrote: get(row, "wrote")?,
        wanted: get(row, "wanted")?,
        ended_at: get(row, "ended_at")?,
        why: word(row, "why", mount_end)?,
    })
}

fn mounted_from(row: &PgRow) -> StoreResult<(VolumeMountRow, Volume)> {
    let volume = volume_from(row)?;
    let mount = VolumeMountRow {
        volume_id: volume.id,
        space_id: parsed(row, "space_id")?,
        created_at: get(row, "mounted_at")?,
        updated_at: get(row, "mount_updated_at")?,
        revision: get(row, "mount_revision")?,
        path: get(row, "path")?,
        read_only: get(row, "read_only")?,
    };
    Ok((mount, volume))
}

fn sums_from(row: &PgRow) -> StoreResult<VolumeSums> {
    Ok(VolumeSums {
        count: get(row, "volumes")?,
        galaxy: get(row, "quota_used")?,
        all: get(row, "quota_of_all")?,
    })
}

impl VolumeRepo for PgStore {
    async fn insert_volume(&self, volume: &Volume, room: Option<u64>) -> StoreResult<()> {
        volume.refuse_not_new()?;
        let id = volume.id.to_string();
        with_retry!(self, "insert_volume", |tx| {
            tx.guard_keys(&[VOLUMES]).await?;
            let galaxy = lock_galaxy(tx, &volume.galaxy_id.to_string()).await?;
            let stored = tx.optional(sql(VOLUME).bind(&id), volume_from).await?;
            if stored.is_some() {
                return Ok(End::Rollback(repeated_insert(stored, volume)));
            }
            let sums = sums(tx, volume.galaxy_id).await?;
            sums.refuse_more(&galaxy, volume.quota_bytes, room)?;
            tx.execute(
                sql(
                    "INSERT INTO galaxy_volumes (id, created_at, updated_at, revision, galaxy_id,
                        name, kind, backend, quota_bytes, method, shared_writers, state)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                )
                .bind(&id)
                .bind(volume.created_at)
                .bind(volume.updated_at)
                .bind(volume.revision)
                .bind(volume.galaxy_id.to_string())
                .bind(&volume.name)
                .bind(&volume.kind)
                .bind(&volume.backend)
                .bind(volume.quota_bytes)
                .bind(quota_method_text(volume.method))
                .bind(volume.shared_writers)
                .bind(volume_state_text(volume.state)),
            )
            .await?;
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn allocate_volume_group(
        &self,
        id: VolumeId,
        first: u32,
        last: u32,
    ) -> StoreResult<Option<u32>> {
        with_retry!(self, "allocate_volume_group", |tx| {
            tx.guard_keys(&[VOLUMES]).await?;
            let mut volume = lock_volume(tx, id).await?;
            if let Some(group) = volume.allocated_group()? {
                return Ok(End::Rollback(Some(group)));
            }
            let taken = tx
                .all(
                    sql("SELECT DISTINCT group_id FROM galaxy_volumes
                         WHERE kind = $1 AND backend IS NOT DISTINCT FROM $2
                           AND group_id BETWEEN $3 AND $4
                         ORDER BY group_id")
                    .bind(&volume.kind)
                    .bind(&volume.backend)
                    .bind(i64::from(first))
                    .bind(i64::from(last)),
                    |row| get(row, "group_id"),
                )
                .await?;
            let Some(group) = lowest_free(first, last, &taken) else {
                return Ok(End::Rollback(None));
            };
            volume.group_id = Some(i64::from(group));
            write_volume(tx, &volume).await?;
            Ok(End::Commit(Some(group)))
        })
    }

    async fn volume(&self, id: VolumeId) -> StoreResult<Option<Volume>> {
        self.fetch_opt(sql(VOLUME).bind(id.to_string()), volume_from)
            .await
    }

    async fn volume_by_name(&self, galaxy: GalaxyId, name: &str) -> StoreResult<Option<Volume>> {
        self.fetch_opt(
            sql("SELECT * FROM galaxy_volumes WHERE galaxy_id = $1 AND name = $2")
                .bind(galaxy.to_string())
                .bind(name),
            volume_from,
        )
        .await
    }

    async fn volumes_of(&self, galaxy: GalaxyId) -> StoreResult<Vec<Volume>> {
        self.fetch_list(
            sql("SELECT * FROM galaxy_volumes WHERE galaxy_id = $1 ORDER BY name")
                .bind(galaxy.to_string()),
            volume_from,
        )
        .await
    }

    async fn volumes_in(&self, states: &[VolumeState]) -> StoreResult<Vec<Volume>> {
        let states: Vec<&str> = states
            .iter()
            .copied()
            .filter_map(volume_state_text)
            .collect();
        self.fetch_list(
            sql("SELECT * FROM galaxy_volumes WHERE state = ANY($1) ORDER BY created_at, id")
                .bind(states),
            volume_from,
        )
        .await
    }

    async fn step_volume(
        &self,
        id: VolumeId,
        from: VolumeState,
        step: VolumeStep,
        now: Millis,
    ) -> StoreResult<Volume> {
        with_retry!(self, "step_volume", |tx| {
            tx.guard_keys(&[VOLUMES]).await?;
            let before = lock_volume(tx, id).await?;
            let Some(after) = before.clone().stepped(from, step, now)? else {
                tx.execute(sql(FORGET_VOLUME).bind(id.to_string())).await?;
                tx.execute(sql(DELETE_VOLUME).bind(id.to_string())).await?;
                return Ok(End::Commit(before));
            };
            if matches!(step, VolumeStep::Made { .. }) {
                refuse_taken_ids(tx, &after).await?;
            }
            write_volume(tx, &after).await?;
            Ok(End::Commit(after))
        })
    }

    async fn resize_volume(
        &self,
        id: VolumeId,
        revision: i64,
        quota: u64,
        room: Option<u64>,
        now: Millis,
    ) -> StoreResult<Volume> {
        with_retry!(self, "resize_volume", |tx| {
            tx.guard_keys(&[VOLUMES]).await?;
            // A volume stays in its galaxy, which is locked before it.
            let read = tx
                .optional(sql(VOLUME).bind(id.to_string()), volume_from)
                .await?
                .ok_or(StoreError::NotFound)?;
            let galaxy = lock_galaxy(tx, &read.galaxy_id.to_string()).await?;
            let volume = lock_volume(tx, id).await?;
            let (after, more) = volume.resized(revision, quota, now)?;
            if more > 0 {
                let sums = sums(tx, after.galaxy_id).await?;
                sums.refuse_growth(&galaxy, more, room)?;
            }
            write_volume(tx, &after).await?;
            Ok(End::Commit(after))
        })
    }

    async fn set_shared_writers(
        &self,
        id: VolumeId,
        revision: i64,
        on: bool,
        now: Millis,
    ) -> StoreResult<Volume> {
        with_retry!(self, "set_shared_writers", |tx| {
            let before = guard_volume(tx, id).await?;
            let mounts = mounts_in(tx, MOUNTS_OF_VOLUME, &id.to_string()).await?;
            let former = tx
                .all(sql(FORMER_USERS).bind(id.to_string()), former_from)
                .await?;
            let after = before.shared(revision, on, &writers_of(&mounts), &former, now)?;
            write_volume(tx, &after).await?;
            Ok(End::Commit(after))
        })
    }

    async fn delete_volume(
        &self,
        id: VolumeId,
        revision: i64,
        delete_after: Millis,
        now: Millis,
    ) -> StoreResult<Volume> {
        with_retry!(self, "delete_volume", |tx| {
            let before = guard_volume(tx, id).await?;
            let mounts = mounts_in(tx, MOUNTS_OF_VOLUME, &id.to_string()).await?;
            let after = before.deleted(revision, !mounts.is_empty(), delete_after, now)?;
            write_volume(tx, &after).await?;
            Ok(End::Commit(after))
        })
    }

    async fn restore_volume(
        &self,
        id: VolumeId,
        revision: i64,
        now: Millis,
    ) -> StoreResult<Volume> {
        with_retry!(self, "restore_volume", |tx| {
            let after = guard_volume(tx, id).await?.restored(revision, now)?;
            write_volume(tx, &after).await?;
            Ok(End::Commit(after))
        })
    }

    async fn put_mount(&self, mount: &VolumeMountRow, space_revision: i64) -> StoreResult<Space> {
        let id = mount.space_id.to_string();
        with_retry!(self, "put_mount", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            let space = tx
                .optional(sql(SPACE).bind(&id), space_from)
                .await?
                .ok_or(StoreError::NotFound)?;
            // Under its lock no other space becomes a writer, and the
            // volume is not deleted.
            let volume = lock_volume(tx, mount.volume_id).await?;
            let kind = kind_of(tx, space.backend.as_deref()).await?;
            let of_space = mounts_in(tx, MOUNTS_OF_SPACE, &id).await?;
            let writes = writes_now(&of_space, volume.id);
            let new = MountFacts {
                space: &space,
                kind: kind.as_deref(),
                busy: work_under_way(tx, &id, mount.updated_at).await?,
                volume: &volume,
                of_space: &of_space,
                of_volume: &mounts_in(tx, MOUNTS_OF_VOLUME, &volume.id.to_string()).await?,
                former: &tx
                    .all(sql(FORMER_USERS).bind(volume.id.to_string()), former_from)
                    .await?,
            }
            .refuse(mount, space_revision)?;
            if !new {
                return Ok(End::Rollback(space));
            }
            // Raised first: the units of the numbers before have the mount as
            // it was.
            let space = raise_space(tx, &id, mount.updated_at).await?;
            if mount.read_only && writes {
                let why = MountEnd::ReadOnly;
                remember(tx, &id, Some(volume.id), mount.updated_at, why).await?;
            }
            tx.execute(
                sql(
                    "INSERT INTO volume_mounts (volume_id, space_id, created_at, updated_at,
                        revision, path, read_only)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)
                     ON CONFLICT (volume_id, space_id) DO UPDATE SET path = excluded.path,
                        read_only = excluded.read_only, updated_at = excluded.updated_at,
                        revision = volume_mounts.revision + 1",
                )
                .bind(volume.id.to_string())
                .bind(&id)
                .bind(mount.created_at)
                .bind(mount.updated_at)
                .bind(mount.revision)
                .bind(&mount.path)
                .bind(mount.read_only),
            )
            .await?;
            Ok(End::Commit(space))
        })
    }

    async fn delete_mount(
        &self,
        volume: VolumeId,
        space: SpaceId,
        space_revision: i64,
        now: Millis,
    ) -> StoreResult<Space> {
        let id = space.to_string();
        with_retry!(self, "delete_mount", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            let space = tx
                .optional(sql(SPACE).bind(&id), space_from)
                .await?
                .ok_or(StoreError::NotFound)?;
            if space.revision != space_revision {
                return Err(StoreError::Conflict.into());
            }
            let space = raise_space(tx, &id, now).await?;
            remember(tx, &id, Some(volume), now, MountEnd::Unmounted).await?;
            let ended = tx
                .execute(
                    sql("DELETE FROM volume_mounts WHERE volume_id = $1 AND space_id = $2")
                        .bind(volume.to_string())
                        .bind(&id),
                )
                .await?;
            if ended == 0 {
                return Err(StoreError::NotFound.into());
            }
            Ok(End::Commit(space))
        })
    }

    async fn mounts_of_space(&self, space: SpaceId) -> StoreResult<Vec<(VolumeMountRow, Volume)>> {
        self.fetch_list(sql(MOUNTED).bind(space.to_string()), mounted_from)
            .await
    }

    async fn mounts_of_volume(&self, volume: VolumeId) -> StoreResult<Vec<VolumeMountRow>> {
        self.fetch_list(sql(MOUNTS_OF_VOLUME).bind(volume.to_string()), mount_from)
            .await
    }

    async fn former_users(&self, volume: Option<VolumeId>) -> StoreResult<Vec<FormerUser>> {
        self.fetch_list(
            sql(FORMER_USERS).bind(volume.map(|id| id.to_string())),
            former_from,
        )
        .await
    }

    async fn forget_former_user(&self, user: &FormerUser) -> StoreResult<bool> {
        with_retry!(self, "forget_former_user", |tx| {
            let forgotten = tx
                .execute(
                    sql(FORGET_FORMER_USER)
                        .bind(user.volume_id.to_string())
                        .bind(user.space_id.to_string())
                        .bind(user.wrote)
                        .bind(user.wanted)
                        .bind(user.ended_at),
                )
                .await?;
            Ok(End::Commit(forgotten > 0))
        })
    }
}

/// Locks a volume and reads it under the lock, after the method's own guard.
async fn lock_volume(tx: &mut Tx<'_>, id: VolumeId) -> TxResult<Volume> {
    tx.lock_ids(sql(LOCK_VOLUME).bind(id.to_string())).await?;
    read_volume(tx, id).await
}

/// As [`lock_volume`], for a write whose guard is the volume.
async fn guard_volume(tx: &mut Tx<'_>, id: VolumeId) -> TxResult<Volume> {
    tx.guard_row(sql(LOCK_VOLUME).bind(id.to_string())).await?;
    read_volume(tx, id).await
}

async fn read_volume(tx: &mut Tx<'_>, id: VolumeId) -> TxResult<Volume> {
    Ok(tx
        .optional(sql(VOLUME).bind(id.to_string()), volume_from)
        .await?
        .ok_or(StoreError::NotFound)?)
}

async fn mounts_in(tx: &mut Tx<'_>, text: &'static str, id: &str) -> TxResult<Vec<VolumeMountRow>> {
    tx.all(sql(text).bind(id), mount_from).await
}

/// The volumes of a galaxy, and the quotas of all, under `VOLUMES`.
async fn sums(tx: &mut Tx<'_>, galaxy: GalaxyId) -> TxResult<VolumeSums> {
    tx.one(
        sql("SELECT COUNT(*) AS volumes,
                COALESCE(SUM(quota_bytes), 0)::bigint AS quota_used,
                (SELECT COALESCE(SUM(quota_bytes), 0) FROM galaxy_volumes)::bigint AS quota_of_all
             FROM galaxy_volumes WHERE galaxy_id = $1")
        .bind(galaxy.to_string()),
        sums_from,
    )
    .await
}

/// Refuses a group that another volume of the kind and the backend has, and
/// a project that another volume has, under `VOLUMES`.
async fn refuse_taken_ids(tx: &mut Tx<'_>, volume: &Volume) -> TxResult<()> {
    let taken = tx
        .optional(
            sql("SELECT 1 FROM galaxy_volumes WHERE id <> $1
                   AND ((kind = $2 AND backend IS NOT DISTINCT FROM $3 AND group_id = $4)
                     OR project_id = $5)
                 LIMIT 1")
            .bind(volume.id.to_string())
            .bind(&volume.kind)
            .bind(&volume.backend)
            .bind(volume.group_id)
            .bind(volume.project_id),
            |_| Ok(()),
        )
        .await?;
    if taken.is_some() {
        Err(StoreError::VolumeIdTaken.into())
    } else {
        Ok(())
    }
}

/// Stores what a change may have changed of a volume whose row is locked.
async fn write_volume(tx: &mut Tx<'_>, volume: &Volume) -> TxResult<()> {
    tx.execute(
        sql(
            "UPDATE galaxy_volumes SET updated_at = $1, revision = $2, quota_bytes = $3,
                shared_writers = $4, state = $5, group_id = $6, project_id = $7,
                used_bytes = $8, unshared_files = $9, measured_at = $10, delete_after = $11
             WHERE id = $12",
        )
        .bind(volume.updated_at)
        .bind(volume.revision)
        .bind(volume.quota_bytes)
        .bind(volume.shared_writers)
        .bind(volume_state_text(volume.state))
        .bind(volume.group_id)
        .bind(volume.project_id)
        .bind(volume.used_bytes)
        .bind(volume.unshared_files)
        .bind(volume.measured_at)
        .bind(volume.delete_after)
        .bind(volume.id.to_string()),
    )
    .await
    .map(|_| ())
}

/// The kind of a backend; `None` for no name and for one that is not
/// recorded.
async fn kind_of(tx: &mut Tx<'_>, name: Option<&str>) -> TxResult<Option<String>> {
    tx.optional(
        sql("SELECT kind FROM backends WHERE name = $1").bind(name),
        |row| get(row, "kind"),
    )
    .await
}

/// Refuses to give a space, whose row is locked, the backend `to` while it
/// mounts a volume that `to` does not keep (GX-24).
pub(super) async fn refuse_mounts_elsewhere(
    tx: &mut Tx<'_>,
    space: &str,
    to: &str,
) -> TxResult<()> {
    let mounts = tx.all(sql(MOUNTED).bind(space), mounted_from).await?;
    if mounts.is_empty() {
        return Ok(());
    }
    let kind = kind_of(tx, Some(to)).await?;
    for (_, volume) in &mounts {
        volume.refuse_backend(Some(to), kind.as_deref())?;
    }
    Ok(())
}

/// The mount of `volume` in the space, or every mount, ends or narrows, and
/// the space's number was raised in this transaction: its units of before
/// are remembered. To be called while the mounts still stand.
pub(super) async fn remember(
    tx: &mut Tx<'_>,
    space: &str,
    volume: Option<VolumeId>,
    now: Millis,
    why: MountEnd,
) -> TxResult<()> {
    store_former(tx, space, volume, 1, now, why).await
}

/// The space is being deleted, with its mounts: as [`remember`], for every
/// row that it has.
pub(super) async fn remember_deleted(tx: &mut Tx<'_>, space: &str, now: Millis) -> TxResult<()> {
    let why = MountEnd::Deleted;
    store_former(tx, space, None, 0, now, why).await?;
    tx.execute(
        sql(FORMER_USERS_DELETED)
            .bind(space)
            .bind(now)
            .bind(mount_end_text(why)),
    )
    .await?;
    Ok(())
}

async fn store_former(
    tx: &mut Tx<'_>,
    space: &str,
    volume: Option<VolumeId>,
    raised: i64,
    now: Millis,
    why: MountEnd,
) -> TxResult<()> {
    tx.execute(
        sql(REMEMBER_FORMER_USER)
            .bind(space)
            .bind(volume.map(|id| id.to_string()))
            .bind(raised)
            .bind(now)
            .bind(mount_end_text(why)),
    )
    .await?;
    Ok(())
}

/// The mounts of a space whose row is locked changed: its revision and its
/// `wanted` number rise (GX-61), and the space is answered as stored.
async fn raise_space(tx: &mut Tx<'_>, id: &str, now: Millis) -> TxResult<Space> {
    tx.execute(
        sql("UPDATE spaces SET updated_at = $1, revision = revision + 1 WHERE id = $2")
            .bind(now)
            .bind(id),
    )
    .await?;
    super::placement::raise_in(tx, id).await?;
    tx.one(sql(SPACE).bind(id), space_from).await
}
