//! `leases`, and the `hub` lease that keeps a second Hub off the database
//! (C44).

use super::tx::End;
use super::{PgStore, get, map_error, sql};
use crate::model::{Lease, Millis};
use crate::repo::{LeaseRepo, StoreError, StoreResult};
use openseat_types::id::EventId;
use sqlx::postgres::{PgConnection, PgRow};
use sqlx::{Connection, Row};
use std::time::Duration;

/// The statement that decides `acquire_lease` (kind R): it inserts a free
/// lease, renews the holder's own, takes over an expired one, and changes
/// nothing if another holder's lease is still valid. The fencing number
/// rises only when the lease passes to a holder, not on renewal.
pub(crate) const ACQUIRE_LEASE: &str = "INSERT INTO leases (id, created_at, updated_at,
        revision, name, holder, fencing, expires_at)
    VALUES ($1, $2, $2, 1, $3, $4, 1, $5)
    ON CONFLICT (name) DO UPDATE SET
        fencing = CASE WHEN leases.holder = EXCLUDED.holder AND leases.expires_at > $2
                  THEN leases.fencing ELSE leases.fencing + 1 END,
        holder = EXCLUDED.holder,
        expires_at = EXCLUDED.expires_at,
        updated_at = $2,
        revision = leases.revision + 1
    WHERE leases.holder = EXCLUDED.holder OR leases.expires_at <= $2
    RETURNING fencing";

/// The statement of `release_lease` (kind R). Released means expired now.
/// The row stays, so that the fencing number keeps rising across holders.
pub(crate) const RELEASE_LEASE: &str =
    "UPDATE leases SET expires_at = $1, updated_at = $1, revision = revision + 1
     WHERE name = $2 AND holder = $3 AND expires_at > $1";

/// As [`ACQUIRE_LEASE`], timed by the database's clock: `$1` the row's id,
/// `$2` the name, `$3` the holder, `$4` the time to live in ms. The
/// moment is the one of the statement, read by the server.
const HOLD_BY_SERVER_CLOCK: &str = "INSERT INTO leases (id, created_at, updated_at, revision,
        name, holder, fencing, expires_at)
    SELECT $1, t, t, 1, $2, $3, 1, t + $4
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    ON CONFLICT (name) DO UPDATE SET
        fencing = CASE WHEN leases.holder = EXCLUDED.holder
                            AND leases.expires_at > EXCLUDED.updated_at
                  THEN leases.fencing ELSE leases.fencing + 1 END,
        holder = EXCLUDED.holder,
        expires_at = EXCLUDED.expires_at,
        updated_at = EXCLUDED.updated_at,
        revision = leases.revision + 1
    WHERE leases.holder = EXCLUDED.holder OR leases.expires_at <= EXCLUDED.updated_at
    RETURNING fencing, expires_at";

/// Who holds a lease, and until when by the server's clock.
const HOLDER: &str = "SELECT holder, expires_at,
        (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS now
    FROM leases WHERE name = $1";

/// Releases a lease by the server's clock.
const RELEASE_BY_SERVER_CLOCK: &str = "UPDATE leases
    SET expires_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint,
        updated_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint,
        revision = revision + 1
    WHERE name = $1 AND holder = $2 AND fencing = $3";

/// The lease that one Hub at a time holds on a database.
pub const HUB_LEASE: &str = "hub";

impl LeaseRepo for PgStore {
    async fn acquire_lease(
        &self,
        name: &str,
        holder: &str,
        ttl: Millis,
        now: Millis,
    ) -> StoreResult<Option<Lease>> {
        let expires_at = now.saturating_add(ttl);
        with_retry!(self, "acquire_lease", |tx| {
            let fencing = tx
                .optional(
                    sql(ACQUIRE_LEASE)
                        // Any unique text serves as the row's id; a lease
                        // is found by name.
                        .bind(EventId::new().to_string())
                        .bind(now)
                        .bind(name)
                        .bind(holder)
                        .bind(expires_at),
                    |row| get::<i64, _>(row, "fencing"),
                )
                .await?;
            Ok(End::Commit(fencing.map(|fencing| Lease {
                name: name.to_owned(),
                holder: holder.to_owned(),
                fencing,
                expires_at,
            })))
        })
    }

    async fn release_lease(&self, name: &str, holder: &str, now: Millis) -> StoreResult<()> {
        with_retry!(self, "release_lease", |tx| {
            tx.execute(sql(RELEASE_LEASE).bind(now).bind(name).bind(holder))
                .await?;
            Ok(End::Commit(()))
        })
    }
}

/// The `hub` lease, held on a connection of its own, timed by the
/// database's clock (C44). Renew it well within its time to live; when a
/// renewal fails, the Hub stops starting work.
pub struct HubLease {
    conn: Option<PgConnection>,
    store: PgStore,
    holder: String,
    ttl: Millis,
    lease: Lease,
}

fn held_from(row: &PgRow) -> StoreResult<(i64, Millis)> {
    Ok((get(row, "fencing")?, get(row, "expires_at")?))
}

impl PgStore {
    /// Takes the `hub` lease for `holder` for `ttl` by the database's
    /// clock, on a connection of its own. [`StoreError::HeldElsewhere`]
    /// while another holder's lease is valid.
    pub async fn hold_hub(&self, holder: &str, ttl: Millis) -> StoreResult<HubLease> {
        let mut lease = HubLease {
            conn: None,
            store: self.clone(),
            holder: holder.to_owned(),
            ttl,
            lease: Lease {
                name: HUB_LEASE.to_owned(),
                holder: holder.to_owned(),
                fencing: 0,
                expires_at: 0,
            },
        };
        lease.take().await?;
        Ok(lease)
    }

    /// The lease's own connection, with the check every connection of
    /// the pools gets (C46): its `search_path` gives the schema alone.
    pub(crate) async fn lease_connection(&self) -> StoreResult<PgConnection> {
        let timeout = self.inner.connect_timeout;
        let late = || {
            StoreError::Unavailable(format!(
                "no connection to the database within {} s",
                timeout.as_secs()
            ))
        };
        let mut conn =
            tokio::time::timeout(timeout, PgConnection::connect_with(&self.inner.options))
                .await
                .map_err(|_| late())?
                .map_err(map_error)?;
        let checked = tokio::time::timeout(
            timeout,
            super::check_search_path(&mut conn, &self.inner.schema),
        )
        .await
        .map_err(|_| late())
        .and_then(|checked| checked);
        if let Err(e) = checked {
            let _ = conn.close().await;
            return Err(e);
        }
        Ok(conn)
    }
}

impl HubLease {
    /// The lease as last taken or renewed.
    pub fn lease(&self) -> &Lease {
        &self.lease
    }

    /// Renews the lease. [`StoreError::HeldElsewhere`] when another holder
    /// took it meanwhile, which a lease that was not renewed in time
    /// allows; the Hub must then stop.
    pub async fn renew(&mut self) -> StoreResult<&Lease> {
        let before = self.lease.fencing;
        self.take().await?;
        if self.lease.fencing != before {
            return Err(StoreError::HeldElsewhere(format!(
                "the `{HUB_LEASE}` lease passed to another holder before it was renewed"
            )));
        }
        Ok(&self.lease)
    }

    /// Gives the lease up, on a clean stop.
    pub async fn release(mut self) -> StoreResult<()> {
        let fencing = self.lease.fencing;
        let holder = self.holder.clone();
        let done = self
            .on_own_connection(|conn| {
                let holder = holder.clone();
                Box::pin(async move {
                    sql(RELEASE_BY_SERVER_CLOCK)
                        .bind(HUB_LEASE)
                        .bind(holder)
                        .bind(fencing)
                        .execute(conn)
                        .await
                        .map(|_| ())
                })
            })
            .await;
        if let Some(conn) = self.conn.take() {
            let _ = conn.close().await;
        }
        done
    }

    /// Takes or renews the lease.
    async fn take(&mut self) -> StoreResult<()> {
        let holder = self.holder.clone();
        let ttl = self.ttl;
        let held = self
            .on_own_connection(|conn| {
                let holder = holder.clone();
                Box::pin(async move {
                    let row = sql(HOLD_BY_SERVER_CLOCK)
                        .bind(EventId::new().to_string())
                        .bind(HUB_LEASE)
                        .bind(holder)
                        .bind(ttl)
                        .fetch_optional(&mut *conn)
                        .await?;
                    match row {
                        Some(row) => Ok(Some(row)),
                        None => {
                            let other = sql(HOLDER).bind(HUB_LEASE).fetch_optional(conn).await?;
                            Err(sqlx::Error::Configuration(Box::new(HeldBy(other.map(
                                |row| {
                                    let holder: String = row.get("holder");
                                    let until: i64 = row.get("expires_at");
                                    let now: i64 = row.get("now");
                                    (holder, until.saturating_sub(now))
                                },
                            )))))
                        }
                    }
                })
            })
            .await;
        match held {
            Ok(Some(row)) => {
                let (fencing, expires_at) = held_from(&row)?;
                self.lease.fencing = fencing;
                self.lease.expires_at = expires_at;
                Ok(())
            }
            Ok(None) => Err(StoreError::Unavailable(
                "the lease was neither taken nor found".to_owned(),
            )),
            Err(e) => Err(e),
        }
    }

    /// Runs `work` on the lease's own connection, under the store's
    /// client-side timeout, connecting again once when the connection is
    /// gone.
    async fn on_own_connection<T, F>(&mut self, work: F) -> StoreResult<T>
    where
        F: Fn(
            &mut PgConnection,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, sqlx::Error>> + Send + '_>,
        >,
    {
        let limit: Duration = self.store.client_timeout();
        for attempt in 0..2 {
            if self.conn.is_none() {
                self.conn = Some(self.store.lease_connection().await?);
            }
            let conn = self.conn.as_mut().expect("the connection was just made");
            match tokio::time::timeout(limit, work(conn)).await {
                Ok(Ok(value)) => return Ok(value),
                Ok(Err(sqlx::Error::Configuration(why))) => {
                    return Err(match why.downcast::<HeldBy>() {
                        Ok(held) => held.into_error(),
                        Err(why) => map_error(sqlx::Error::Configuration(why)),
                    });
                }
                Ok(Err(e)) => {
                    let lost = matches!(super::classify(&e), super::Failure::Connection(_));
                    self.conn = None;
                    if !lost || attempt == 1 {
                        return Err(map_error(e));
                    }
                }
                Err(_) => {
                    self.conn = None;
                    return Err(StoreError::Unavailable(format!(
                        "the database did not answer within {} s",
                        limit.as_secs()
                    )));
                }
            }
        }
        Err(StoreError::Unavailable(
            "the lease's connection failed twice".to_owned(),
        ))
    }
}

/// Another holder has the lease: its name and how long it still holds it.
#[derive(Debug)]
struct HeldBy(Option<(String, Millis)>);

impl std::fmt::Display for HeldBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the lease is held")
    }
}

impl std::error::Error for HeldBy {}

impl HeldBy {
    fn into_error(self) -> StoreError {
        StoreError::HeldElsewhere(match self.0 {
            Some((holder, left)) => format!(
                "the `{HUB_LEASE}` lease is held by `{holder}` for {} s more: another Hub uses \
                 this database",
                (left.max(0) + 999) / 1000
            ),
            None => format!("the `{HUB_LEASE}` lease is held by another Hub"),
        })
    }
}
