//! `addresses`.

use super::spaces::{LOCK_SPACE, space_exists};
use super::tx::End;
use super::{PgStore, get, parsed, sql, word};
use crate::model::{Address, AddressAdded, Millis};
use crate::repo::{AddressRepo, StoreError, StoreResult};
use openseat_types::api::addresses::AddressKind;
use openseat_types::id::{AddressId, SpaceId};
use sqlx::postgres::PgRow;

/// The address deleted (kind P): a content session or an authorisation
/// code that would refer to it waits, and then finds it gone.
pub(crate) const LOCK_ADDRESS_TO_DELETE: &str = "SELECT 1 FROM addresses WHERE id = $1 FOR UPDATE";

const ADDRESS: &str = "SELECT * FROM addresses WHERE id = $1";

fn address_from(row: &PgRow) -> StoreResult<Address> {
    Ok(Address {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        space_id: parsed(row, "space_id")?,
        kind: word(row, "kind", |text| text.parse().ok())?,
        value: get(row, "value")?,
        is_primary: get(row, "is_primary")?,
    })
}

impl AddressRepo for PgStore {
    async fn addresses_of_space(&self, space: SpaceId) -> StoreResult<Vec<Address>> {
        self.fetch_list(
            sql("SELECT * FROM addresses WHERE space_id = $1
                 ORDER BY kind = 'generated' DESC, value")
            .bind(space.to_string()),
            address_from,
        )
        .await
    }

    async fn address(&self, id: AddressId) -> StoreResult<Option<Address>> {
        self.fetch_opt(sql(ADDRESS).bind(id.to_string()), address_from)
            .await
    }

    async fn address_by_value(&self, value: &str) -> StoreResult<Option<Address>> {
        self.fetch_opt(
            sql("SELECT * FROM addresses WHERE value = $1").bind(value),
            address_from,
        )
        .await
    }

    async fn insert_address(&self, alias: &Address, limit: u32) -> StoreResult<AddressAdded> {
        if alias.kind == AddressKind::Generated || alias.is_primary {
            return Err(StoreError::Conflict);
        }
        let space = alias.space_id.to_string();
        with_retry!(self, "insert_address", |tx| {
            // The count against the limit is a decision over the space's
            // addresses.
            tx.guard_personal(sql(LOCK_SPACE).bind(&space)).await?;
            let stored = tx
                .optional(sql(ADDRESS).bind(alias.id.to_string()), address_from)
                .await?;
            if let Some(stored) = stored {
                // The insert is repeated. The stored row may have changed
                // since, so only what an insert sets is compared.
                let same = stored.space_id == alias.space_id
                    && stored.kind == alias.kind
                    && stored.value == alias.value
                    && stored.created_at == alias.created_at;
                return if same {
                    Ok(End::Rollback(AddressAdded::Added))
                } else {
                    Err(StoreError::Conflict.into())
                };
            }
            if !space_exists(tx, &space).await? {
                return Err(StoreError::NotFound.into());
            }
            // A custom domain is no label under the Hub's own domain.
            if alias.kind == AddressKind::Alias {
                super::galaxies::refuse_reserved(tx, &alias.value).await?;
            }
            // Aliases and domains are counted apart, each against its limit.
            let count = tx
                .one(
                    sql("SELECT COUNT(*) AS count FROM addresses
                         WHERE space_id = $1 AND kind = $2")
                    .bind(&space)
                    .bind(alias.kind.as_str()),
                    |r| get::<i64, _>(r, "count"),
                )
                .await?;
            if count >= i64::from(limit) {
                return Ok(End::Rollback(AddressAdded::LimitReached));
            }
            tx.execute(
                sql(
                    "INSERT INTO addresses (id, created_at, updated_at, revision, space_id, kind,
                        value, is_primary)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, false)",
                )
                .bind(alias.id.to_string())
                .bind(alias.created_at)
                .bind(alias.updated_at)
                .bind(alias.revision)
                .bind(&space)
                .bind(alias.kind.as_str())
                .bind(alias.value.as_str()),
            )
            .await?;
            Ok(End::Commit(AddressAdded::Added))
        })
    }

    async fn delete_address(
        &self,
        space: SpaceId,
        value: &str,
        now: Millis,
    ) -> StoreResult<Option<Address>> {
        let space = space.to_string();
        with_retry!(self, "delete_address", |tx| {
            // Which address is primary is a decision over the space's.
            tx.guard_personal(sql(LOCK_SPACE).bind(&space)).await?;
            let Some(alias) = tx
                .optional(
                    sql("SELECT * FROM addresses WHERE space_id = $1 AND value = $2
                         AND kind IN ('alias', 'domain')")
                    .bind(&space)
                    .bind(value),
                    address_from,
                )
                .await?
            else {
                return Ok(End::Rollback(None));
            };
            let id = alias.id.to_string();
            tx.guard_row(sql(LOCK_ADDRESS_TO_DELETE).bind(&id)).await?;
            for text in [
                "DELETE FROM auth_codes WHERE address_id = $1",
                "DELETE FROM content_sessions WHERE address_id = $1",
                "DELETE FROM addresses WHERE id = $1",
            ] {
                tx.execute(sql(text).bind(&id)).await?;
            }
            if alias.is_primary {
                tx.execute(
                    sql("UPDATE addresses SET is_primary = true, updated_at = $1,
                            revision = revision + 1
                         WHERE space_id = $2 AND kind = 'generated'")
                    .bind(now)
                    .bind(&space),
                )
                .await?;
                // The space's primary address is part of what a spec is
                // built from, and it changed (stage 5, piece 5.2c2).
                super::placement::raise_in(tx, &space).await?;
            }
            Ok(End::Commit(Some(alias)))
        })
    }

    async fn set_primary_address(
        &self,
        space: SpaceId,
        value: &str,
        now: Millis,
    ) -> StoreResult<Option<Address>> {
        let space = space.to_string();
        with_retry!(self, "set_primary_address", |tx| {
            tx.guard_personal(sql(LOCK_SPACE).bind(&space)).await?;
            let Some(address) = tx
                .optional(
                    sql("SELECT * FROM addresses WHERE space_id = $1 AND value = $2")
                        .bind(&space)
                        .bind(value),
                    address_from,
                )
                .await?
            else {
                return Ok(End::Rollback(None));
            };
            if address.is_primary {
                return Ok(End::Rollback(Some(address)));
            }
            // The old one first: one address of a space is primary at a
            // time.
            tx.execute(
                sql("UPDATE addresses SET is_primary = false, updated_at = $1,
                        revision = revision + 1
                     WHERE space_id = $2 AND is_primary = true")
                .bind(now)
                .bind(&space),
            )
            .await?;
            tx.execute(
                sql("UPDATE addresses SET is_primary = true, updated_at = $1,
                        revision = revision + 1
                     WHERE id = $2")
                .bind(now)
                .bind(address.id.to_string()),
            )
            .await?;
            // The space's primary address is part of what a spec is built
            // from, and it changed (stage 5, piece 5.2c2).
            super::placement::raise_in(tx, &space).await?;
            Ok(End::Commit(Some(Address {
                is_primary: true,
                updated_at: now,
                revision: address.revision + 1,
                ..address
            })))
        })
    }
}
