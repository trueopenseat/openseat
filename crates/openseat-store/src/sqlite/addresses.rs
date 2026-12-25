//! `addresses`.

use super::{SqliteStore, execute, fetch_list, fetch_opt, get, map_error, parsed, word};
use crate::model::{Address, AddressAdded, Millis};
use crate::repo::{AddressRepo, StoreError, StoreResult};
use openseat_types::api::addresses::AddressKind;
use openseat_types::id::{AddressId, SpaceId};
use sqlx::sqlite::SqliteRow;

fn address_from(row: &SqliteRow) -> StoreResult<Address> {
    let primary: i64 = get(row, "is_primary")?;
    Ok(Address {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        space_id: parsed(row, "space_id")?,
        kind: word(row, "kind", |text| text.parse().ok())?,
        value: get(row, "value")?,
        is_primary: primary != 0,
    })
}

impl SqliteStore {
    /// The kind of the address with this value in the database at `path`,
    /// for `openseat-hub check`, which reads a database the Hub may be
    /// using. `None` for a value no space has, for a database that does
    /// not exist and for one an older release left.
    pub async fn read_address_kind(
        path: &std::path::Path,
        value: &str,
    ) -> StoreResult<Option<AddressKind>> {
        if !path.is_file() {
            return Ok(None);
        }
        let options = super::options_for_check(path).map_err(StoreError::Unavailable)?;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(map_error)?;
        let read = async {
            let has_table: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'addresses'",
            )
            .fetch_one(&pool)
            .await
            .map_err(map_error)?;
            if has_table == 0 {
                return Ok(None);
            }
            let found = fetch_opt(
                sqlx::query("SELECT * FROM addresses WHERE value = ?").bind(value),
                &pool,
                address_from,
            )
            .await?;
            Ok(found.map(|address| address.kind))
        }
        .await;
        super::close_pool(&pool).await;
        read
    }
}

impl AddressRepo for SqliteStore {
    async fn addresses_of_space(&self, space: SpaceId) -> StoreResult<Vec<Address>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM addresses WHERE space_id = ?
                 ORDER BY kind = 'generated' DESC, value",
            )
            .bind(space.to_string()),
            &self.readers,
            address_from,
        )
        .await
    }

    async fn address(&self, id: AddressId) -> StoreResult<Option<Address>> {
        fetch_opt(
            sqlx::query("SELECT * FROM addresses WHERE id = ?").bind(id.to_string()),
            &self.readers,
            address_from,
        )
        .await
    }

    async fn address_by_value(&self, value: &str) -> StoreResult<Option<Address>> {
        fetch_opt(
            sqlx::query("SELECT * FROM addresses WHERE value = ?").bind(value),
            &self.readers,
            address_from,
        )
        .await
    }

    async fn insert_address(&self, alias: &Address, limit: u32) -> StoreResult<AddressAdded> {
        if alias.kind == AddressKind::Generated || alias.is_primary {
            return Err(StoreError::Conflict);
        }
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &alias.space_id.to_string()).await?;
        let stored = fetch_opt(
            sqlx::query("SELECT * FROM addresses WHERE id = ?").bind(alias.id.to_string()),
            &mut *tx,
            address_from,
        )
        .await?;
        if let Some(stored) = stored {
            // The insert is repeated. The stored row may have changed
            // since, so only what an insert sets is compared.
            let same = stored.space_id == alias.space_id
                && stored.kind == alias.kind
                && stored.value == alias.value
                && stored.created_at == alias.created_at;
            return if same {
                Ok(AddressAdded::Added)
            } else {
                Err(StoreError::Conflict)
            };
        }
        let space: Option<i64> = sqlx::query_scalar("SELECT 1 FROM spaces WHERE id = ?")
            .bind(alias.space_id.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        if space.is_none() {
            return Err(StoreError::NotFound);
        }
        // A custom domain is no label under the Hub's own domain.
        if alias.kind == AddressKind::Alias {
            super::galaxies::refuse_reserved(&mut tx, &alias.value).await?;
        }
        // Aliases and domains are counted apart, each against its limit.
        let aliases: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM addresses WHERE space_id = ? AND kind = ?")
                .bind(alias.space_id.to_string())
                .bind(alias.kind.as_str())
                .fetch_one(&mut *tx)
                .await
                .map_err(map_error)?;
        if aliases >= i64::from(limit) {
            return Ok(AddressAdded::LimitReached);
        }
        execute(
            sqlx::query(
                "INSERT INTO addresses (id, created_at, updated_at, revision, space_id, kind,
                    value, is_primary)
                 VALUES (?, ?, ?, ?, ?, ?, ?, 0)",
            )
            .bind(alias.id.to_string())
            .bind(alias.created_at)
            .bind(alias.updated_at)
            .bind(alias.revision)
            .bind(alias.space_id.to_string())
            .bind(alias.kind.as_str())
            .bind(alias.value.as_str()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(AddressAdded::Added)
    }

    async fn delete_address(
        &self,
        space: SpaceId,
        value: &str,
        now: Millis,
    ) -> StoreResult<Option<Address>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space.to_string()).await?;
        let Some(alias) = fetch_opt(
            sqlx::query(
                "SELECT * FROM addresses WHERE space_id = ? AND value = ?
                 AND kind IN ('alias', 'domain')",
            )
            .bind(space.to_string())
            .bind(value),
            &mut *tx,
            address_from,
        )
        .await?
        else {
            return Ok(None);
        };
        let id = alias.id.to_string();
        for sql in [
            "DELETE FROM auth_codes WHERE address_id = ?",
            "DELETE FROM content_sessions WHERE address_id = ?",
            "DELETE FROM addresses WHERE id = ?",
        ] {
            execute(sqlx::query(sql).bind(&id), &mut *tx).await?;
        }
        if alias.is_primary {
            execute(
                sqlx::query(
                    "UPDATE addresses SET is_primary = 1, updated_at = ?, revision = revision + 1
                     WHERE space_id = ? AND kind = 'generated'",
                )
                .bind(now)
                .bind(space.to_string()),
                &mut *tx,
            )
            .await?;
            // The space's primary address is part of what a spec is built
            // from, and it changed (stage 5, piece 5.2c2).
            super::placement::raise_in(&mut tx, &space.to_string()).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(Some(alias))
    }

    async fn set_primary_address(
        &self,
        space: SpaceId,
        value: &str,
        now: Millis,
    ) -> StoreResult<Option<Address>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space.to_string()).await?;
        let Some(address) = fetch_opt(
            sqlx::query("SELECT * FROM addresses WHERE space_id = ? AND value = ?")
                .bind(space.to_string())
                .bind(value),
            &mut *tx,
            address_from,
        )
        .await?
        else {
            return Ok(None);
        };
        if address.is_primary {
            return Ok(Some(address));
        }
        // The old one first: one address of a space is primary at a time.
        for (sql, of) in [
            (
                "UPDATE addresses SET is_primary = 0, updated_at = ?, revision = revision + 1
                 WHERE space_id = ? AND is_primary = 1",
                space.to_string(),
            ),
            (
                "UPDATE addresses SET is_primary = 1, updated_at = ?, revision = revision + 1
                 WHERE id = ?",
                address.id.to_string(),
            ),
        ] {
            execute(sqlx::query(sql).bind(now).bind(of), &mut *tx).await?;
        }
        // The space's primary address is part of what a spec is built
        // from, and it changed (stage 5, piece 5.2c2).
        super::placement::raise_in(&mut tx, &space.to_string()).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Some(Address {
            is_primary: true,
            updated_at: now,
            revision: address.revision + 1,
            ..address
        }))
    }
}
