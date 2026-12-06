//! `images`: what the Hub found in each image id on a backend (stage 4.3,
//! C81, C125(6)).

use super::tx::End;
use super::{PgStore, corrupt, get, sql, word};
use crate::model::{ImageRow, ImageUseCount, StoredImageState};
use crate::repo::{ImageRepo, StoreResult};
use sqlx::postgres::PgRow;

fn image_from(row: &PgRow) -> StoreResult<ImageRow> {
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

fn use_from(row: &PgRow) -> StoreResult<ImageUseCount> {
    let count = |column: &str| -> StoreResult<u64> {
        let n: i64 = get(row, column)?;
        u64::try_from(n).map_err(|_| corrupt("versions"))
    };
    Ok(ImageUseCount {
        versions: count("versions")?,
        active_spaces: count("active_spaces")?,
        environments: count("environments")?,
    })
}

impl ImageRepo for PgStore {
    async fn record_image(&self, image: &ImageRow) -> StoreResult<()> {
        // Kind R: one statement on the image's own row. The first record
        // stays; a later one changes only when it was checked and what
        // was found.
        with_retry!(self, "record_image", |tx| {
            tx.execute(
                sql(
                    "INSERT INTO images (backend, image_id, name, first_seen_at, checked_at, os,
                        os_version, arch, interpreters, tools, r_platform, state, reason)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
                     ON CONFLICT (backend, image_id) DO UPDATE SET
                        checked_at = EXCLUDED.checked_at, state = EXCLUDED.state,
                        reason = EXCLUDED.reason",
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

    async fn image(&self, backend: &str, image_id: &str) -> StoreResult<Option<ImageRow>> {
        self.fetch_opt(
            sql("SELECT * FROM images WHERE backend = $1 AND image_id = $2")
                .bind(backend)
                .bind(image_id),
            image_from,
        )
        .await
    }

    async fn image_use(&self, image_id: &str) -> StoreResult<ImageUseCount> {
        self.fetch_one(
            sql("SELECT (SELECT COUNT(*) FROM versions WHERE image_id = $1) AS versions,
                        (SELECT COUNT(*) FROM spaces JOIN versions ON versions.id = spaces.active_version_id
                          WHERE versions.image_id = $1) AS active_spaces,
                        (SELECT COUNT(*) FROM environments WHERE image_id = $1) AS environments")
            .bind(image_id),
            use_from,
        )
        .await
    }

    async fn images_needed(&self) -> StoreResult<Vec<String>> {
        self.fetch_list(
            sql("SELECT image_id FROM versions WHERE image_id IS NOT NULL
                 UNION SELECT image_id FROM environments WHERE image_id IS NOT NULL
                 ORDER BY image_id"),
            |row: &PgRow| get(row, "image_id"),
        )
        .await
    }

    async fn versions_stored(&self) -> StoreResult<bool> {
        self.fetch_one(
            sql("SELECT EXISTS (SELECT 1 FROM versions) AS stored"),
            |row: &PgRow| get(row, "stored"),
        )
        .await
    }

    async fn forget_images(&self, backend: &str, on_host: &[String]) -> StoreResult<u64> {
        // Kind R: one statement, whose condition is on the rows it
        // deletes.
        with_retry!(self, "forget_images", |tx| {
            let gone = tx
                .execute(sql(FORGET_IMAGES).bind(backend).bind(on_host))
                .await?;
            Ok(End::Commit(gone))
        })
    }
}

/// The rows of a backend whose id is not on the host and that no version
/// and no environment refers to.
pub(crate) const FORGET_IMAGES: &str = "DELETE FROM images WHERE backend = $1
    AND NOT (image_id = ANY($2))
    AND NOT EXISTS (SELECT 1 FROM versions WHERE versions.image_id = images.image_id)
    AND NOT EXISTS (SELECT 1 FROM environments WHERE environments.image_id = images.image_id)";
