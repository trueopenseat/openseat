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
    fired: Arc<Mutex<HashMap<&'static str, usize>>>,
}

impl Faulty {
    pub fn new(inner: HubStore) -> Faulty {
        Faulty {
            inner,
            armed: Arc::default(),
            fired: Arc::default(),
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

    /// How many answers of `method` were turned into `Unavailable`.
    pub fn fired(&self, method: &str) -> usize {
        self.fired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(method)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn after<T>(&self, method: &'static str, answer: StoreResult<T>) -> StoreResult<T> {
        let value = answer?;
        {
            let mut armed = self.armed.lock().unwrap_or_else(|e| e.into_inner());
            match armed.get_mut(method) {
                Some(left) if *left > 0 => *left -= 1,
                _ => return Ok(value),
            }
        }
        *self
            .fired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(method)
            .or_default() += 1;
        Err(StoreError::Unavailable(format!(
            "injected after `{method}` committed: the answer was lost"
        )))
    }
}
