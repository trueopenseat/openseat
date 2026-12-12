//! `leases`.

use super::{SqliteStore, get, map_error};
use crate::model::{Lease, LeaseHeld, Leased, Millis, NodeId};
use crate::repo::{LeaseRepo, StoreResult};
use openseat_types::id::EventId;
use std::time::Duration;

impl LeaseRepo for SqliteStore {
    async fn acquire_lease(
        &self,
        name: &str,
        holder: &str,
        ttl: Millis,
        now: Millis,
    ) -> StoreResult<Option<Lease>> {
        let expires_at = now.saturating_add(ttl);
        // One statement decides: it inserts a free lease, renews the
        // holder's own, takes over an expired one, and changes nothing if
        // another holder's lease is still valid. The fencing number rises
        // only when the lease passes to a holder, not on renewal.
        let row = sqlx::query(
            "INSERT INTO leases (id, created_at, updated_at, revision, name, holder, fencing,
                expires_at)
             VALUES (?1, ?2, ?2, 1, ?3, ?4, 1, ?5)
             ON CONFLICT (name) DO UPDATE SET
                fencing = CASE WHEN leases.holder = excluded.holder
                               AND leases.expires_at > ?2
                          THEN leases.fencing ELSE leases.fencing + 1 END,
                holder = excluded.holder,
                expires_at = excluded.expires_at,
                updated_at = ?2,
                revision = leases.revision + 1
             WHERE leases.holder = excluded.holder OR leases.expires_at <= ?2
             RETURNING fencing",
        )
        // Any unique text serves as the row's id; a lease is found by name.
        .bind(EventId::new().to_string())
        .bind(now)
        .bind(name)
        .bind(holder)
        .bind(expires_at)
        .fetch_optional(&self.writer)
        .await
        .map_err(map_error)?;
        row.map(|r| {
            Ok(Lease {
                name: name.to_owned(),
                holder: holder.to_owned(),
                fencing: get(&r, "fencing")?,
                expires_at,
            })
        })
        .transpose()
    }

    async fn release_lease(&self, name: &str, holder: &str, now: Millis) -> StoreResult<()> {
        // Released means expired now. The row stays, so that the fencing
        // number keeps rising across holders.
        sqlx::query(
            "UPDATE leases SET expires_at = ?1, updated_at = ?1, revision = revision + 1
             WHERE name = ?2 AND holder = ?3 AND expires_at > ?1",
        )
        .bind(now)
        .bind(name)
        .bind(holder)
        .execute(&self.writer)
        .await
        .map_err(map_error)?;
        Ok(())
    }

    // The statements of the members' leases are in `members.rs`.
    async fn hold_lease(&self, name: &str, node: &NodeId, ttl: Duration) -> StoreResult<Leased> {
        self.hold_member_lease(name, node, ttl).await
    }

    async fn drop_lease(&self, held: &LeaseHeld) -> StoreResult<()> {
        self.drop_member_lease(held).await
    }

    async fn renew_lease(
        &self,
        name: &str,
        node: &NodeId,
        ttl: Duration,
    ) -> StoreResult<Option<LeaseHeld>> {
        self.renew_member_lease(name, node, ttl).await
    }

    async fn drop_lease_of(&self, name: &str, node: &NodeId) -> StoreResult<bool> {
        self.drop_member_lease_of(name, node).await
    }
}
