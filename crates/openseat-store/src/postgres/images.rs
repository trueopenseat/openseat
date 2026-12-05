//! `images`: what the Hub found in each image id (stage 4.3, C81).

use super::tx::End;
use super::{PgStore, corrupt, get, sql, word};
use crate::model::{ImageRow, ImageState};
use crate::repo::{ImageRepo, StoreResult};
use sqlx::postgres::PgRow;

fn image_from(row: &PgRow) -> StoreResult<ImageRow> {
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

fn use_from(row: &PgRow) -> StoreResult<(u64, u64)> {
    let count = |column: &str| -> StoreResult<u64> {
        let n: i64 = get(row, column)?;
        u64::try_from(n).map_err(|_| corrupt("versions"))
    };
    Ok((count("versions")?, count("spaces")?))
}

impl ImageRepo for PgStore {
    async fn record_image(&self, image: &ImageRow) -> StoreResult<()> {
        // Kind R: one statement on the image's own row. The first record
        // stays; a later one changes only when it was checked and what
        // was found.
        with_retry!(self, "record_image", |tx| {
            tx.execute(
                sql(
                    "INSERT INTO images (image_id, name, backend, first_seen_at, checked_at, os,
                        os_version, arch, interpreters, tools, r_platform, state, reason)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
                     ON CONFLICT (image_id) DO UPDATE SET checked_at = EXCLUDED.checked_at,
                        state = EXCLUDED.state, reason = EXCLUDED.reason",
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
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn images(&self, backend: &str) -> StoreResult<Vec<ImageRow>> {
        self.fetch_list(
            sql("SELECT * FROM images WHERE backend = $1 ORDER BY first_seen_at, image_id")
                .bind(backend),
            image_from,
        )
        .await
    }

    async fn image(&self, image_id: &str) -> StoreResult<Option<ImageRow>> {
        self.fetch_opt(
            sql("SELECT * FROM images WHERE image_id = $1").bind(image_id),
            image_from,
        )
        .await
    }

    async fn image_use(&self, image_id: &str) -> StoreResult<(u64, u64)> {
        self.fetch_one(
            sql(
                "SELECT COUNT(*) AS versions, COUNT(DISTINCT space_id) AS spaces
                 FROM versions WHERE image_id = $1",
            )
            .bind(image_id),
            use_from,
        )
        .await
    }
}
