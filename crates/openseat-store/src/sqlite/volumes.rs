//! `galaxy_volumes` and `volume_mounts` (migration 40), and
//! `volume_former_users` (migration 41).
//!
//! Every write runs in one transaction of the one writer, so what it reads
//! is what it decides on. What each change does to a row, and what refuses a
//! mount, is in [`crate::model`], the same for both databases.

use super::galaxies::{galaxy_in, work_under_way};
use super::spaces::{SPACE, refuse_elsewhere, space_from};
use super::{
    SqliteStore, execute, fetch_list, fetch_opt, get, map_error, parsed, repeated_insert, word,
};
use crate::model::{
    FormerUser, Millis, MountEnd, MountFacts, Space, Volume, VolumeMountRow, VolumeState,
    VolumeStep, VolumeSums, lowest_free, mount_end, mount_end_text, quota_method,
    quota_method_text, volume_state, volume_state_text, writers_of, writes_now,
};
use crate::repo::{StoreError, StoreResult, VolumeRepo};
use openseat_types::id::{GalaxyId, SpaceId, VolumeId};
use sqlx::SqliteConnection;
use sqlx::sqlite::SqliteRow;

const VOLUME: &str = "SELECT * FROM galaxy_volumes WHERE id = ?";
const DELETE_VOLUME: &str = "DELETE FROM galaxy_volumes WHERE id = ?";
const FORGET_VOLUME: &str = "DELETE FROM volume_former_users WHERE volume_id = ?";
const MOUNTS_OF_SPACE: &str = "SELECT * FROM volume_mounts WHERE space_id = ? ORDER BY path";
const MOUNTS_OF_VOLUME: &str = "SELECT * FROM volume_mounts WHERE volume_id = ? ORDER BY space_id";
/// The mounts of a space, each with its volume, by path.
const MOUNTED: &str = "SELECT v.*, m.space_id, m.path, m.read_only, m.created_at AS mounted_at,
        m.updated_at AS mount_updated_at, m.revision AS mount_revision
     FROM volume_mounts m JOIN galaxy_volumes v ON v.id = m.volume_id
     WHERE m.space_id = ? ORDER BY m.path";

const FORMER_USERS: &str = "SELECT * FROM volume_former_users
     WHERE ?1 IS NULL OR volume_id = ?1 ORDER BY ended_at, volume_id, space_id, wrote";
/// Stores who may still have a volume by the mounts of the space that end or
/// narrow with this transaction: those of one volume, or all. The number is
/// the last one before the write, so a write that raises it does so first;
/// no unit of a later number reads the mounts of before.
const REMEMBER_FORMER_USER: &str = "INSERT INTO volume_former_users
        (volume_id, space_id, wrote, wanted, ended_at, why)
     SELECT m.volume_id, m.space_id, NOT m.read_only,
        COALESCE((SELECT wanted FROM space_placement WHERE space_id = ?1), 0) - ?3, ?4, ?5
     FROM volume_mounts m WHERE m.space_id = ?1 AND (?2 IS NULL OR m.volume_id = ?2)
     ORDER BY m.volume_id
     ON CONFLICT (volume_id, space_id, wrote) DO UPDATE SET wanted = excluded.wanted,
        ended_at = excluded.ended_at, why = excluded.why";
/// The rows that a deleted space had count from its deletion on.
const FORMER_USERS_DELETED: &str = "UPDATE volume_former_users SET ended_at = ?2, why = ?3
     WHERE space_id = ?1";
/// Only the row that was read.
const FORGET_FORMER_USER: &str = "DELETE FROM volume_former_users
     WHERE volume_id = ?1 AND space_id = ?2 AND wrote = ?3 AND wanted = ?4 AND ended_at = ?5";

async fn former_in(tx: &mut SqliteConnection, id: VolumeId) -> StoreResult<Vec<FormerUser>> {
    sqlx::query(FORMER_USERS)
        .bind(id.to_string())
        .fetch_all(tx)
        .await
        .map_err(map_error)?
        .iter()
        .map(former_from)
        .collect()
}

fn volume_from(row: &SqliteRow) -> StoreResult<Volume> {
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

fn mount_from(row: &SqliteRow) -> StoreResult<VolumeMountRow> {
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

fn former_from(row: &SqliteRow) -> StoreResult<FormerUser> {
    Ok(FormerUser {
        volume_id: parsed(row, "volume_id")?,
        space_id: parsed(row, "space_id")?,
        wrote: get(row, "wrote")?,
        wanted: get(row, "wanted")?,
        ended_at: get(row, "ended_at")?,
        why: word(row, "why", mount_end)?,
    })
}

fn mounted_from(row: &SqliteRow) -> StoreResult<(VolumeMountRow, Volume)> {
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

fn sums_from(row: &SqliteRow) -> StoreResult<VolumeSums> {
    Ok(VolumeSums {
        count: get(row, "volumes")?,
        galaxy: get(row, "quota_used")?,
        all: get(row, "quota_of_all")?,
    })
}

async fn volumes_in(pool: &sqlx::SqlitePool, states: &[VolumeState]) -> StoreResult<Vec<Volume>> {
    let states: Vec<&str> = states
        .iter()
        .copied()
        .filter_map(volume_state_text)
        .collect();
    fetch_list(
        sqlx::query(
            "SELECT * FROM galaxy_volumes WHERE state IN (SELECT value FROM json_each(?))
             ORDER BY created_at, id",
        )
        .bind(serde_json::json!(states).to_string()),
        pool,
        volume_from,
    )
    .await
}

impl SqliteStore {
    /// [`VolumeRepo::volumes_in`] of the database at `path`, which is only
    /// read: none for a database that does not exist or that has no volumes
    /// yet.
    pub async fn read_volumes_in(
        path: &std::path::Path,
        states: &[VolumeState],
    ) -> StoreResult<Vec<Volume>> {
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let options = super::options_for_check(path).map_err(StoreError::Unavailable)?;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let has_table: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'
                 AND name = 'galaxy_volumes'",
            )
            .fetch_one(&pool)
            .await
            .map_err(map_error)?;
            if has_table == 0 {
                return Ok(Vec::new());
            }
            volumes_in(&pool, states).await
        }
        .await;
        super::close_pool(&pool).await;
        read
    }
}

impl VolumeRepo for SqliteStore {
    async fn insert_volume(&self, volume: &Volume, room: Option<u64>) -> StoreResult<()> {
        volume.refuse_not_new()?;
        let id = volume.id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let galaxy = galaxy_in(&mut tx, volume.galaxy_id).await?;
        let stored = fetch_opt(sqlx::query(VOLUME).bind(&id), &mut *tx, volume_from).await?;
        if stored.is_some() {
            return repeated_insert(stored, volume);
        }
        let sums = sums(&mut tx, volume.galaxy_id).await?;
        sums.refuse_more(&galaxy, volume.quota_bytes, room)?;
        execute(
            sqlx::query(
                "INSERT INTO galaxy_volumes (id, created_at, updated_at, revision, galaxy_id,
                    name, kind, backend, quota_bytes, method, shared_writers, state)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)
    }

    async fn allocate_volume_group(
        &self,
        id: VolumeId,
        first: u32,
        last: u32,
    ) -> StoreResult<Option<u32>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let mut volume = volume_in(&mut tx, id).await?;
        if let Some(group) = volume.allocated_group()? {
            return Ok(Some(group));
        }
        let taken = fetch_list(
            sqlx::query(
                "SELECT DISTINCT group_id FROM galaxy_volumes
                 WHERE kind = ? AND backend IS ? AND group_id BETWEEN ? AND ?
                 ORDER BY group_id",
            )
            .bind(&volume.kind)
            .bind(&volume.backend)
            .bind(i64::from(first))
            .bind(i64::from(last)),
            &mut *tx,
            |row| get(row, "group_id"),
        )
        .await?;
        let Some(group) = lowest_free(first, last, &taken) else {
            return Ok(None);
        };
        volume.group_id = Some(i64::from(group));
        write_volume(&mut tx, &volume).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Some(group))
    }

    async fn volume(&self, id: VolumeId) -> StoreResult<Option<Volume>> {
        fetch_opt(
            sqlx::query(VOLUME).bind(id.to_string()),
            &self.readers,
            volume_from,
        )
        .await
    }

    async fn volume_by_name(&self, galaxy: GalaxyId, name: &str) -> StoreResult<Option<Volume>> {
        fetch_opt(
            sqlx::query("SELECT * FROM galaxy_volumes WHERE galaxy_id = ? AND name = ?")
                .bind(galaxy.to_string())
                .bind(name),
            &self.readers,
            volume_from,
        )
        .await
    }

    async fn volumes_of(&self, galaxy: GalaxyId) -> StoreResult<Vec<Volume>> {
        fetch_list(
            sqlx::query("SELECT * FROM galaxy_volumes WHERE galaxy_id = ? ORDER BY name")
                .bind(galaxy.to_string()),
            &self.readers,
            volume_from,
        )
        .await
    }

    async fn volumes_in(&self, states: &[VolumeState]) -> StoreResult<Vec<Volume>> {
        volumes_in(&self.readers, states).await
    }

    async fn step_volume(
        &self,
        id: VolumeId,
        from: VolumeState,
        step: VolumeStep,
        now: Millis,
    ) -> StoreResult<Volume> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let before = volume_in(&mut tx, id).await?;
        let answer = match before.clone().stepped(from, step, now)? {
            Some(after) => {
                if matches!(step, VolumeStep::Made { .. }) {
                    refuse_taken_ids(&mut tx, &after).await?;
                }
                write_volume(&mut tx, &after).await?;
                after
            }
            None => {
                execute(sqlx::query(FORGET_VOLUME).bind(id.to_string()), &mut *tx).await?;
                execute(sqlx::query(DELETE_VOLUME).bind(id.to_string()), &mut *tx).await?;
                before
            }
        };
        tx.commit().await.map_err(map_error)?;
        Ok(answer)
    }

    async fn resize_volume(
        &self,
        id: VolumeId,
        revision: i64,
        quota: u64,
        room: Option<u64>,
        now: Millis,
    ) -> StoreResult<Volume> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let (after, more) = volume_in(&mut tx, id)
            .await?
            .resized(revision, quota, now)?;
        if more > 0 {
            let galaxy = galaxy_in(&mut tx, after.galaxy_id).await?;
            let sums = sums(&mut tx, after.galaxy_id).await?;
            sums.refuse_growth(&galaxy, more, room)?;
        }
        write_volume(&mut tx, &after).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(after)
    }

    async fn set_shared_writers(
        &self,
        id: VolumeId,
        revision: i64,
        on: bool,
        now: Millis,
    ) -> StoreResult<Volume> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let before = volume_in(&mut tx, id).await?;
        let mounts = mounts_in(&mut tx, MOUNTS_OF_VOLUME, &id.to_string()).await?;
        let former = former_in(&mut tx, id).await?;
        let after = before.shared(revision, on, &writers_of(&mounts), &former, now)?;
        write_volume(&mut tx, &after).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(after)
    }

    async fn delete_volume(
        &self,
        id: VolumeId,
        revision: i64,
        delete_after: Millis,
        now: Millis,
    ) -> StoreResult<Volume> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let before = volume_in(&mut tx, id).await?;
        let mounts = mounts_in(&mut tx, MOUNTS_OF_VOLUME, &id.to_string()).await?;
        let after = before.deleted(revision, !mounts.is_empty(), delete_after, now)?;
        write_volume(&mut tx, &after).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(after)
    }

    async fn restore_volume(
        &self,
        id: VolumeId,
        revision: i64,
        now: Millis,
    ) -> StoreResult<Volume> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let after = volume_in(&mut tx, id).await?.restored(revision, now)?;
        write_volume(&mut tx, &after).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(after)
    }

    async fn put_mount(&self, mount: &VolumeMountRow, space_revision: i64) -> StoreResult<Space> {
        let id = mount.space_id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_elsewhere(&mut tx, &id).await?;
        let space = fetch_opt(sqlx::query(SPACE).bind(&id), &mut *tx, space_from)
            .await?
            .ok_or(StoreError::NotFound)?;
        let volume = volume_in(&mut tx, mount.volume_id).await?;
        let kind = kind_of(&mut tx, space.backend.as_deref()).await?;
        let of_space = mounts_in(&mut tx, MOUNTS_OF_SPACE, &id).await?;
        let writes = writes_now(&of_space, volume.id);
        let new = MountFacts {
            space: &space,
            kind: kind.as_deref(),
            busy: work_under_way(&mut tx, &id, mount.updated_at).await?,
            volume: &volume,
            of_space: &of_space,
            of_volume: &mounts_in(&mut tx, MOUNTS_OF_VOLUME, &volume.id.to_string()).await?,
            former: &former_in(&mut tx, volume.id).await?,
        }
        .refuse(mount, space_revision)?;
        if !new {
            return Ok(space);
        }
        // Raised first: the units of the numbers before have the mount as
        // it was.
        let space = raise_space(&mut tx, &id, mount.updated_at).await?;
        if mount.read_only && writes {
            let why = MountEnd::ReadOnly;
            remember(&mut tx, &id, Some(volume.id), mount.updated_at, why).await?;
        }
        execute(
            sqlx::query(
                "INSERT INTO volume_mounts (volume_id, space_id, created_at, updated_at,
                    revision, path, read_only)
                 VALUES (?, ?, ?, ?, ?, ?, ?)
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
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(space)
    }

    async fn delete_mount(
        &self,
        volume: VolumeId,
        space: SpaceId,
        space_revision: i64,
        now: Millis,
    ) -> StoreResult<Space> {
        let id = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        refuse_elsewhere(&mut tx, &id).await?;
        let space = fetch_opt(sqlx::query(SPACE).bind(&id), &mut *tx, space_from)
            .await?
            .ok_or(StoreError::NotFound)?;
        if space.revision != space_revision {
            return Err(StoreError::Conflict);
        }
        let space = raise_space(&mut tx, &id, now).await?;
        remember(&mut tx, &id, Some(volume), now, MountEnd::Unmounted).await?;
        let ended = execute(
            sqlx::query("DELETE FROM volume_mounts WHERE volume_id = ? AND space_id = ?")
                .bind(volume.to_string())
                .bind(&id),
            &mut *tx,
        )
        .await?;
        if ended == 0 {
            return Err(StoreError::NotFound);
        }
        tx.commit().await.map_err(map_error)?;
        Ok(space)
    }

    async fn mounts_of_space(&self, space: SpaceId) -> StoreResult<Vec<(VolumeMountRow, Volume)>> {
        fetch_list(
            sqlx::query(MOUNTED).bind(space.to_string()),
            &self.readers,
            mounted_from,
        )
        .await
    }

    async fn mounts_of_volume(&self, volume: VolumeId) -> StoreResult<Vec<VolumeMountRow>> {
        fetch_list(
            sqlx::query(MOUNTS_OF_VOLUME).bind(volume.to_string()),
            &self.readers,
            mount_from,
        )
        .await
    }

    async fn former_users(&self, volume: Option<VolumeId>) -> StoreResult<Vec<FormerUser>> {
        fetch_list(
            sqlx::query(FORMER_USERS).bind(volume.map(|id| id.to_string())),
            &self.readers,
            former_from,
        )
        .await
    }

    async fn forget_former_user(&self, user: &FormerUser) -> StoreResult<bool> {
        let forgotten = execute(
            sqlx::query(FORGET_FORMER_USER)
                .bind(user.volume_id.to_string())
                .bind(user.space_id.to_string())
                .bind(user.wrote)
                .bind(user.wanted)
                .bind(user.ended_at),
            &self.writer,
        )
        .await?;
        Ok(forgotten > 0)
    }
}

async fn volume_in(conn: &mut SqliteConnection, id: VolumeId) -> StoreResult<Volume> {
    fetch_opt(
        sqlx::query(VOLUME).bind(id.to_string()),
        &mut *conn,
        volume_from,
    )
    .await?
    .ok_or(StoreError::NotFound)
}

async fn mounts_in(
    conn: &mut SqliteConnection,
    sql: &'static str,
    id: &str,
) -> StoreResult<Vec<VolumeMountRow>> {
    fetch_list(sqlx::query(sql).bind(id), &mut *conn, mount_from).await
}

/// The volumes of a galaxy, and the quotas of all.
async fn sums(conn: &mut SqliteConnection, galaxy: GalaxyId) -> StoreResult<VolumeSums> {
    let sums = fetch_opt(
        sqlx::query(
            "SELECT COUNT(*) AS volumes, COALESCE(SUM(quota_bytes), 0) AS quota_used,
                (SELECT COALESCE(SUM(quota_bytes), 0) FROM galaxy_volumes) AS quota_of_all
             FROM galaxy_volumes WHERE galaxy_id = ?",
        )
        .bind(galaxy.to_string()),
        &mut *conn,
        sums_from,
    )
    .await?;
    Ok(sums.unwrap_or_default())
}

/// Refuses a group that another volume of the kind and the backend has, and
/// a project that another volume has.
async fn refuse_taken_ids(conn: &mut SqliteConnection, volume: &Volume) -> StoreResult<()> {
    let taken = fetch_opt(
        sqlx::query(
            "SELECT 1 FROM galaxy_volumes WHERE id <> ?1
               AND ((kind = ?2 AND backend IS ?3 AND group_id = ?4) OR project_id = ?5)
             LIMIT 1",
        )
        .bind(volume.id.to_string())
        .bind(&volume.kind)
        .bind(&volume.backend)
        .bind(volume.group_id)
        .bind(volume.project_id),
        &mut *conn,
        |_| Ok(()),
    )
    .await?;
    if taken.is_some() {
        Err(StoreError::VolumeIdTaken)
    } else {
        Ok(())
    }
}

/// Stores what a change may have changed of a volume.
async fn write_volume(conn: &mut SqliteConnection, volume: &Volume) -> StoreResult<()> {
    execute(
        sqlx::query(
            "UPDATE galaxy_volumes SET updated_at = ?, revision = ?, quota_bytes = ?,
                shared_writers = ?, state = ?, group_id = ?, project_id = ?, used_bytes = ?,
                unshared_files = ?, measured_at = ?, delete_after = ?
             WHERE id = ?",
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
        &mut *conn,
    )
    .await
    .map(|_| ())
}

/// The kind of a backend; `None` for no name and for one that is not
/// recorded.
async fn kind_of(conn: &mut SqliteConnection, name: Option<&str>) -> StoreResult<Option<String>> {
    fetch_opt(
        sqlx::query("SELECT kind FROM backends WHERE name = ?").bind(name),
        &mut *conn,
        |row| get(row, "kind"),
    )
    .await
}

/// Refuses to give a space the backend `to` while it mounts a volume that
/// `to` does not keep (GX-24).
pub(super) async fn refuse_mounts_elsewhere(
    conn: &mut SqliteConnection,
    space: &str,
    to: &str,
) -> StoreResult<()> {
    let mounts = fetch_list(sqlx::query(MOUNTED).bind(space), &mut *conn, mounted_from).await?;
    if mounts.is_empty() {
        return Ok(());
    }
    let kind = kind_of(conn, Some(to)).await?;
    mounts
        .iter()
        .try_for_each(|(_, volume)| volume.refuse_backend(Some(to), kind.as_deref()))
}

/// The mount of `volume` in the space, or every mount, ends or narrows, and
/// the space's number was raised in this transaction: its units of before
/// are remembered. To be called while the mounts still stand.
pub(super) async fn remember(
    conn: &mut SqliteConnection,
    space: &str,
    volume: Option<VolumeId>,
    now: Millis,
    why: MountEnd,
) -> StoreResult<()> {
    execute(former(space, volume, 1, now, why), &mut *conn).await?;
    Ok(())
}

/// The space is being deleted, with its mounts: as [`remember`], for every
/// row that it has.
pub(super) async fn remember_deleted(
    conn: &mut SqliteConnection,
    space: &str,
    now: Millis,
) -> StoreResult<()> {
    let why = MountEnd::Deleted;
    execute(former(space, None, 0, now, why), &mut *conn).await?;
    let earlier = sqlx::query(FORMER_USERS_DELETED)
        .bind(space.to_owned())
        .bind(now)
        .bind(mount_end_text(why));
    execute(earlier, &mut *conn).await?;
    Ok(())
}

fn former(
    space: &str,
    volume: Option<VolumeId>,
    raised: i64,
    now: Millis,
    why: MountEnd,
) -> sqlx::query::Query<'static, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'static>> {
    sqlx::query(REMEMBER_FORMER_USER)
        .bind(space.to_owned())
        .bind(volume.map(|id| id.to_string()))
        .bind(raised)
        .bind(now)
        .bind(mount_end_text(why))
}

/// The mounts of a space changed: its revision and its `wanted` number rise
/// (GX-61), and the space is answered as stored.
async fn raise_space(conn: &mut SqliteConnection, id: &str, now: Millis) -> StoreResult<Space> {
    execute(
        sqlx::query("UPDATE spaces SET updated_at = ?, revision = revision + 1 WHERE id = ?")
            .bind(now)
            .bind(id),
        &mut *conn,
    )
    .await?;
    super::placement::raise_in(conn, id).await?;
    fetch_opt(sqlx::query(SPACE).bind(id), &mut *conn, space_from)
        .await?
        .ok_or(StoreError::NotFound)
}
