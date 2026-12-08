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
/// `$4` the time to live in ms. The fencing number rises with every take
/// from another holder. The holder before is answered, so that its
/// sessions can be ended (C56). A lease is never taken over from another
/// holder whose lease is still valid; each process has an identity of its
/// own, which the holder carries. A take sent again after its answer was
/// lost finds its own lease, valid, and keeps it with its fencing number
/// (C57(2)).
const TAKE: &str = "WITH previous AS (SELECT holder FROM leases WHERE name = $2)
    INSERT INTO leases (id, created_at, updated_at, revision,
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
    WHERE leases.expires_at <= EXCLUDED.updated_at OR leases.holder = EXCLUDED.holder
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
/// Answers each session: its process id, its state, its role, whether the
/// role may end it, and whether it ended within 5 s.
const END_SESSIONS: &str = "SELECT pid, state, role, allowed,
        CASE WHEN allowed THEN pg_terminate_backend(pid, 5000) ELSE false END AS ended
    FROM (SELECT a.pid, coalesce(a.state, '') AS state, r.rolname::text AS role,
            (pg_has_role(a.usesysid, 'MEMBER')
             OR pg_has_role('pg_signal_backend'::name, 'MEMBER'))
            AND (NOT r.rolsuper
                 OR coalesce((SELECT rolsuper FROM pg_roles WHERE rolname = current_user),
                             false)) AS allowed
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

/// The row that says a database was left (C61(2)): a lease of its own
/// name that never runs out, written by the copy back to SQLite before it
/// puts its SQLite database in place (C62(1)). No one takes it: the Hub and
/// every command refuse a database that has it, and a copy into the schema
/// refuses a lease row other than `hub` (only the schema's removal takes
/// it away).
pub const LEFT_MARK: &str = "database-left";

/// Writes the mark, once (kind R): `$1` the row's id, `$2` the name, `$3`
/// what it says. An existing mark is kept.
pub(crate) const MARK_LEFT: &str = "INSERT INTO leases (id, created_at, updated_at, revision,
        name, holder, fencing, expires_at)
    SELECT $1, t, t, 1, $2, $3, 0, 9223372036854775807
    FROM (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS t) AS now
    ON CONFLICT (name) DO NOTHING";

/// What comes before the copy's id in the mark's text.
const MARK_COPY: &str = " [copy ";
/// What stands between the copy's id and the digest, and before the
/// digest in a mark of the build that named a copy by its digest alone.
const MARK_SHA256: &str = "sqlite_sha256 ";

/// What a database's mark says (C61(2), C63(1), C64(1)): the words a
/// refusal prints, and the copy that wrote it, named by a random id of
/// that copy and by the SHA-256 of the SQLite file it made, the same two
/// as in its pending marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftMark {
    /// Which installation went where and when, for the operator.
    pub said: String,
    /// The id of the copy, 32 hex digits. `None` for a mark of a build
    /// that wrote no id: it is no copy's mark.
    pub copy: Option<String>,
    /// The digest of the copy's file, in hex. `None` for a mark of a build
    /// that named no copy.
    pub sha256: Option<String>,
}

impl LeftMark {
    /// The mark's text as it is stored.
    fn stored(said: &str, copy: &str, sha256: &str) -> String {
        format!("{said}{MARK_COPY}{copy} {MARK_SHA256}{sha256}]")
    }

    /// Reads a stored text: the id and the digest at its end, or the
    /// digest alone as the build before the id wrote it, or neither as the
    /// first marks were.
    fn read(stored: &str) -> LeftMark {
        let inner = stored.strip_suffix(']');
        let both = inner
            .and_then(|text| text.rsplit_once(MARK_COPY))
            .and_then(|(said, named)| {
                let (copy, sha256) = named.split_once(' ')?;
                let sha256 = sha256.strip_prefix(MARK_SHA256)?;
                (is_hex(copy, 32) && is_hex(sha256, 64)).then_some((said, copy, sha256))
            });
        if let Some((said, copy, sha256)) = both {
            return LeftMark {
                said: said.to_owned(),
                copy: Some(copy.to_owned()),
                sha256: Some(sha256.to_owned()),
            };
        }
        let digest_only = inner
            .and_then(|text| text.rsplit_once(" ["))
            .and_then(|(said, named)| Some((said, named.strip_prefix(MARK_SHA256)?)))
            .filter(|(_, sha256)| is_hex(sha256, 64));
        match digest_only {
            Some((said, sha256)) => LeftMark {
                said: said.to_owned(),
                copy: None,
                sha256: Some(sha256.to_owned()),
            },
            None => LeftMark {
                said: stored.to_owned(),
                copy: None,
                sha256: None,
            },
        }
    }

    /// Whether the copy with the id `copy`, whose file has the digest
    /// `sha256`, wrote this mark (C63(2), C64(1)): both are the mark's. A
    /// mark without an id is no copy's, and so is every mark for a marker
    /// without one.
    pub fn names(&self, copy: &str, sha256: &str) -> bool {
        self.copy.as_deref() == Some(copy) && self.sha256.as_deref() == Some(sha256)
    }

    /// What the mark says, with the copy it names, for a refusal.
    pub fn described(&self) -> String {
        match (&self.copy, &self.sha256) {
            (Some(copy), Some(sha256)) => format!(
                "{} (that copy has the id {copy}, and its SQLite file the SHA-256 {sha256})",
                self.said
            ),
            (_, Some(sha256)) => format!(
                "{} (the mark names no copy's id; the SQLite file of its copy has the SHA-256 \
                 {sha256})",
                self.said
            ),
            _ => format!("{} (the mark names no copy)", self.said),
        }
    }
}

/// A new id for a copy back: 32 digits of lower-case hex, random (C64(1)).
pub fn new_copy_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Whether `text` is `len` digits of lower-case hex.
fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Whether the schema has `leases`: one made before it has none, and no
/// mark.
const HAS_LEASES: &str = "SELECT to_regclass('leases') IS NOT NULL";

/// What the mark says, if there is one.
const LEFT: &str = "SELECT holder FROM leases WHERE name = $1";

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

/// The read that ends every writing transaction while the `hub` lease is
/// held (C57(1)): the lease row, locked for sharing, if it still names
/// this holder and fencing number and runs out later than the server's
/// own clock plus a margin: `$1` the name, `$2` the holder, `$3` the
/// fencing number, `$4` the margin in ms. The `COMMIT` follows it with
/// nothing between. A take or a renewal updates that row, so it waits
/// until such a transaction has ended; every transaction that reads the
/// row after a take finds the new holder and sends no `COMMIT`.
pub(crate) const LEASE_CHECK: &str = "SELECT 1 AS held FROM leases
    WHERE name = $1 AND holder = $2 AND fencing = $3
      AND expires_at > (extract(epoch FROM clock_timestamp()) * 1000)::bigint + $4
    FOR SHARE";

/// The turn a writing transaction takes before [`LEASE_CHECK`]: the lease
/// gate's advisory lock, shared (`$1` its key, [`gate_key`]). Shared
/// holders do not wait for one another; a take or a renewal takes the same
/// lock alone ([`GATE_ALONE`]) and so waits until every transaction that
/// holds it has ended.
///
/// Why a lock beside the row's: a row lock held for sharing lets a new
/// sharer in at once even while an update of the row waits, so under a
/// steady stream of writes a renewal could wait without end. The lock
/// manager's queue is fair: a request that comes after a waiting take or
/// renewal waits behind it, so the renewal waits for no more than the
/// transactions already past this step, each of which has only its
/// [`LEASE_CHECK`] and its `COMMIT` left (C57(1)).
pub(crate) const GATE_SHARED: &str = "SELECT pg_advisory_xact_lock_shared($1)";

/// How long a writer that holds the gate may be idle in its transaction
/// before the server ends it (C58(1)): sent before [`GATE_SHARED`], well
/// inside the `lock_timeout` a take or a renewal waits for the gate.
pub(crate) const STALLED_WRITER: &str = "SET LOCAL idle_in_transaction_session_timeout = '2s'";

/// The lease gate's advisory lock, alone, at the start of the transaction
/// of a take, a renewal or a release (`$1` its key).
const GATE_ALONE: &str = "SELECT pg_advisory_xact_lock($1)";

/// The key of the lease gate's advisory lock: one per schema, as the
/// lease row is.
pub(crate) fn gate_key(schema: &str) -> i64 {
    super::tx::advisory_key(schema, "lease", HUB_LEASE)
}

/// Reads the lease row as [`LEASE_CHECK`] does, on `conn`, inside the
/// transaction that is about to commit. `Ok(None)` when no lease is held;
/// `Ok(Some(false))` when the server no longer has this holder's lease, or
/// has it for less than the margin: the transaction must be rolled back.
pub(crate) async fn read_lease_for_commit(
    fence: &Fence,
    conn: &mut PgConnection,
) -> Result<Option<bool>, sqlx::Error> {
    let Some((holder, fencing, margin, key)) = fence.server_check() else {
        return Ok(None);
    };
    // A client that stalls from here on holds the gate, and the row, for
    // no more than this (C58(1)): the server ends a session idle in its
    // transaction past it, and a take or a renewal waits no longer.
    sql(STALLED_WRITER).execute(&mut *conn).await?;
    sql(GATE_SHARED).bind(key).execute(&mut *conn).await?;
    let row = sql(LEASE_CHECK)
        .bind(HUB_LEASE)
        .bind(holder)
        .bind(fencing)
        .bind(margin)
        .fetch_optional(conn)
        .await?;
    Ok(Some(row.is_some()))
}

/// The answer of a writing transaction that [`LEASE_CHECK`] stopped.
pub(crate) fn not_held_on_the_server() -> StoreError {
    StoreError::Unavailable(format!(
        "the server no longer gives this process the `{HUB_LEASE}` lease, or gives it for too \
         short a time: nothing was committed"
    ))
}

/// What keeps a store's writes from being sent without the `hub` lease
/// (C56, C57). Until a lease is taken it lets everything through; then it
/// lets writes through until the local deadline, which a renewal moves on,
/// and none once the lease was released or found in another holder's
/// hands. It also names the lease that [`LEASE_CHECK`] asks the server
/// for. Shared by every clone of the store.
#[derive(Default)]
pub(crate) struct Fence {
    held: AtomicBool,
    /// On the lease's clock, in ms; 0 once the lease is gone.
    deadline: AtomicU64,
    /// The holder, fencing number and margin [`LEASE_CHECK`] asks for,
    /// and the key of the lease gate ([`GATE_SHARED`]).
    lease: std::sync::Mutex<Option<(String, i64, Millis, i64)>>,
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

    /// The holder, fencing number and margin the server is asked for at
    /// the end of a writing transaction; `None` while no lease was taken
    /// (a store that holds none, or the migrations of a new schema, which
    /// run before the lease can exist).
    pub(crate) fn server_check(&self) -> Option<(String, i64, Millis, i64)> {
        if !self.held.load(Ordering::SeqCst) {
            return None;
        }
        self.lease
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn open_until(&self, deadline: Duration, holder: &str, fencing: i64, margin: Millis, key: i64) {
        *self
            .lease
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some((holder.to_owned(), fencing, margin, key));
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

    /// Marks the database as left by its installation (C61(2), C62(1)), in
    /// a transaction the `hub` lease fences. `said` is what a refusal
    /// prints; `copy` is the random id of the copy back, 32 hex digits,
    /// and `sha256` the digest of the SQLite file it made: together they
    /// name that copy (C63(1), C64(1)). A mark that is there already is
    /// kept, whoever wrote it. Answers the mark the database has now: the
    /// caller's own only when it names both.
    pub async fn mark_left(&self, said: &str, copy: &str, sha256: &str) -> StoreResult<LeftMark> {
        if !is_hex(copy, 32) {
            return Err(StoreError::Invalid(
                "the id that names a copy back is not 32 digits of lower-case hex",
            ));
        }
        if !is_hex(sha256, 64) {
            return Err(StoreError::Invalid(
                "the digest that names a copy back is not a SHA-256 in lower-case hex",
            ));
        }
        let stored = LeftMark::stored(said, copy, sha256);
        let now = with_retry!(self, "mark_left", |tx| {
            tx.execute(
                sql(MARK_LEFT)
                    .bind(EventId::new().to_string())
                    .bind(LEFT_MARK)
                    .bind(stored.as_str()),
            )
            .await?;
            let now = tx
                .optional(sql(LEFT).bind(LEFT_MARK), |row| {
                    Ok(row.get::<String, _>("holder"))
                })
                .await?;
            Ok(End::Commit(now))
        })?;
        match now {
            Some(stored) => Ok(LeftMark::read(&stored)),
            None => Err(StoreError::Unavailable(
                "the mark that the database was left is not there after it was written".to_owned(),
            )),
        }
    }

    /// What the database's mark says, if it was left (C61(2), C63(1)):
    /// read before anything is written, by the Hub, `backup`,
    /// `rotate-keys`, `check` and `db copy`. `None` for a schema without
    /// `leases`.
    pub async fn left(&self) -> StoreResult<Option<LeftMark>> {
        let mut conn = self.connection().await?;
        let has: bool = sqlx::query_scalar(HAS_LEASES)
            .fetch_one(&mut *conn)
            .await
            .map_err(map_error)?;
        if !has {
            return Ok(None);
        }
        let row = sql(LEFT)
            .bind(LEFT_MARK)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_error)?;
        Ok(row.map(|row| LeftMark::read(row.get("holder"))))
    }

    /// The holder of the `hub` lease while it is valid by the server's
    /// clock; `None` when no one holds it, or its holder's lease ran out
    /// (C59(4)). Only reads: no holder is displaced.
    pub async fn hub_holder(&self) -> StoreResult<Option<String>> {
        let mut conn = self.connection().await?;
        let row = sql(HOLDER)
            .bind(HUB_LEASE)
            .fetch_optional(&mut *conn)
            .await
            .map_err(map_error)?;
        Ok(row.and_then(|row| {
            let holder: String = row.get("holder");
            let until: i64 = row.get("expires_at");
            let now: i64 = row.get("now");
            (until > now).then_some(holder)
        }))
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

    /// A session opened as the store opens its own, outside any of the
    /// store's transactions: for the test that the server refuses a write
    /// sent on it (C58(4)).
    #[cfg(feature = "testing")]
    pub async fn session_for_tests(&self) -> StoreResult<PgConnection> {
        self.lease_connection().await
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
        let key = gate_key(&self.store.inner.schema);
        let renewed = self
            .on_own_connection(self.timing.answer_within, |conn| {
                let holder = holder.clone();
                Box::pin(async move {
                    let row = alone_at_the_gate(
                        conn,
                        key,
                        sql(RENEW)
                            .bind(HUB_LEASE)
                            .bind(holder)
                            .bind(fencing)
                            .bind(ttl),
                    )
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
        let key = gate_key(&self.store.inner.schema);
        let done = self
            .on_own_connection(limit, |conn| {
                let holder = holder.clone();
                Box::pin(async move {
                    alone_at_the_gate(
                        conn,
                        key,
                        sql(RELEASE_BY_SERVER_CLOCK)
                            .bind(HUB_LEASE)
                            .bind(holder)
                            .bind(fencing),
                    )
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
        // The server refuses a commit once the lease was renewed, by its
        // own clock, longer than `writes_for` ago: the same bound as the
        // local deadline, counted from when the renewal ran rather than
        // from when it was sent, so the local deadline comes first while
        // the clocks agree (C57(1)).
        let margin = ttl_ms(&self.timing)
            .saturating_sub(i64::try_from(self.timing.writes_for.as_millis()).unwrap_or(i64::MAX))
            .max(0);
        self.store.inner.fence.open_until(
            sent.saturating_add(self.timing.writes_for),
            &self.holder,
            self.lease.fencing,
            margin,
            gate_key(&self.store.inner.schema),
        );
    }

    /// Takes the lease, and ends the sessions of the holder before.
    async fn take(&mut self) -> StoreResult<()> {
        let sent = lease_clock();
        let holder = self.holder.clone();
        let ttl = ttl_ms(&self.timing);
        let limit = self.store.client_timeout();
        let key = gate_key(&self.store.inner.schema);
        let row = self
            .on_own_connection(limit, |conn| {
                let holder = holder.clone();
                Box::pin(async move {
                    let row = alone_at_the_gate(
                        conn,
                        key,
                        sql(TAKE)
                            .bind(EventId::new().to_string())
                            .bind(HUB_LEASE)
                            .bind(holder)
                            .bind(ttl),
                    )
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

    /// Ends the server sessions of the holder before (C56). This is help,
    /// not the guarantee: what keeps the holder before from committing is
    /// [`LEASE_CHECK`] (C57(1)). Each session not ended is logged with its
    /// process id, its state and why: the role may not end it, or it did
    /// not end within 5 s.
    async fn end_sessions_of(&mut self, identity: String, limit: Duration) {
        if !self.store.ends_sessions() {
            return;
        }
        let name = super::application_name(&identity);
        let ended = self
            .on_own_connection(limit, |conn| {
                let name = name.clone();
                Box::pin(async move {
                    let rows = sql(END_SESSIONS).bind(name).fetch_all(conn).await?;
                    rows.iter()
                        .map(|row| {
                            Ok(Session {
                                pid: row.try_get("pid")?,
                                state: row.try_get("state")?,
                                role: row.try_get("role")?,
                                allowed: row.try_get("allowed")?,
                                ended: row.try_get("ended")?,
                            })
                        })
                        .collect::<Result<Vec<_>, sqlx::Error>>()
                })
            })
            .await;
        match ended {
            Ok(sessions) => {
                let ended = sessions.iter().filter(|s| s.ended).count();
                if ended > 0 {
                    tracing::info!(
                        ended,
                        "the sessions of the Hub that held the database before were ended"
                    );
                }
                for session in sessions.iter().filter(|s| !s.ended) {
                    let why = if session.allowed {
                        "it did not end within 5 s"
                    } else {
                        "this role may not end it: it may end only sessions of roles it is a \
                         member of, or with pg_signal_backend"
                    };
                    tracing::warn!(
                        pid = session.pid,
                        state = %session.state,
                        role = %session.role,
                        "a session of the Hub that held the database before was not ended: \
                         {why}. It can commit nothing: every writing transaction reads the \
                         lease before it commits"
                    );
                }
            }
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

/// Runs `statement` in a transaction of its own that first takes the lease
/// gate alone ([`GATE_ALONE`], `key`): it waits for every writing
/// transaction that holds the gate shared, which has read the lease row
/// and is committing, and every such transaction that comes later waits
/// for it (C57(1)). Answers the row the statement returned, after the
/// `COMMIT`.
async fn alone_at_the_gate<'q>(
    conn: &mut PgConnection,
    key: i64,
    statement: super::Query<'q>,
) -> Result<Option<PgRow>, sqlx::Error> {
    let mut tx = conn.begin_with(super::tx::BEGIN_WRITING).await?;
    sql(GATE_ALONE).bind(key).execute(&mut *tx).await?;
    let row = statement.fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    Ok(row)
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

/// A session of the holder before, as `END_SESSIONS` answers it.
struct Session {
    pid: i32,
    state: String,
    role: String,
    allowed: bool,
    ended: bool,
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
