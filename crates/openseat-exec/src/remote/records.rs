//! What the remote kind keeps in the database (§6), as the kind sees it.
//!
//! The kind is written against this interface; the Hub implements it over
//! its store, and the tests over memory ([`MemRecords`], with the
//! `host-pod` feature).

use crate::backend::BoxFuture;
use openseat_types::error::Result;
use openseat_types::id::InstanceId;
use openseat_types::remote::{MemberPod, RemoteInstance};

/// The rows of `remote_instances` and `member_pods`.
pub trait RemoteRecords: Send + Sync + 'static {
    /// Records an instance before its pod is made; `false` if the id is
    /// stored.
    fn insert<'a>(&'a self, row: &'a RemoteInstance) -> BoxFuture<'a, Result<bool>>;
    fn get<'a>(&'a self, id: &'a InstanceId) -> BoxFuture<'a, Result<Option<RemoteInstance>>>;
    /// Every row of the backend (of every backend with `None`), the open
    /// ones only with `open_only`, whichever member holds it.
    fn list<'a>(
        &'a self,
        backend: Option<&'a str>,
        open_only: bool,
    ) -> BoxFuture<'a, Result<Vec<RemoteInstance>>>;
    /// Writes what changes in an instance's life; `false` when the row's
    /// holder or epoch is no longer the one given.
    fn update<'a>(&'a self, row: &'a RemoteInstance) -> BoxFuture<'a, Result<bool>>;
    /// Gives a row to a new holder with a higher epoch in one step.
    fn take<'a>(
        &'a self,
        id: &'a InstanceId,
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

    /// The rows in memory, for tests of the kind. `fail_after` makes the
    /// `n`th write from now fail, as a database that goes away does.
    #[derive(Clone, Default)]
    pub struct MemRecords {
        inner: Arc<Mutex<Inner>>,
    }

    #[derive(Default)]
    struct Inner {
        rows: BTreeMap<String, RemoteInstance>,
        pods: BTreeMap<String, MemberPod>,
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

        /// Removes a row, as a database restored from an older copy lacks
        /// it.
        pub fn forget(&self, id: &InstanceId) {
            self.lock().rows.remove(&id.to_string());
        }

        /// A copy of every row.
        pub fn rows(&self) -> Vec<RemoteInstance> {
            let mut rows: Vec<_> = self.lock().rows.values().cloned().collect();
            rows.sort_by(|a, b| {
                (a.started_at, a.id.to_string()).cmp(&(b.started_at, b.id.to_string()))
            });
            rows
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

        fn get<'a>(&'a self, id: &'a InstanceId) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
            Box::pin(async move { Ok(self.lock().rows.get(&id.to_string()).cloned()) })
        }

        fn list<'a>(
            &'a self,
            backend: Option<&'a str>,
            open_only: bool,
        ) -> BoxFuture<'a, Result<Vec<RemoteInstance>>> {
            Box::pin(async move {
                Ok(self
                    .rows()
                    .into_iter()
                    .filter(|r| backend.is_none_or(|b| r.backend == b))
                    .filter(|r| !open_only || r.state != RemoteState::Closed)
                    .collect())
            })
        }

        fn update<'a>(&'a self, row: &'a RemoteInstance) -> BoxFuture<'a, Result<bool>> {
            Box::pin(async move {
                let mut g = self.lock();
                match g.rows.get_mut(&row.id.to_string()) {
                    Some(stored)
                        if stored.member_id == row.member_id
                            && stored.owner_epoch == row.owner_epoch =>
                    {
                        let (backend, kind, space, version, hash, run, bound, uid, nonce, started) = (
                            stored.backend.clone(),
                            stored.kind,
                            stored.space_id,
                            stored.version_id,
                            stored.spec_hash.clone(),
                            stored.run_id,
                            stored.bound_user_id,
                            stored.uid,
                            stored.nonce.clone(),
                            stored.started_at,
                        );
                        let owner_name = stored.owner_name.clone();
                        *stored = row.clone();
                        // Only the columns that change are written.
                        stored.backend = backend;
                        stored.kind = kind;
                        stored.space_id = space;
                        stored.version_id = version;
                        stored.spec_hash = hash;
                        stored.run_id = run;
                        stored.bound_user_id = bound;
                        stored.uid = uid;
                        stored.nonce = nonce;
                        stored.started_at = started;
                        stored.owner_name = owner_name;
                        Ok(true)
                    }
                    _ => Ok(false),
                }
            })
        }

        fn take<'a>(
            &'a self,
            id: &'a InstanceId,
            member_id: &'a str,
            owner_name: &'a str,
            epoch: i64,
        ) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
            Box::pin(async move {
                let mut g = self.lock();
                match g.rows.get_mut(&id.to_string()) {
                    Some(r) if r.owner_epoch < epoch && r.state != RemoteState::Closed => {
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
