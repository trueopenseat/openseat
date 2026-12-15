//! The user ids of builds (stage 6, piece 6.1-D2; C18, C19): one id of
//! `build_uids` for each build while it runs, and no two running builds
//! with the same one.
//!
//! The ids a Hub holds are kept in its memory. What outlives the Hub is
//! the rows: a build's row has its pod's user id, and a Hub that starts
//! gives the ids of its open rows to [`BuildUids::take`], which then gives
//! none of them. The probes of the protections take their ids here too,
//! for as long as their pods exist, so that a probe pod and a build never
//! share one.
//!
//! An id is given back when its [`BuildUid`] is dropped. C18 says when
//! that may be: after the build has ended **and** a fresh `get` has shown
//! its pod gone. Whoever holds the value keeps it until then.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// The ids of `build_uids` this Hub has given out.
#[derive(Debug)]
pub struct BuildUids {
    first: u32,
    last: u32,
    held: Mutex<BTreeSet<u32>>,
    /// Ids whose pods were not shown gone when their work was over.
    lingering: Mutex<Vec<BuildUid>>,
}

/// One id of `build_uids`, held until it is dropped.
#[derive(Debug)]
pub struct BuildUid {
    id: u32,
    of: Arc<BuildUids>,
}

impl BuildUid {
    pub fn id(&self) -> u32 {
        self.id
    }
}

impl Drop for BuildUid {
    fn drop(&mut self) {
        self.of
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

impl BuildUids {
    /// The ids `first` to `last`, both included.
    pub fn new((first, last): (u32, u32)) -> Arc<BuildUids> {
        Arc::new(BuildUids {
            first,
            last,
            held: Mutex::new(BTreeSet::new()),
            lingering: Mutex::new(Vec::new()),
        })
    }

    /// Keeps an id held whose pod was deleted and not yet shown gone
    /// (C18), until [`BuildUids::release_lingering`].
    pub fn linger(&self, id: BuildUid) {
        self.lingering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(id);
    }

    /// Gives back the lingering ids whose pods `gone` shows gone.
    pub fn release_lingering(&self, gone: impl Fn(u32) -> bool) {
        // Dropped outside the lock: a drop takes the other one.
        let released: Vec<BuildUid> = {
            let mut lingering = self.lingering.lock().unwrap_or_else(|e| e.into_inner());
            let (released, kept) = std::mem::take(&mut *lingering)
                .into_iter()
                .partition(|id| gone(id.id()));
            *lingering = kept;
            released
        };
        drop(released);
    }

    /// The lowest id that nothing holds: not one given out here and not
    /// dropped yet, and none of `elsewhere` (the ids of the open rows of
    /// builds, which a Hub that started anew, or another replica, holds).
    /// `None` when every id is held.
    pub fn take(self: &Arc<Self>, elsewhere: &BTreeSet<u32>) -> Option<BuildUid> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let id =
            (self.first..=self.last).find(|id| !held.contains(id) && !elsewhere.contains(id))?;
        held.insert(id);
        Some(BuildUid {
            id,
            of: self.clone(),
        })
    }

    /// The ids held now, lowest first.
    pub fn held(&self) -> Vec<u32> {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect()
    }

    pub fn range(&self) -> (u32, u32) {
        (self.first, self.last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [Proof, 6.1-D2] Two concurrent builds get different ids, an id is
    /// given again only after it was given back, and an id a row holds is
    /// not given at all.
    #[test]
    fn two_concurrent_builds_get_different_ids() {
        let uids = BuildUids::new((170_000, 170_003));
        let none = BTreeSet::new();
        let a = uids.take(&none).unwrap();
        let b = uids.take(&none).unwrap();
        assert_ne!(a.id(), b.id());
        assert_eq!((a.id(), b.id()), (170_000, 170_001));
        assert_eq!(uids.held(), vec![170_000, 170_001]);
        // The first build's pod is shown gone: its id is free again, and
        // the second build's is not.
        drop(a);
        let c = uids.take(&none).unwrap();
        assert_eq!(c.id(), 170_000);
        assert_ne!(c.id(), b.id());
        // The rows of builds another Hub process started hold theirs.
        let rows: BTreeSet<u32> = [170_002].into();
        let d = uids.take(&rows).unwrap();
        assert_eq!(d.id(), 170_003);
        assert!(uids.take(&rows).is_none(), "every id is held");
        drop(b);
        assert_eq!(uids.take(&rows).unwrap().id(), 170_001);
    }

    /// Many builds at once: every id is given once.
    #[test]
    fn ids_taken_from_many_threads_are_all_different() {
        let uids = BuildUids::new((1000, 1063));
        let taken: Vec<_> = (0..8)
            .map(|_| {
                let uids = uids.clone();
                std::thread::spawn(move || {
                    (0..8)
                        .map(|_| uids.take(&BTreeSet::new()).unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let held: Vec<BuildUid> = taken.into_iter().flat_map(|t| t.join().unwrap()).collect();
        let ids: BTreeSet<u32> = held.iter().map(BuildUid::id).collect();
        assert_eq!(ids.len(), 64);
        assert!(uids.take(&BTreeSet::new()).is_none());
    }
}
