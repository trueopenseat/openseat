//! The retry wrapper of every write (C17), the guards (C16, C36) and, with
//! the feature `race-hooks`, the hooks that make races deterministic and
//! record what a method sends (C37).
//!
//! A write is written as
//!
//! ```ignore
//! with_retry!(self, "method", |tx| {
//!     tx.guard_row(sql(LOCK).bind(id)).await?;
//!     …
//!     Ok(End::Commit(value))
//! })
//! ```
//!
//! The body runs in a transaction at READ COMMITTED, and again from the
//! start when the server answers `40001` or `40P01` (at most five times,
//! with a random wait of 5 to 100 ms) or `0A000`, a statement kept from
//! before the schema changed, or once more on a new connection
//! when the connection failed before `COMMIT` was sent. A connection that
//! fails while `COMMIT` is under way leaves the outcome unknown: the answer
//! is `Unavailable`, "outcome unknown". An error that carries a SQLSTATE
//! at `COMMIT`, such as a deferred constraint, is a known outcome and is
//! answered as any error of the transaction. Only database work happens
//! in the body.

use super::leases::{MEMBER_GATE_ALONE, MEMBER_GATE_SHARED, STALLED_WRITER};
use super::members::{LOCK_PLACEMENT, PLACE_PLACEMENT};
use super::sqlstate::CHANGED_PLAN;
use super::{Failure, PgStore, Query, classify};
use crate::repo::{StoreError, StoreResult};
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgConnection, PgRow};
use sqlx::{Connection, Postgres, Transaction};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How many times a transaction runs at most on `40001` and `40P01`.
pub const MAX_TRIES: u32 = 5;

/// The statement of an advisory guard; its key is bound.
pub const ADVISORY_LOCK: &str = "SELECT pg_advisory_xact_lock($1)";

/// The statement of a shared advisory guard: writers that give a role to an
/// account or a rule share it, and a write of a role excludes them.
pub const ADVISORY_LOCK_SHARED: &str = "SELECT pg_advisory_xact_lock_shared($1)";

/// The code a transaction is run again for when a counter it placed went
/// before its lock (kind C): SQLSTATE `02000`, no data.
pub(crate) const COUNTER_GONE: &str = "02000";

/// Why a transaction ended without its value.
#[derive(Debug)]
pub(crate) enum TxError {
    /// The store's answer: no retry.
    Store(StoreError),
    /// Run it again: the SQLSTATE says so.
    Retry(&'static str),
    /// The connection failed.
    Connection(String),
}

impl From<StoreError> for TxError {
    fn from(e: StoreError) -> TxError {
        TxError::Store(e)
    }
}

impl From<sqlx::Error> for TxError {
    fn from(e: sqlx::Error) -> TxError {
        match classify(&e) {
            Failure::Store(e) => TxError::Store(e),
            Failure::Retry(code) => TxError::Retry(code),
            Failure::Connection(why) => TxError::Connection(why),
        }
    }
}

pub(crate) type TxResult<T> = Result<T, TxError>;

/// How a transaction's body ends.
pub(crate) enum End<T> {
    /// Commit, and answer `T`.
    Commit(T),
    /// Roll back, and answer `T`: the body found that nothing may change.
    Rollback(T),
}

/// The advisory key of a scope: the first 8 bytes of SHA-256 over
/// `<installation id>:<kind>:<id>` (C36), computed here and bound.
pub fn advisory_key(installation: &str, kind: &str, id: &str) -> i64 {
    let mut hash = Sha256::new();
    hash.update(installation.as_bytes());
    hash.update(b":");
    hash.update(kind.as_bytes());
    hash.update(b":");
    hash.update(id.as_bytes());
    let digest = hash.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(first)
}

/// A wait of 5 to 100 ms before a transaction runs again.
fn backoff() -> Duration {
    use std::hash::{BuildHasher, Hasher};
    // A fresh `RandomState` is seeded at random; no other source is needed
    // for a wait.
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    Duration::from_millis(5 + random % 96)
}

/// What one run of the wrapper keeps between attempts.
pub(crate) struct Attempt<'s> {
    store: &'s PgStore,
    method: &'static str,
    tries: u32,
    reconnected: bool,
    /// The connection to run on next, when it is to be the same one.
    kept: Option<sqlx::pool::PoolConnection<Postgres>>,
    /// One deadline over the whole call (C42, C58(5)): the wait for a
    /// connection, each transaction, the waits between tries and the one
    /// reconnect, so that no call takes longer than the client's limit.
    deadline: tokio::time::Instant,
}

impl<'s> Attempt<'s> {
    pub(crate) fn new(store: &'s PgStore, method: &'static str) -> Attempt<'s> {
        Attempt {
            store,
            method,
            tries: 0,
            reconnected: false,
            kept: None,
            deadline: tokio::time::Instant::now() + store.client_timeout(),
        }
    }

    /// What is left of the call's time.
    pub(crate) fn remaining(&self) -> Duration {
        self.deadline
            .saturating_duration_since(tokio::time::Instant::now())
    }

    fn late(&self) -> StoreError {
        StoreError::Unavailable(format!(
            "the database did not answer within {} s",
            self.store.client_timeout().as_secs()
        ))
    }

    pub(crate) async fn connection(&mut self) -> StoreResult<sqlx::pool::PoolConnection<Postgres>> {
        self.tries += 1;
        if let Some(conn) = self.kept.take() {
            return Ok(conn);
        }
        match tokio::time::timeout(self.remaining(), self.store.connection()).await {
            Ok(conn) => conn,
            Err(_) => Err(self.late()),
        }
    }

    /// Whether to answer or to run the transaction again.
    pub(crate) async fn judge<T>(
        &mut self,
        ran: Result<TxResult<T>, tokio::time::error::Elapsed>,
        committing: &AtomicBool,
        mut conn: sqlx::pool::PoolConnection<Postgres>,
    ) -> ControlFlow<StoreResult<T>> {
        let committing = committing.load(Ordering::SeqCst);
        match ran {
            Ok(Ok(value)) => ControlFlow::Break(Ok(value)),
            Ok(Err(TxError::Store(e))) => ControlFlow::Break(Err(e)),
            Ok(Err(TxError::Retry(code))) => {
                #[cfg(feature = "race-hooks")]
                self.store.inner.hooks.note_retry(code);
                if self.tries >= MAX_TRIES {
                    return ControlFlow::Break(Err(StoreError::Unavailable(format!(
                        "`{}` failed {MAX_TRIES} times on SQLSTATE {code}",
                        self.method
                    ))));
                }
                if code == CHANGED_PLAN {
                    // Other connections of the pool hold the same old
                    // statement: this one, without it, runs next.
                    match tokio::time::timeout(self.remaining(), conn.clear_cached_statements())
                        .await
                    {
                        Ok(Ok(())) => self.kept = Some(conn),
                        Ok(Err(_)) | Err(_) => drop(conn.detach()),
                    }
                    return ControlFlow::Continue(());
                }
                drop(conn);
                let wait = backoff();
                if wait >= self.remaining() {
                    return ControlFlow::Break(Err(self.late()));
                }
                tokio::time::sleep(wait).await;
                ControlFlow::Continue(())
            }
            Ok(Err(TxError::Connection(why))) => {
                drop(conn.detach());
                if committing {
                    return ControlFlow::Break(Err(unknown_outcome(&why)));
                }
                if self.reconnected {
                    return ControlFlow::Break(Err(StoreError::Unavailable(why)));
                }
                self.reconnected = true;
                ControlFlow::Continue(())
            }
            Err(_) => {
                drop(conn.detach());
                let why = format!(
                    "the database did not answer within {} s",
                    self.store.client_timeout().as_secs()
                );
                ControlFlow::Break(Err(if committing {
                    unknown_outcome(&why)
                } else {
                    StoreError::Unavailable(why)
                }))
            }
        }
    }
}

/// A commit whose answer was lost: it may or may not have happened.
fn unknown_outcome(why: &str) -> StoreError {
    StoreError::Unavailable(format!(
        "outcome unknown: {why} while the commit was under way; read again to learn it"
    ))
}

/// Runs `$body` in the retry wrapper as the method `$method`, with `$tx`
/// the transaction. The body is an expression of type
/// `TxResult<End<T>>`; the wrapper answers `StoreResult<T>`.
macro_rules! with_retry {
    ($store:expr, $method:expr, |$tx:ident| $body:block) => {{
        let __method: &'static str = $method;
        let __store: &$crate::postgres::PgStore = $store;
        let mut __attempt = $crate::postgres::tx::Attempt::new(__store, __method);
        loop {
            let mut __conn = match __attempt.connection().await {
                Ok(conn) => conn,
                Err(e) => break Err(e),
            };
            let __committing = ::std::sync::atomic::AtomicBool::new(false);
            let __ran = ::tokio::time::timeout(__attempt.remaining(), async {
                let mut __tx =
                    $crate::postgres::tx::Tx::begin(&mut __conn, __store, __method).await?;
                let __end: $crate::postgres::tx::TxResult<$crate::postgres::tx::End<_>> = {
                    let $tx = &mut __tx;
                    async { $body }.await
                };
                __tx.end(__end, &__committing).await
            })
            .await;
            match __attempt.judge(__ran, &__committing, __conn).await {
                ::std::ops::ControlFlow::Break(answer) => break answer,
                ::std::ops::ControlFlow::Continue(()) => continue,
            }
        }
    }};
}

/// How every transaction that may write begins: sessions are read-only
/// by default (C58(4)).
pub(crate) const BEGIN_WRITING: &str = "BEGIN READ WRITE";

/// One transaction of the wrapper.
pub(crate) struct Tx<'c> {
    tx: Transaction<'c, Postgres>,
    store: &'c PgStore,
    method: &'static str,
    /// The statements run so far that are not guards.
    done: usize,
    /// Set by the transaction in which a member ends its own row, holding
    /// its own lock alone: the read of that row at the end, which would
    /// find it ended, is left out.
    ends_itself: bool,
}

impl<'c> Tx<'c> {
    pub(crate) async fn begin(
        conn: &'c mut PgConnection,
        store: &'c PgStore,
        method: &'static str,
    ) -> TxResult<Tx<'c>> {
        // No transaction is begun once the local deadline of what the
        // handle writes under has passed: the `hub` lease's (C56), or the
        // member's (C81). Nor through a store's own handle once the store
        // holds a member, but for a join (C108).
        store.fence_for(method)?;
        // Sessions are read-only by default (C58(4)): this transaction,
        // fenced as above, is the one that asks to write.
        let tx = sqlx::Connection::begin_with(conn, BEGIN_WRITING).await?;
        let mut tx = Tx {
            tx,
            store,
            method,
            done: 0,
            ends_itself: false,
        };
        tx.note("BEGIN");
        tx.fault_at_begin().await?;
        Ok(tx)
    }

    /// Records the statement, when recording.
    #[allow(unused_variables)]
    pub(crate) fn note(&self, sql: &str) {
        #[cfg(feature = "race-hooks")]
        self.store.inner.hooks.note(self.method, sql);
    }

    /// Records the statement of `query`, when recording: sqlx gives the
    /// text of a query only in exchange for the query, so the same one is
    /// made again and given back.
    #[cfg(feature = "race-hooks")]
    fn noted<'q>(&self, mut query: Query<'q>) -> TxResult<Query<'q>> {
        use sqlx::Execute;
        let arguments = query
            .take_arguments()
            .map_err(sqlx::Error::Encode)?
            .unwrap_or_default();
        let text = query.sql();
        self.note(text.as_str());
        Ok(super::again(text, arguments))
    }

    #[cfg(not(feature = "race-hooks"))]
    fn noted<'q>(&self, query: Query<'q>) -> TxResult<Query<'q>> {
        Ok(query)
    }

    pub(crate) async fn execute(&mut self, query: Query<'_>) -> TxResult<u64> {
        let query = self.noted(query)?;
        let changed = query.execute(&mut *self.tx).await?.rows_affected();
        self.ran().await;
        Ok(changed)
    }

    pub(crate) async fn optional<T>(
        &mut self,
        query: Query<'_>,
        from: fn(&PgRow) -> StoreResult<T>,
    ) -> TxResult<Option<T>> {
        let query = self.noted(query)?;
        let row = query.fetch_optional(&mut *self.tx).await?;
        self.ran().await;
        Ok(row.as_ref().map(from).transpose()?)
    }

    pub(crate) async fn one<T>(
        &mut self,
        query: Query<'_>,
        from: fn(&PgRow) -> StoreResult<T>,
    ) -> TxResult<T> {
        let query = self.noted(query)?;
        let row = query.fetch_one(&mut *self.tx).await?;
        self.ran().await;
        Ok(from(&row)?)
    }

    pub(crate) async fn all<T>(
        &mut self,
        query: Query<'_>,
        from: fn(&PgRow) -> StoreResult<T>,
    ) -> TxResult<Vec<T>> {
        let query = self.noted(query)?;
        let rows = query.fetch_all(&mut *self.tx).await?;
        self.ran().await;
        Ok(rows.iter().map(from).collect::<StoreResult<Vec<T>>>()?)
    }

    /// Counts a statement that is not a guard, and holds the transaction
    /// there if a test asks.
    async fn ran(&mut self) {
        self.done += 1;
        self.reached(Point::AfterStatement(self.done)).await;
    }

    /// Takes a row guard: `query` is a `SELECT … FOR UPDATE` or `FOR NO KEY
    /// UPDATE` of the row that owns the decision. Whether the row exists is
    /// read after it, by a statement of its own, so that a test may take
    /// the guard out.
    pub(crate) async fn guard_row(&mut self, query: Query<'_>) -> TxResult<()> {
        if !self.unguarded() {
            let query = self.noted(query)?;
            query.fetch_all(&mut *self.tx).await?;
        }
        self.reached(Point::AfterGuard).await;
        Ok(())
    }

    /// Takes a space's own guard, as `guard_row` does, and refuses the
    /// write when this release does not know the owner (galaxies, DL-4):
    /// `query` is `LOCK_SPACE` or `LOCK_SPACE_TO_DELETE`. A space that is
    /// not there is the write's to answer.
    pub(crate) async fn guard_known(&mut self, query: Query<'_>) -> TxResult<()> {
        self.lock_known(query).await?;
        self.reached(Point::AfterGuard).await;
        Ok(())
    }

    /// As [`Tx::guard_known`], for a write whose guard goes on with
    /// another lock.
    pub(crate) async fn lock_known(&mut self, query: Query<'_>) -> TxResult<()> {
        if self.lock_owned(query).await? {
            Ok(())
        } else {
            Err(StoreError::SpaceElsewhere.into())
        }
    }

    /// Takes a space's own guard, as [`Tx::guard_known`] does, for a
    /// write of the clean-up, which leaves a space it may not change:
    /// answers false for a space whose stored owner is not known.
    pub(crate) async fn guard_if_known(&mut self, query: Query<'_>) -> TxResult<bool> {
        let known = self.lock_owned(query).await?;
        self.reached(Point::AfterGuard).await;
        Ok(known)
    }

    /// Locks a space and answers whether an account or a galaxy owns it;
    /// true for one that is not there.
    async fn lock_owned(&mut self, query: Query<'_>) -> TxResult<bool> {
        if self.unguarded() {
            return Ok(true);
        }
        let query = self.noted(query)?;
        match query.fetch_optional(&mut *self.tx).await? {
            Some(row) => Ok(super::get(&row, "known")?),
            None => Ok(true),
        }
    }

    /// Takes a row guard, as `guard_row` does, that locks several rows
    /// and answers their ids: the rows the transaction may change. Rows
    /// that a later statement sees but this one did not lock were
    /// committed after the guard, and are left alone. `None` when a test
    /// took the guard out.
    pub(crate) async fn guard_ids(&mut self, query: Query<'_>) -> TxResult<Option<Vec<String>>> {
        let ids = self.lock_ids(query).await?;
        self.reached(Point::AfterGuard).await;
        Ok(ids)
    }

    /// Locks more rows after the guard, as part of it, and answers their
    /// ids: a statement a test takes out with the guard, and that is not
    /// counted. `None` when a test took the guards out.
    pub(crate) async fn lock_ids(&mut self, query: Query<'_>) -> TxResult<Option<Vec<String>>> {
        if self.unguarded() {
            return Ok(None);
        }
        let query = self.noted(query)?;
        let rows = query.fetch_all(&mut *self.tx).await?;
        let ids = rows
            .iter()
            .map(|row| super::get(row, "id"))
            .collect::<StoreResult<Vec<String>>>()?;
        Ok(Some(ids))
    }

    /// Takes the advisory guards of the scopes `(kind, id)`, in ascending
    /// order of their keys, one statement each (C36).
    pub(crate) async fn guard_keys(&mut self, scopes: &[(&str, &str)]) -> TxResult<()> {
        if !self.unguarded() {
            let installation = self.store.installation_key();
            let mut keys: Vec<i64> = scopes
                .iter()
                .map(|(kind, id)| advisory_key(installation, kind, id))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                self.note(ADVISORY_LOCK);
                sqlx::query(ADVISORY_LOCK)
                    .bind(key)
                    .execute(&mut *self.tx)
                    .await?;
            }
        }
        self.reached(Point::AfterGuard).await;
        Ok(())
    }

    /// Takes the shared advisory guard of a scope as the method's first
    /// statement (kind R): the writes that give a role to an account or to
    /// a rule do not wait on each other, and a write of a role waits for
    /// them and they for it.
    pub(crate) async fn guard_keys_shared(&mut self, scopes: &[(&str, &str)]) -> TxResult<()> {
        self.lock_keys_shared(scopes).await?;
        self.reached(Point::AfterGuard).await;
        Ok(())
    }

    /// Takes the shared guard after the method's own first statement.
    pub(crate) async fn lock_keys_shared(&mut self, scopes: &[(&str, &str)]) -> TxResult<()> {
        if !self.unguarded() {
            let installation = self.store.installation_key();
            let mut keys: Vec<i64> = scopes
                .iter()
                .map(|(kind, id)| advisory_key(installation, kind, id))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                self.note(ADVISORY_LOCK_SHARED);
                sqlx::query(ADVISORY_LOCK_SHARED)
                    .bind(key)
                    .execute(&mut *self.tx)
                    .await?;
            }
        }
        Ok(())
    }

    /// The transaction's connection, for the steps that the store also
    /// runs outside the wrapper (ending a member). What is sent on it is
    /// neither recorded nor counted.
    pub(crate) fn conn(&mut self) -> &mut PgConnection {
        &mut self.tx
    }

    /// Takes the schema's lock alone, as a guard (kind K): the lease gate
    /// of 5.1, which a take of the `hub` lease holds alone too, so that a
    /// join and a command's take never miss one another (C81), and two
    /// first members never both find nobody to ask (C104).
    pub(crate) async fn guard_schema(&mut self) -> TxResult<()> {
        if !self.unguarded() {
            self.note(ADVISORY_LOCK);
            sqlx::query(ADVISORY_LOCK)
                .bind(super::leases::gate_key(&self.store.inner.schema))
                .execute(&mut *self.tx)
                .await?;
        }
        self.reached(Point::AfterGuard).await;
        Ok(())
    }

    /// Takes the lock of the member `id` alone, as a guard (kind K):
    /// whoever changes a member's state waits here for the member's
    /// writers that are committing, and every later one waits for it
    /// (C82).
    pub(crate) async fn guard_member_alone(&mut self, id: &str) -> TxResult<()> {
        if !self.unguarded() {
            self.lock_member_alone(id).await?;
        }
        self.reached(Point::AfterGuard).await;
        Ok(())
    }

    /// Takes the lock of the member `id` alone, after the transaction's
    /// guard.
    pub(crate) async fn lock_member_alone(&mut self, id: &str) -> TxResult<()> {
        self.note(MEMBER_GATE_ALONE);
        sqlx::query(MEMBER_GATE_ALONE)
            .bind(super::leases::member_key(&self.store.inner.schema, id))
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Takes the lock of the member `id` shared, to the transaction's
    /// end: no ending of that member comes before it (C113(2)).
    pub(crate) async fn lock_member_shared(&mut self, id: &str) -> TxResult<()> {
        // A client that stalls from here on holds the lock for no more than
        // this: the server ends a session idle in its transaction past it,
        // and the declaration that the member is gone waits no longer
        // (C58(1), C82, piece 5.2e1).
        self.note(STALLED_WRITER);
        sqlx::query(STALLED_WRITER).execute(&mut *self.tx).await?;
        self.note(MEMBER_GATE_SHARED);
        sqlx::query(MEMBER_GATE_SHARED)
            .bind(super::leases::member_key(&self.store.inner.schema, id))
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Locks the placement row of `space`, as a guard (kind C, C84, C99):
    /// the row is inserted if absent, then locked. A transaction that
    /// also takes the space's own guard takes that one first.
    pub(crate) async fn guard_placement(&mut self, space: &str) -> TxResult<()> {
        if !self.unguarded() {
            self.note(PLACE_PLACEMENT);
            sqlx::query(PLACE_PLACEMENT)
                .bind(space)
                .execute(&mut *self.tx)
                .await?;
            self.note(LOCK_PLACEMENT);
            sqlx::query(LOCK_PLACEMENT)
                .bind(space)
                .execute(&mut *self.tx)
                .await?;
        }
        self.reached(Point::AfterGuard).await;
        Ok(())
    }

    /// Whether `lease` is held now, by the server's clock: the lease's
    /// row is read and locked for sharing ([`NAMED_LEASE_CHECK`]), so that
    /// it cannot pass to another holder before this transaction ends.
    ///
    /// [`NAMED_LEASE_CHECK`]: super::leases::NAMED_LEASE_CHECK
    pub(crate) async fn lease_held(&mut self, lease: &crate::model::LeaseHeld) -> TxResult<bool> {
        self.note(super::leases::NAMED_LEASE_CHECK);
        Ok(super::leases::read_named_lease(lease, &mut self.tx).await?)
    }

    /// Says that this transaction ended the member `id` while holding its
    /// lock alone. When the handle writes as that member, its row is not
    /// read again at the end: it would be found ended.
    pub(crate) fn ended_member(&mut self, id: &str) {
        if self.store.fence.member().is_some_and(|(own, _)| own == id) {
            self.ends_itself = true;
        }
    }

    /// Ends the transaction as the body says.
    pub(crate) async fn end<T>(
        mut self,
        end: TxResult<End<T>>,
        committing: &AtomicBool,
    ) -> TxResult<T> {
        match end? {
            End::Commit(value) => {
                self.reached(Point::BeforeCommit).await;
                self.fault_before_commit().await?;
                // Nor is a commit sent then: the transaction is rolled
                // back (C56).
                if let Err(e) = self.store.fence_for(self.method) {
                    self.note("ROLLBACK");
                    let _ = self.tx.rollback().await;
                    return Err(TxError::Store(e));
                }
                // A handle "under" a lease (C5): each lease's row, locked
                // for sharing, is still this holder's by the server's
                // clock. Before the member's own check: a member's lock
                // is taken last (C94).
                let under = std::sync::Arc::clone(&self.store.under);
                for lease in under.iter() {
                    if !self.lease_held(lease).await? {
                        self.note("ROLLBACK");
                        let _ = self.tx.rollback().await;
                        return Err(TxError::Store(super::leases::named_lease_lost(&lease.name)));
                    }
                }
                // The server's own check (C57(1), C81): the `hub` lease's
                // row, or the member's row, locked for sharing, still
                // names this holder or a member that is not ended, so
                // that a take, or whoever ends the member, waits until
                // this transaction has ended. Only the commit follows:
                // the row stays locked for as short a time as can be.
                // Before it, the gate is taken shared, whose fair queue
                // keeps a renewal or an ending from waiting without end
                // behind a stream of such reads (see `GATE_SHARED`). A
                // SQLite store needs none of this: one process at a time
                // has its file, by the lock on it.
                let fence = std::sync::Arc::clone(&self.store.fence);
                let checked = if self.ends_itself {
                    None
                } else {
                    if fence.member().is_some() {
                        self.note(super::leases::MEMBER_GATE_SHARED);
                        self.note(super::leases::MEMBER_CHECK);
                    } else if fence.server_check().is_some() {
                        self.note(super::leases::GATE_SHARED);
                        self.note(super::leases::LEASE_CHECK);
                    }
                    super::leases::check_for_commit(&fence, &mut self.tx).await?
                };
                match checked {
                    Some(Some(super::leases::Checked::Lease)) => {
                        self.reached(Point::AfterLeaseCheck).await;
                    }
                    Some(Some(super::leases::Checked::Member)) => {
                        self.reached(Point::AfterMemberCheck).await;
                    }
                    Some(None) => {
                        self.note("ROLLBACK");
                        let _ = self.tx.rollback().await;
                        return Err(TxError::Store(if fence.member().is_some() {
                            super::leases::member_ended_on_the_server()
                        } else {
                            super::leases::not_held_on_the_server()
                        }));
                    }
                    None => {}
                }
                self.note("COMMIT");
                committing.store(true, Ordering::SeqCst);
                let Tx {
                    tx, store, method, ..
                } = self;
                tx.commit().await?;
                Tx::fault_after_commit(store, method)?;
                Ok(value)
            }
            End::Rollback(value) => {
                self.note("ROLLBACK");
                self.tx.rollback().await?;
                Ok(value)
            }
        }
    }

    #[cfg(not(feature = "race-hooks"))]
    pub(crate) fn unguarded(&self) -> bool {
        false
    }

    #[cfg(not(feature = "race-hooks"))]
    async fn reached(&mut self, _point: Point) {}

    #[cfg(not(feature = "race-hooks"))]
    async fn fault_at_begin(&mut self) -> TxResult<()> {
        Ok(())
    }

    #[cfg(not(feature = "race-hooks"))]
    async fn fault_before_commit(&mut self) -> TxResult<()> {
        Ok(())
    }

    #[cfg(not(feature = "race-hooks"))]
    fn fault_after_commit(_store: &PgStore, _method: &'static str) -> TxResult<()> {
        Ok(())
    }
}

/// A point of a transaction where a test may hold it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Point {
    /// Right after its guard (or where the guard would be).
    AfterGuard,
    /// Before `COMMIT` is sent.
    BeforeCommit,
    /// After the read of the `hub` lease that ends a transaction while the
    /// lease is held (C57(1)), right before `COMMIT`.
    AfterLeaseCheck,
    /// After the read of the member's row that ends a transaction of a
    /// handle "as" a member (C81), right before `COMMIT`.
    AfterMemberCheck,
    /// After the `n`th statement that is not a guard, counted from 1;
    /// the same whether the guard is taken or not.
    AfterStatement(usize),
}

#[cfg(feature = "race-hooks")]
pub(crate) use hooks::Hooks;
#[cfg(feature = "race-hooks")]
pub use hooks::{Fault, Pause, Statement};

#[cfg(feature = "race-hooks")]
mod hooks {
    //! For tests only (C37).

    use super::{Point, Tx, TxError, TxResult};
    use crate::postgres::PgStore;
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    use tokio::sync::watch;

    /// A statement a method sent, as recorded. `BEGIN`, `COMMIT` and
    /// `ROLLBACK` are recorded by name.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Statement {
        pub method: &'static str,
        pub sql: String,
    }

    /// A fault a test makes a method's next transaction meet, once.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Fault {
        /// The server raises `40001` before `COMMIT`.
        Serialization,
        /// The server ends the connection before `COMMIT`.
        Terminate,
        /// Every constraint is checked at `COMMIT`.
        DeferConstraints,
        /// `COMMIT` is sent and its answer lost: the connection reports an
        /// I/O error.
        LoseCommitAnswer,
    }

    struct Held {
        method: &'static str,
        point: Point,
        reached: watch::Sender<bool>,
        released: watch::Receiver<bool>,
        /// Whether the client says nothing while held, as a stalled one
        /// (C58(1)); otherwise it keeps its session busy, as a client
        /// that is there.
        silent: bool,
    }

    #[derive(Default)]
    struct State {
        held: Vec<Held>,
        unguarded: BTreeSet<&'static str>,
        faults: Vec<(&'static str, Fault)>,
        recording: bool,
        recorded: Vec<Statement>,
        /// The SQLSTATE of every transaction the server made the wrapper
        /// run again.
        retried: Vec<&'static str>,
    }

    #[derive(Default)]
    pub(crate) struct Hooks {
        state: Mutex<State>,
    }

    impl Hooks {
        fn state(&self) -> std::sync::MutexGuard<'_, State> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        pub(crate) fn note(&self, method: &'static str, sql: &str) {
            let mut state = self.state();
            if state.recording {
                state.recorded.push(Statement {
                    method,
                    sql: sql.to_owned(),
                });
            }
        }

        pub(crate) fn note_retry(&self, code: &'static str) {
            self.state().retried.push(code);
        }

        fn take_fault(&self, method: &'static str, fault: Fault) -> bool {
            let mut state = self.state();
            match state
                .faults
                .iter()
                .position(|(m, f)| *m == method && *f == fault)
            {
                Some(at) => {
                    state.faults.remove(at);
                    true
                }
                None => false,
            }
        }
    }

    /// A transaction a test holds at a point. Dropping it lets it go on.
    pub struct Pause {
        reached: watch::Receiver<bool>,
        release: watch::Sender<bool>,
    }

    impl Pause {
        /// Waits until a transaction of the method is held.
        pub async fn reached(&mut self) {
            let _ = self.reached.wait_for(|reached| *reached).await;
        }

        /// Lets the held transaction go on.
        pub fn release(&self) {
            let _ = self.release.send(true);
        }
    }

    impl Drop for Pause {
        fn drop(&mut self) {
            self.release();
        }
    }

    impl PgStore {
        /// Holds the next transaction of `method` that reaches `point`,
        /// until the answer is released or dropped. The client stays
        /// there meanwhile: it sends `SELECT 1` in the transaction every
        /// half second, so that the server does not end it as idle.
        pub fn pause(&self, method: &'static str, point: Point) -> Pause {
            self.hold_at(method, point, false)
        }

        /// As [`PgStore::pause`], but the client says nothing while held:
        /// a client that stalled, as a paused machine or a lost network
        /// does (C58(1)).
        pub fn stall(&self, method: &'static str, point: Point) -> Pause {
            self.hold_at(method, point, true)
        }

        fn hold_at(&self, method: &'static str, point: Point, silent: bool) -> Pause {
            let (reached_tx, reached_rx) = watch::channel(false);
            let (release_tx, release_rx) = watch::channel(false);
            self.inner.hooks.state().held.push(Held {
                method,
                point,
                reached: reached_tx,
                released: release_rx,
                silent,
            });
            Pause {
                reached: reached_rx,
                release: release_tx,
            }
        }

        /// Takes `method`'s guard out, to show what it prevents.
        pub fn without_guard(&self, method: &'static str) {
            self.inner.hooks.state().unguarded.insert(method);
        }

        /// Makes the next transaction of `method` meet `fault`.
        pub fn inject(&self, method: &'static str, fault: Fault) {
            self.inner.hooks.state().faults.push((method, fault));
        }

        /// Starts or stops recording the statements of transactions.
        pub fn record(&self, on: bool) {
            self.inner.hooks.state().recording = on;
        }

        /// What was recorded, and forgets it.
        pub fn recorded(&self) -> Vec<Statement> {
            std::mem::take(&mut self.inner.hooks.state().recorded)
        }

        /// The SQLSTATE of every transaction the server made this store
        /// run again since the last call: `40P01` is a deadlock.
        pub fn retried(&self) -> Vec<&'static str> {
            std::mem::take(&mut self.inner.hooks.state().retried)
        }
    }

    impl Tx<'_> {
        pub(crate) fn unguarded(&self) -> bool {
            self.store
                .inner
                .hooks
                .state()
                .unguarded
                .contains(self.method)
        }

        pub(super) async fn reached(&mut self, point: Point) {
            let held = {
                let mut state = self.store.inner.hooks.state();
                state
                    .held
                    .iter()
                    .position(|h| h.method == self.method && h.point == point)
                    .map(|at| state.held.remove(at))
            };
            let Some(mut held) = held else { return };
            let _ = held.reached.send(true);
            if held.silent {
                let _ = held.released.wait_for(|released| *released).await;
                return;
            }
            loop {
                if *held.released.borrow() {
                    return;
                }
                tokio::select! {
                    changed = held.released.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                    () = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                        // Not recorded: a test's, not the method's.
                        let _ = crate::postgres::sql("SELECT 1")
                            .execute(&mut *self.tx)
                            .await;
                    }
                }
            }
        }

        pub(super) async fn fault_at_begin(&mut self) -> TxResult<()> {
            if self
                .store
                .inner
                .hooks
                .take_fault(self.method, Fault::DeferConstraints)
            {
                self.execute(crate::postgres::sql("SET CONSTRAINTS ALL DEFERRED"))
                    .await?;
            }
            Ok(())
        }

        pub(super) async fn fault_before_commit(&mut self) -> TxResult<()> {
            let hooks = &self.store.inner.hooks;
            if hooks.take_fault(self.method, Fault::Serialization) {
                self.execute(crate::postgres::sql(
                    "DO $$ BEGIN RAISE EXCEPTION 'injected' USING ERRCODE = '40001'; END $$",
                ))
                .await?;
            }
            if hooks.take_fault(self.method, Fault::Terminate) {
                self.execute(crate::postgres::sql(
                    "SELECT pg_terminate_backend(pg_backend_pid())",
                ))
                .await?;
            }
            Ok(())
        }

        pub(super) fn fault_after_commit(store: &PgStore, method: &'static str) -> TxResult<()> {
            if store
                .inner
                .hooks
                .take_fault(method, Fault::LoseCommitAnswer)
            {
                let lost = sqlx::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "injected: the answer to COMMIT was lost",
                ));
                return Err(TxError::from(lost));
            }
            Ok(())
        }
    }

    impl std::fmt::Debug for Pause {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Pause")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_the_first_eight_bytes_of_the_hash() {
        // SHA-256 of "i:k:x" begins with these bytes.
        let digest = Sha256::digest(b"i:k:x");
        let mut first = [0u8; 8];
        first.copy_from_slice(&digest[..8]);
        assert_eq!(advisory_key("i", "k", "x"), i64::from_be_bytes(first));
        assert_ne!(
            advisory_key("one", "device_codes", ""),
            advisory_key("two", "device_codes", "")
        );
    }

    #[test]
    fn a_wait_is_5_to_100_ms() {
        for _ in 0..1000 {
            let wait = backoff();
            assert!(wait >= Duration::from_millis(5) && wait <= Duration::from_millis(100));
        }
    }
}
