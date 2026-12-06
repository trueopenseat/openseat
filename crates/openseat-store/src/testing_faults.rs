//! A store that commits a write and then answers `Unavailable`, as a
//! database does whose answer to `COMMIT` is lost (stage 5, piece 5.1-C2,
//! for the callers of C41). Behind the feature `testing`.

use crate::HubStore;
use crate::repo::{StoreError, StoreResult};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// [`HubStore`] with faults armed by method name. Every method of every
/// repository goes to the store held; one that is armed and succeeds
/// answers [`StoreError::Unavailable`] instead, its write kept.
#[derive(Clone)]
pub struct Faulty {
    pub inner: HubStore,
    armed: Arc<Mutex<HashMap<&'static str, usize>>>,
    conflicts: Arc<Mutex<HashMap<&'static str, usize>>>,
    fired: Arc<Mutex<HashMap<&'static str, usize>>>,
    calls: Arc<Mutex<HashMap<&'static str, usize>>>,
}

fn take_one(map: &Mutex<HashMap<&'static str, usize>>, method: &'static str) -> bool {
    let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
    match map.get_mut(method) {
        Some(left) if *left > 0 => {
            *left -= 1;
            true
        }
        _ => false,
    }
}

fn add_one(map: &Mutex<HashMap<&'static str, usize>>, method: &'static str) {
    *map.lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(method)
        .or_default() += 1;
}

impl Faulty {
    pub fn new(inner: HubStore) -> Faulty {
        Faulty {
            inner,
            armed: Arc::default(),
            conflicts: Arc::default(),
            fired: Arc::default(),
            calls: Arc::default(),
        }
    }

    /// The next `times` successful calls of `method` answer `Unavailable`.
    pub fn arm(&self, method: &'static str, times: usize) {
        *self
            .armed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(method)
            .or_default() += times;
    }

    /// The next `times` successful calls of `method` answer `Conflict`,
    /// their write kept: what a caller that tries again then finds is a
    /// write of its own that landed before it read again (stage 5,
    /// C57(4)).
    pub fn arm_conflict(&self, method: &'static str, times: usize) {
        *self
            .conflicts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(method)
            .or_default() += times;
    }

    /// How many answers of `method` were turned into an error.
    pub fn fired(&self, method: &str) -> usize {
        self.fired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(method)
            .copied()
            .unwrap_or(0)
    }

    /// How many times `method` was called.
    pub fn calls(&self, method: &str) -> usize {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(method)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn after<T>(&self, method: &'static str, answer: StoreResult<T>) -> StoreResult<T> {
        add_one(&self.calls, method);
        let value = answer?;
        if take_one(&self.armed, method) {
            add_one(&self.fired, method);
            return Err(StoreError::Unavailable(format!(
                "injected after `{method}` committed: the answer was lost"
            )));
        }
        if take_one(&self.conflicts, method) {
            add_one(&self.fired, method);
            return Err(StoreError::Conflict);
        }
        Ok(value)
    }
}
