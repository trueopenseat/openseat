//! What the remote kind keeps in the database (§6), as the kind sees it.
//!
//! The kind is written against this interface; the Hub implements it over
//! its store, and the tests over memory ([`MemRecords`], with the
//! `host-pod` feature).

use crate::backend::BoxFuture;
use openseat_types::error::Result;
use openseat_types::id::InstanceId;
use openseat_types::remote::{Inserted, MemberPod, RemoteChange, RemoteInstance, Room};

/// The rows of `remote_instances` and `member_pods`.
pub trait RemoteRecords: Send + Sync + 'static {
    /// Records an instance before its pod is made; `false` if the id is
    /// stored.
    fn insert<'a>(&'a self, row: &'a RemoteInstance) -> BoxFuture<'a, Result<bool>>;
    /// As [`RemoteRecords::insert`], counted against the backend's limits
    /// in the same step (stage 6, C37): the backend's open rows of every
    /// member, with their memory. Records that count nothing insert as
    /// [`RemoteRecords::insert`] does.
    fn insert_counted<'a>(
        &'a self,
        row: &'a RemoteInstance,
        room: &'a Room,
    ) -> BoxFuture<'a, Result<Inserted>> {
        let _ = room;
        Box::pin(async move {
            Ok(if self.insert(row).await? {
                Inserted::Stored
            } else {
                Inserted::Exists
            })
        })
    }
    fn get<'a>(&'a self, id: &'a InstanceId) -> BoxFuture<'a, Result<Option<RemoteInstance>>>;
    /// Every row of the backend (of every backend with `None`), the open
    /// ones only with `open_only`, whichever member holds it. A listed
    /// row is without `sent_pod`, which is large and which no listing
    /// needs: whoever compares a pod with what was sent reads its row
    /// with [`RemoteRecords::get`].
    fn list<'a>(
        &'a self,
        backend: Option<&'a str>,
        open_only: bool,
    ) -> BoxFuture<'a, Result<Vec<RemoteInstance>>>;
    /// Makes one change to a row: its own columns, under its own condition
    /// ([`RemoteChange`]). `false` when nothing was written: the row is
    /// closed (which is final), is no longer held by `member_id` with
    /// `epoch`, or is not in a state the change starts from.
    fn change<'a>(
        &'a self,
        id: &'a InstanceId,
        member_id: &'a str,
        epoch: i64,
        change: &'a RemoteChange,
    ) -> BoxFuture<'a, Result<bool>>;
    /// Gives a row to a new holder with a higher epoch in one step, only
    /// while it is still held by `from` (the member and the epoch the
    /// taker read): a row another holder took meanwhile is never taken
    /// from it (C67 (7)).
    fn take<'a>(
        &'a self,
        id: &'a InstanceId,
        from: (&'a str, i64),
        member_id: &'a str,
        owner_name: &'a str,
        epoch: i64,
    ) -> BoxFuture<'a, Result<Option<RemoteInstance>>>;
    fn highest_epoch(&self) -> BoxFuture<'_, Result<i64>>;
    fn delete_ended(&self, ended_before: i64) -> BoxFuture<'_, Result<u64>>;
    fn set_member_pod<'a>(&'a self, row: &'a MemberPod) -> BoxFuture<'a, Result<()>>;
    fn member_pod<'a>(&'a self, member_id: &'a str) -> BoxFuture<'a, Result<Option<MemberPod>>>;
}

/// Whether the member that held a row has ended, so that its rows may be
/// taken (S5 C83, C93). The Hub answers from its members' table; with one
/// replica, a former Hub process is the only holder there can be.
pub trait Holders: Send + Sync + 'static {
    fn is_gone<'a>(&'a self, member_id: &'a str) -> BoxFuture<'a, bool>;

    /// Whether this process's own member still holds what it holds: its
    /// membership is not lost and its fence's deadline has not passed
    /// (piece 6.1-G). What only the database's fence cannot keep from a
    /// former Hub that still runs beside its successor, the claims of
    /// user ids on the shared volume (C71 (2)), is changed only while
    /// this answers `true`. Read often: it must be cheap. Without a
    /// membership (a Hub of one process on SQLite, a test) it is always
    /// `true`.
    fn holds(&self) -> bool {
        true
    }
}

/// Every other holder is gone: a Hub with a single member.
#[derive(Debug, Default, Clone, Copy)]
pub struct OnlyMember;

impl Holders for OnlyMember {
    fn is_gone<'a>(&'a self, _member_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }
}

#[cfg(feature = "host-pod")]
pub use mem::MemRecords;

#[cfg(feature = "host-pod")]
mod mem {
    use super::*;
    use openseat_types::remote::RemoteState;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    /// The rows in memory, for tests of the kind.
    #[derive(Clone, Default)]
    pub struct MemRecords {
        inner: Arc<Mutex<Inner>>,
    }

    #[derive(Default)]
    struct Inner {
        rows: BTreeMap<String, RemoteInstance>,
        /// The memory each counted row was inserted with (C37).
        memory: BTreeMap<String, u64>,
        pods: BTreeMap<String, MemberPod>,
        unreadable: bool,
        unlistable: bool,
    }

    impl MemRecords {
        pub fn new() -> MemRecords {
            MemRecords::default()
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
            self.inner.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// Records that hold these rows: a database restored from a copy.
        pub fn from_rows(rows: Vec<RemoteInstance>) -> MemRecords {
            let r = MemRecords::new();
            {
                let mut g = r.lock();
                for row in rows {
                    g.rows.insert(row.id.to_string(), row);
                }
            }
            r
        }

        /// Adds a row as it is, whatever its holder: another backend's or
        /// another member's.
        pub fn put(&self, row: RemoteInstance) {
            self.lock().rows.insert(row.id.to_string(), row);
        }

        /// Removes a row, as a database restored from an older copy lacks
        /// it.
        pub fn forget(&self, id: &InstanceId) {
            self.lock().rows.remove(&id.to_string());
        }

        /// Makes every read of one row fail, as a database that does not
        /// answer; the list of rows still answers.
        pub fn fail_reads(&self, on: bool) {
            self.lock().unreadable = on;
        }

        /// Makes every list of the rows fail, as a database that does not
        /// answer.
        pub fn fail_lists(&self, on: bool) {
            self.lock().unlistable = on;
        }

        /// A copy of every row.
        pub fn rows(&self) -> Vec<RemoteInstance> {
            let mut rows: Vec<_> = self.lock().rows.values().cloned().collect();
            rows.sort_by(|a, b| {
                (a.started_at, a.id.to_string()).cmp(&(b.started_at, b.id.to_string()))
            });
            rows
        }

        /// What the cleaning of the member `from` does to its rows in the
        /// Hub's store (piece 6.3-A, C34): each open row that is not a
        /// run's is the member `to`'s, under its node name `to_name`, with
        /// the epoch it had. How many rows changed.
        pub fn reown_pods(&self, from: &str, to: &str, to_name: &str) -> usize {
            let mut g = self.lock();
            let mut n = 0;
            for r in g.rows.values_mut() {
                if r.member_id == from
                    && r.state != RemoteState::Closed
                    && r.kind != openseat_types::remote::RemoteKind::Run
                {
                    r.member_id = to.to_owned();
                    r.owner_name = to_name.to_owned();
                    n += 1;
                }
            }
            n
        }
    }

    impl RemoteRecords for MemRecords {
        fn insert<'a>(&'a self, row: &'a RemoteInstance) -> BoxFuture<'a, Result<bool>> {
            Box::pin(async move {
                let mut g = self.lock();
                let key = row.id.to_string();
                if g.rows.contains_key(&key) {
                    return Ok(false);
                }
                g.rows.insert(key, row.clone());
                Ok(true)
            })
        }

        fn insert_counted<'a>(
            &'a self,
            row: &'a RemoteInstance,
            room: &'a Room,
        ) -> BoxFuture<'a, Result<Inserted>> {
            Box::pin(async move {
                let mut g = self.lock();
                let key = row.id.to_string();
                if g.rows.contains_key(&key) {
                    return Ok(Inserted::Exists);
                }
                let open: Vec<&RemoteInstance> = g
                    .rows
                    .values()
                    .filter(|r| r.backend == row.backend && r.state != RemoteState::Closed)
                    .collect();
                let used: u64 = open
                    .iter()
                    .map(|r| g.memory.get(&r.id.to_string()).copied().unwrap_or(0))
                    .sum();
                if open.len() >= room.max_instances as usize
                    || room
                        .max_memory
                        .is_some_and(|max| used.saturating_add(room.memory) > max)
                {
                    return Ok(Inserted::Full);
                }
                g.memory.insert(key.clone(), room.memory);
                g.rows.insert(key, row.clone());
                Ok(Inserted::Stored)
            })
        }

        fn get<'a>(&'a self, id: &'a InstanceId) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
            Box::pin(async move {
                let g = self.lock();
                if g.unreadable {
                    return Err(openseat_types::error::Error::new(
                        openseat_types::error::ErrorCode::StorageDatabaseUnavailable,
                        "the database does not answer",
                    ));
                }
                Ok(g.rows.get(&id.to_string()).cloned())
            })
        }

        fn list<'a>(
            &'a self,
            backend: Option<&'a str>,
            open_only: bool,
        ) -> BoxFuture<'a, Result<Vec<RemoteInstance>>> {
            Box::pin(async move {
                if self.lock().unlistable {
                    return Err(openseat_types::error::Error::new(
                        openseat_types::error::ErrorCode::StorageDatabaseUnavailable,
                        "the database does not answer",
                    ));
                }
                Ok(self
                    .rows()
                    .into_iter()
                    .filter(|r| backend.is_none_or(|b| r.backend == b))
                    .filter(|r| !open_only || r.state != RemoteState::Closed)
                    .map(|mut r| {
                        r.sent_pod = None;
                        r
                    })
                    .collect())
            })
        }

        fn change<'a>(
            &'a self,
            id: &'a InstanceId,
            member_id: &'a str,
            epoch: i64,
            change: &'a RemoteChange,
        ) -> BoxFuture<'a, Result<bool>> {
            Box::pin(async move {
                let mut g = self.lock();
                match g.rows.get_mut(&id.to_string()) {
                    Some(stored)
                        if stored.member_id == member_id && stored.owner_epoch == epoch =>
                    {
                        Ok(change.apply(stored))
                    }
                    _ => Ok(false),
                }
            })
        }

        fn take<'a>(
            &'a self,
            id: &'a InstanceId,
            from: (&'a str, i64),
            member_id: &'a str,
            owner_name: &'a str,
            epoch: i64,
        ) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
            Box::pin(async move {
                let mut g = self.lock();
                match g.rows.get_mut(&id.to_string()) {
                    Some(r)
                        if r.owner_epoch < epoch
                            && r.state != RemoteState::Closed
                            && r.member_id == from.0
                            && r.owner_epoch == from.1 =>
                    {
                        r.member_id = member_id.to_owned();
                        r.owner_name = owner_name.to_owned();
                        r.owner_epoch = epoch;
                        Ok(Some(r.clone()))
                    }
                    _ => Ok(None),
                }
            })
        }

        fn highest_epoch(&self) -> BoxFuture<'_, Result<i64>> {
            Box::pin(async move {
                Ok(self
                    .lock()
                    .rows
                    .values()
                    .map(|r| r.owner_epoch)
                    .max()
                    .unwrap_or(0))
            })
        }

        fn delete_ended(&self, ended_before: i64) -> BoxFuture<'_, Result<u64>> {
            Box::pin(async move {
                let mut g = self.lock();
                let before = g.rows.len();
                g.rows.retain(|_, r| {
                    !(r.state == RemoteState::Closed
                        && r.ended_at.is_some_and(|t| t < ended_before))
                });
                Ok((before - g.rows.len()) as u64)
            })
        }

        fn set_member_pod<'a>(&'a self, row: &'a MemberPod) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                self.lock().pods.insert(row.member_id.clone(), row.clone());
                Ok(())
            })
        }

        fn member_pod<'a>(
            &'a self,
            member_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<MemberPod>>> {
            Box::pin(async move { Ok(self.lock().pods.get(member_id).cloned()) })
        }
    }
}
