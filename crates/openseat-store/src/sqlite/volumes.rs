//! `galaxy_volumes` and `volume_mounts` (migration 40).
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
    Millis, MountFacts, Space, Volume, VolumeMountRow, VolumeState, VolumeStep, VolumeSums,
    lowest_free, quota_method, quota_method_text, volume_state, volume_state_text,
};
use crate::repo::{StoreError, StoreResult, VolumeRepo};
use openseat_types::id::{GalaxyId, SpaceId, VolumeId};
use sqlx::SqliteConnection;
use sqlx::sqlite::SqliteRow;

const VOLUME: &str = "SELECT * FROM galaxy_volumes WHERE id = ?";
const DELETE_VOLUME: &str = "DELETE FROM galaxy_volumes WHERE id = ?";
const MOUNTS_OF_SPACE: &str = "SELECT * FROM volume_mounts WHERE space_id = ? ORDER BY path";
const MOUNTS_OF_VOLUME: &str = "SELECT * FROM volume_mounts WHERE volume_id = ? ORDER BY space_id";
/// The mounts of a space, each with its volume, by path.
const MOUNTED: &str = "SELECT v.*, m.space_id, m.path, m.read_only, m.created_at AS mounted_at,
        m.updated_at AS mount_updated_at, m.revision AS mount_revision
     FROM volume_mounts m JOIN galaxy_volumes v ON v.id = m.volume_id
     WHERE m.space_id = ? ORDER BY m.path";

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
        let writers = mounts.iter().filter(|mount| !mount.read_only).count();
        let after = before.shared(revision, on, writers, now)?;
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
        let new = MountFacts {
            space: &space,
            kind: kind.as_deref(),
            busy: work_under_way(&mut tx, &id, mount.updated_at).await?,
            volume: &volume,
            of_space: &mounts_in(&mut tx, MOUNTS_OF_SPACE, &id).await?,
            of_volume: &mounts_in(&mut tx, MOUNTS_OF_VOLUME, &volume.id.to_string()).await?,
        }
        .refuse(mount, space_revision)?;
        if !new {
            return Ok(space);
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
        let space = raise_space(&mut tx, &id, mount.updated_at).await?;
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
        let space = raise_space(&mut tx, &id, now).await?;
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
