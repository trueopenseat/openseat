//! `images`: what the Hub found in each image id on a backend (stage 4.3,
//! C81, C125(6)).

use super::{SqliteStore, corrupt, execute, fetch_list, fetch_opt, get, map_error, word};
use crate::model::{ImageRow, ImageUseCount, StoredImageState};
use crate::repo::{ImageRepo, StoreResult};
use sqlx::sqlite::SqliteRow;

fn image_from(row: &SqliteRow) -> StoreResult<ImageRow> {
    Ok(ImageRow {
        backend: get(row, "backend")?,
        image_id: get(row, "image_id")?,
        name: get(row, "name")?,
        first_seen_at: get(row, "first_seen_at")?,
        checked_at: get(row, "checked_at")?,
        os: get(row, "os")?,
        os_version: get(row, "os_version")?,
        arch: get(row, "arch")?,
        interpreters: get(row, "interpreters")?,
        tools: get(row, "tools")?,
        r_platform: get(row, "r_platform")?,
        state: word(row, "state", StoredImageState::parse)?,
        reason: get(row, "reason")?,
    })
}

impl ImageRepo for SqliteStore {
    async fn record_image(&self, image: &ImageRow) -> StoreResult<()> {
        execute(
            sqlx::query(
                "INSERT INTO images (backend, image_id, name, first_seen_at, checked_at, os,
                    os_version, arch, interpreters, tools, r_platform, state, reason)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (backend, image_id) DO UPDATE SET checked_at = excluded.checked_at,
                    state = excluded.state, reason = excluded.reason",
            )
            .bind(&image.backend)
            .bind(&image.image_id)
            .bind(&image.name)
            .bind(image.first_seen_at)
            .bind(image.checked_at)
            .bind(&image.os)
            .bind(&image.os_version)
            .bind(&image.arch)
            .bind(&image.interpreters)
            .bind(&image.tools)
            .bind(&image.r_platform)
            .bind(image.state.as_str())
            .bind(&image.reason),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn images(&self, backend: &str) -> StoreResult<Vec<ImageRow>> {
        fetch_list(
            sqlx::query("SELECT * FROM images WHERE backend = ? ORDER BY first_seen_at, image_id")
                .bind(backend),
            &self.readers,
            image_from,
        )
        .await
    }

    async fn image(&self, backend: &str, image_id: &str) -> StoreResult<Option<ImageRow>> {
        fetch_opt(
            sqlx::query("SELECT * FROM images WHERE backend = ? AND image_id = ?")
                .bind(backend)
                .bind(image_id),
            &self.readers,
            image_from,
        )
        .await
    }

    async fn image_use(&self, image_id: &str) -> StoreResult<ImageUseCount> {
        let (versions, active_spaces, environments): (i64, i64, i64) = sqlx::query_as(USE)
            .bind(image_id)
            .fetch_one(&self.readers)
            .await
            .map_err(map_error)?;
        let count = |n: i64| u64::try_from(n).map_err(|_| corrupt("versions", &n.to_string()));
        Ok(ImageUseCount {
            versions: count(versions)?,
            active_spaces: count(active_spaces)?,
            environments: count(environments)?,
        })
    }

    async fn images_needed(&self) -> StoreResult<Vec<String>> {
        sqlx::query_scalar(NEEDED)
            .fetch_all(&self.readers)
            .await
            .map_err(map_error)
    }

    async fn versions_stored(&self) -> StoreResult<bool> {
        let any: i64 = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM versions)")
            .fetch_one(&self.readers)
            .await
            .map_err(map_error)?;
        Ok(any != 0)
    }

    async fn forget_images(&self, backend: &str, on_host: &[String]) -> StoreResult<u64> {
        // One writer: the rows read and the rows deleted are one step.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let ids: Vec<String> = sqlx::query_scalar(FORGETTABLE)
            .bind(backend)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_error)?;
        let mut gone = 0;
        for id in ids.iter().filter(|id| !on_host.contains(id)) {
            gone += execute(
                sqlx::query("DELETE FROM images WHERE backend = ? AND image_id = ?")
                    .bind(backend)
                    .bind(id),
                &mut *tx,
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(gone)
    }
}

/// What refers to one image id (`?1`).
pub(super) const USE: &str =
    "SELECT (SELECT COUNT(*) FROM versions WHERE image_id = ?1) AS versions,
       (SELECT COUNT(*) FROM spaces JOIN versions ON versions.id = spaces.active_version_id
         WHERE versions.image_id = ?1) AS active_spaces,
       (SELECT COUNT(*) FROM environments WHERE image_id = ?1) AS environments";

/// The image ids versions and environments refer to.
pub(super) const NEEDED: &str = "SELECT image_id FROM versions WHERE image_id IS NOT NULL
    UNION SELECT image_id FROM environments WHERE image_id IS NOT NULL
    ORDER BY image_id";

/// The ids of a backend's rows that no version and no environment refers
/// to.
pub(super) const FORGETTABLE: &str = "SELECT image_id FROM images WHERE backend = ?1
    AND NOT EXISTS (SELECT 1 FROM versions WHERE versions.image_id = images.image_id)
    AND NOT EXISTS (SELECT 1 FROM environments WHERE environments.image_id = images.image_id)
    ORDER BY image_id";
