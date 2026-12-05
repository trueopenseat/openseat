//! `images`: what the Hub found in each image id (stage 4.3, C81).

use super::{SqliteStore, corrupt, execute, fetch_list, fetch_opt, get, map_error, word};
use crate::model::{ImageRow, ImageState};
use crate::repo::{ImageRepo, StoreResult};
use sqlx::sqlite::SqliteRow;

fn image_from(row: &SqliteRow) -> StoreResult<ImageRow> {
    Ok(ImageRow {
        image_id: get(row, "image_id")?,
        name: get(row, "name")?,
        backend: get(row, "backend")?,
        first_seen_at: get(row, "first_seen_at")?,
        checked_at: get(row, "checked_at")?,
        os: get(row, "os")?,
        os_version: get(row, "os_version")?,
        arch: get(row, "arch")?,
        interpreters: get(row, "interpreters")?,
        tools: get(row, "tools")?,
        r_platform: get(row, "r_platform")?,
        state: word(row, "state", ImageState::parse)?,
        reason: get(row, "reason")?,
    })
}

impl ImageRepo for SqliteStore {
    async fn record_image(&self, image: &ImageRow) -> StoreResult<()> {
        execute(
            sqlx::query(
                "INSERT INTO images (image_id, name, backend, first_seen_at, checked_at, os,
                    os_version, arch, interpreters, tools, r_platform, state, reason)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (image_id) DO UPDATE SET checked_at = excluded.checked_at,
                    state = excluded.state, reason = excluded.reason",
            )
            .bind(&image.image_id)
            .bind(&image.name)
            .bind(&image.backend)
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

    async fn image(&self, image_id: &str) -> StoreResult<Option<ImageRow>> {
        fetch_opt(
            sqlx::query("SELECT * FROM images WHERE image_id = ?").bind(image_id),
            &self.readers,
            image_from,
        )
        .await
    }

    async fn image_use(&self, image_id: &str) -> StoreResult<(u64, u64)> {
        let (versions, spaces): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COUNT(DISTINCT space_id) FROM versions WHERE image_id = ?",
        )
        .bind(image_id)
        .fetch_one(&self.readers)
        .await
        .map_err(map_error)?;
        let count = |n: i64| u64::try_from(n).map_err(|_| corrupt("versions", &n.to_string()));
        Ok((count(versions)?, count(spaces)?))
    }
}
