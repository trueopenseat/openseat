//! `leases`, and the `hub` lease that keeps a second Hub off the database
//! (C44, C56).

use super::tx::End;
use super::{PgStore, get, map_error, sql};
use crate::hold::{LeaseTiming, lease_clock};
use crate::model::{Lease, Millis};
use crate::repo::{LeaseRepo, StoreError, StoreResult};
use openseat_types::id::EventId;
use sqlx::postgres::{PgConnection, PgRow};
use sqlx::{Connection, Row};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// Takes the `hub` lease when it is free or has run out, timed by the
/// database's clock: `$1` the row's id, `$2` the name, `$3` the holder,
/// `$4` the time to live in ms. The fencing number rises with every take.
/// The holder before is answered, so that its sessions can be ended
/// (C56). A lease is never taken over from a holder whose lease is still
/// valid, its own included: each process has an identity of its own.
const TAKE: &str = "WITH previous AS (SELECT holder FROM leases WHERE name = $2)
    INSERT INTO leases (id, created_at, updated_at, revision,
        name, holder, fencing, expires_at)
    SELECT $1, t, t, 1, $2, $3, 1, t + $4
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    ON CONFLICT (name) DO UPDATE SET
        fencing = leases.fencing + 1,
        holder = EXCLUDED.holder,
        expires_at = EXCLUDED.expires_at,
        updated_at = EXCLUDED.updated_at,
        revision = leases.revision + 1
    WHERE leases.expires_at <= EXCLUDED.updated_at
    RETURNING fencing, expires_at, (SELECT holder FROM previous) AS previous";

/// Renews the holder's own lease, matched by its holder, which carries the
/// process's identity, and by its fencing number (C56): `$1` the name,
/// `$2` the holder, `$3` the fencing number, `$4` the time to live in ms.
/// Also a lease that ran out is renewed while no one else took it.
const RENEW: &str = "UPDATE leases SET expires_at = now.t + $4, updated_at = now.t,
        revision = leases.revision + 1
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    WHERE name = $1 AND holder = $2 AND fencing = $3
    RETURNING fencing, expires_at";

/// Ends the sessions of the holder before (C56), named by their
/// `application_name` (`$1`), where the role may: a member of the role of
/// a session may end it, and no one but a superuser ends a superuser's.
/// Answers how many were ended and how many were kept.
const END_SESSIONS: &str = "SELECT count(*) FILTER (WHERE ended) AS ended,
        count(*) FILTER (WHERE NOT ended) AS kept
    FROM (SELECT CASE
            WHEN (pg_has_role(a.usesysid, 'MEMBER')
                  OR pg_has_role('pg_signal_backend'::name, 'MEMBER'))
             AND (NOT r.rolsuper
                  OR (SELECT rolsuper FROM pg_roles WHERE rolname = current_user))
            THEN pg_terminate_backend(a.pid, 5000)
            ELSE false END AS ended
        FROM pg_stat_activity a JOIN pg_roles r ON r.oid = a.usesysid
        WHERE a.application_name = $1
          AND a.pid <> pg_backend_pid()
          AND a.datname = current_database()) AS sessions";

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

/// What keeps a store's writes from being sent without the `hub` lease
/// (C56). Until a lease is taken it lets everything through; then it lets
/// writes through until the local deadline, which a renewal moves on, and
/// none once the lease was released or found in another holder's hands.
/// Shared by every clone of the store.
#[derive(Default)]
pub(crate) struct Fence {
    held: AtomicBool,
    /// On the lease's clock, in ms; 0 once the lease is gone.
    deadline: AtomicU64,
}

fn millis(at: Duration) -> u64 {
    u64::try_from(at.as_millis()).unwrap_or(u64::MAX)
}

impl Fence {
    /// `Unavailable` once no write may be sent.
    pub(crate) fn check(&self) -> StoreResult<()> {
        if !self.held.load(Ordering::SeqCst) {
            return Ok(());
        }
        let deadline = self.deadline.load(Ordering::SeqCst);
        if millis(lease_clock()) < deadline {
            return Ok(());
        }
        Err(StoreError::Unavailable(if deadline == 0 {
            format!("this process no longer holds the `{HUB_LEASE}` lease: no write is sent")
        } else {
            format!("the `{HUB_LEASE}` lease was not renewed in time: no write is sent until it is")
        }))
    }

    fn open_until(&self, deadline: Duration) {
        self.deadline
            .store(millis(deadline).max(1), Ordering::SeqCst);
        self.held.store(true, Ordering::SeqCst);
    }

    fn shut(&self) {
        self.held.store(true, Ordering::SeqCst);
        self.deadline.store(0, Ordering::SeqCst);
    }
}

/// The `hub` lease, held on a connection of its own, timed by the
/// database's clock (C44, C56). Renew it well within its time to live.
/// While it is held, the store sends writes only until the local
/// deadline: [`LeaseTiming::writes_for`] after the last renewal that
/// succeeded was sent.
pub struct HubLease {
    conn: Option<PgConnection>,
    store: PgStore,
    holder: String,
    timing: LeaseTiming,
    lease: Lease,
    /// When the last take or renewal that succeeded was sent, on the
    /// lease's clock.
    renewed_at: Duration,
}

fn held_from(row: &PgRow) -> StoreResult<(i64, Millis)> {
    Ok((get(row, "fencing")?, get(row, "expires_at")?))
}

fn ttl_ms(timing: &LeaseTiming) -> Millis {
    i64::try_from(timing.ttl.as_millis()).unwrap_or(i64::MAX)
}

/// The identity a holder's text carries, in brackets at its end.
fn identity_of(holder: &str) -> Option<&str> {
    holder
        .strip_suffix(']')
        .and_then(|rest| rest.rsplit_once(" ["))
        .map(|(_, identity)| identity)
        .filter(|identity| !identity.is_empty())
}

impl PgStore {
    /// Takes the `hub` lease for `holder` by the database's clock, on a
    /// connection of its own, once it is free or has run out.
    /// [`StoreError::HeldElsewhere`] while another holder's lease is
    /// valid. The lease names `holder` and this store's identity (C56).
    /// From now on the store sends writes only while the lease is renewed.
    pub async fn hold_hub(&self, holder: &str, timing: LeaseTiming) -> StoreResult<HubLease> {
        let holder = format!("{holder} [{}]", self.inner.identity);
        let mut lease = HubLease {
            conn: None,
            store: self.clone(),
            holder: holder.clone(),
            timing,
            lease: Lease {
                name: HUB_LEASE.to_owned(),
                holder,
                fencing: 0,
                expires_at: 0,
            },
            renewed_at: Duration::ZERO,
        };
        lease.take().await?;
        Ok(lease)
    }

    /// This store's identity (C56).
    pub fn identity(&self) -> &str {
        &self.inner.identity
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

    /// Asks the fence whether a write may be sent (C56).
    pub(crate) fn fence(&self) -> StoreResult<()> {
        self.inner.fence.check()
    }
}

impl HubLease {
    /// The lease as last taken or renewed.
    pub fn lease(&self) -> &Lease {
        &self.lease
    }

    /// When the last take or renewal that succeeded was sent, on
    /// [`lease_clock`].
    pub fn renewed_at(&self) -> Duration {
        self.renewed_at
    }

    /// Whether the lease has a connection now: a renewal that its time
    /// limit cut off leaves none (C56).
    pub fn has_connection(&self) -> bool {
        self.conn.is_some()
    }

    /// Renews the lease, also after it ran out while no one else took it.
    /// [`StoreError::HeldElsewhere`] when another holder has it now; the
    /// store then sends no write any more, and the Hub must leave.
    pub async fn renew(&mut self) -> StoreResult<&Lease> {
        let sent = lease_clock();
        let holder = self.holder.clone();
        let fencing = self.lease.fencing;
        let ttl = ttl_ms(&self.timing);
        let renewed = self
            .on_own_connection(self.timing.answer_within, |conn| {
                let holder = holder.clone();
                Box::pin(async move {
                    let row = sql(RENEW)
                        .bind(HUB_LEASE)
                        .bind(&holder)
                        .bind(fencing)
                        .bind(ttl)
                        .fetch_optional(&mut *conn)
                        .await?;
                    match row {
                        Some(row) => Ok(row),
                        None => Err(held_by(conn).await),
                    }
                })
            })
            .await;
        match renewed {
            Ok(row) => {
                let (fencing, expires_at) = held_from(&row)?;
                self.lease.fencing = fencing;
                self.lease.expires_at = expires_at;
                self.opened(sent);
                Ok(&self.lease)
            }
            Err(e @ StoreError::HeldElsewhere(_)) => {
                self.store.inner.fence.shut();
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Gives the lease up, on a clean stop. The store sends no write from
    /// now on.
    pub async fn release(mut self) -> StoreResult<()> {
        self.store.inner.fence.shut();
        let fencing = self.lease.fencing;
        let holder = self.holder.clone();
        let limit = self.store.client_timeout();
        let done = self
            .on_own_connection(limit, |conn| {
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

    fn opened(&mut self, sent: Duration) {
        self.renewed_at = sent;
        self.store
            .inner
            .fence
            .open_until(sent.saturating_add(self.timing.writes_for));
    }

    /// Takes the lease, and ends the sessions of the holder before.
    async fn take(&mut self) -> StoreResult<()> {
        let sent = lease_clock();
        let holder = self.holder.clone();
        let ttl = ttl_ms(&self.timing);
        let limit = self.store.client_timeout();
        let row = self
            .on_own_connection(limit, |conn| {
                let holder = holder.clone();
                Box::pin(async move {
                    let row = sql(TAKE)
                        .bind(EventId::new().to_string())
                        .bind(HUB_LEASE)
                        .bind(holder)
                        .bind(ttl)
                        .fetch_optional(&mut *conn)
                        .await?;
                    match row {
                        Some(row) => Ok(row),
                        None => Err(held_by(conn).await),
                    }
                })
            })
            .await?;
        let (fencing, expires_at) = held_from(&row)?;
        self.lease.fencing = fencing;
        self.lease.expires_at = expires_at;
        self.opened(sent);
        let previous: Option<String> = get(&row, "previous")?;
        if let Some(before) = previous.as_deref().and_then(identity_of)
            && before != &*self.store.inner.identity
        {
            self.end_sessions_of(before.to_owned(), limit).await;
        }
        Ok(())
    }

    /// Ends the server sessions of the holder before (C56), so that none
    /// of its statements commits after the take-over. What the role may
    /// not end is logged.
    async fn end_sessions_of(&mut self, identity: String, limit: Duration) {
        let name = super::application_name(&identity);
        let ended = self
            .on_own_connection(limit, |conn| {
                let name = name.clone();
                Box::pin(async move {
                    let row = sql(END_SESSIONS).bind(name).fetch_one(conn).await?;
                    let ended: i64 = row.try_get("ended")?;
                    let kept: i64 = row.try_get("kept")?;
                    Ok((ended, kept))
                })
            })
            .await;
        match ended {
            Ok((ended, 0)) => {
                if ended > 0 {
                    tracing::info!(
                        ended,
                        "the sessions of the Hub that held the database before were ended"
                    );
                }
            }
            Ok((_, kept)) => tracing::warn!(
                kept,
                "sessions of the Hub that held the database before could not be ended: the \
                 role may end only sessions of roles it is a member of"
            ),
            Err(e) => tracing::warn!(
                "the sessions of the Hub that held the database before were not ended: {e}"
            ),
        }
    }

    /// Runs `work` on the lease's own connection, within `limit`,
    /// connecting again once when the connection is gone. A call that
    /// `limit` cuts off drops the connection (C56).
    async fn on_own_connection<T, F>(&mut self, limit: Duration, work: F) -> StoreResult<T>
    where
        F: Fn(
            &mut PgConnection,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, sqlx::Error>> + Send + '_>,
        >,
    {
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
                        "the database did not answer within {} ms",
                        limit.as_millis()
                    )));
                }
            }
        }
        Err(StoreError::Unavailable(
            "the lease's connection failed twice".to_owned(),
        ))
    }
}

/// Who holds the lease, as the error that says so.
async fn held_by(conn: &mut PgConnection) -> sqlx::Error {
    match sql(HOLDER).bind(HUB_LEASE).fetch_optional(conn).await {
        Ok(other) => sqlx::Error::Configuration(Box::new(HeldBy(other.map(|row| {
            let holder: String = row.get("holder");
            let until: i64 = row.get("expires_at");
            let now: i64 = row.get("now");
            (holder, until.saturating_sub(now))
        })))),
        Err(e) => e,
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
