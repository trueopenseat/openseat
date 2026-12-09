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
/// A call can also be held before it reaches the store
/// ([`Faulty::hold`]).
#[derive(Clone)]
pub struct Faulty {
    pub inner: HubStore,
    armed: Arc<Mutex<HashMap<&'static str, usize>>>,
    conflicts: Arc<Mutex<HashMap<&'static str, usize>>>,
    fired: Arc<Mutex<HashMap<&'static str, usize>>>,
    calls: Arc<Mutex<HashMap<&'static str, usize>>>,
    gates: Arc<Mutex<HashMap<&'static str, Gate>>>,
}

/// Calls of one method held before they reach the store: see
/// [`Faulty::hold`].
struct Gate {
    /// Calls still to be held.
    left: usize,
    /// Calls held now.
    waiting: usize,
    open: tokio::sync::watch::Sender<Held>,
}

/// What the calls held at a gate are to do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
    /// Wait.
    Wait,
    /// Go on to the store.
    Go,
    /// Go on to the store, and answer `Unavailable` after it.
    Lose,
}

/// The name a method's faults are armed and counted by. A write made
/// "as" a run's holder (stage 5, piece 5.2d1) is the write it was before
/// with one more condition, and goes by that write's name: a test that
/// arms the record of an output, its publication or a run's end means
/// whichever form the caller uses.
pub(crate) fn fault_name(method: &'static str) -> &'static str {
    match method {
        "insert_output_as" => "insert_output",
        "publish_output_as" => "publish_output",
        "end_run_as" => "end_run",
        "update_run_as" => "update_run",
        other => other,
    }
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
            gates: Arc::default(),
        }
    }

    /// The next `times` calls of `method` wait before they reach the
    /// store, until [`Faulty::let_go`]: the moment after a caller has
    /// decided to read or write and before it has done so, for a test of
    /// what may happen at that moment.
    pub fn hold(&self, method: &'static str, times: usize) {
        self.gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(method)
            .or_insert_with(|| Gate {
                left: 0,
                waiting: 0,
                open: tokio::sync::watch::channel(Held::Wait).0,
            })
            .left += times;
    }

    /// How many calls of `method` are held now.
    pub fn held(&self, method: &str) -> usize {
        self.gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(method)
            .map_or(0, |gate| gate.waiting)
    }

    /// Lets the calls of `method` that are held go on, and holds no more.
    pub fn let_go(&self, method: &str) {
        self.open(method, Held::Go);
    }

    /// As [`Faulty::let_go`], but each call that is held now answers
    /// `Unavailable` once the store has answered it, as an armed call
    /// does ([`Faulty::arm`]). The fault is for the calls held and for no
    /// other: a call of the same method by another task, already on its
    /// way or made a moment later, keeps its answer. [`Faulty::arm`]
    /// cannot say that; it fails whichever call succeeds next.
    pub fn let_go_and_lose(&self, method: &str) {
        self.open(method, Held::Lose);
    }

    fn open(&self, method: &str, held: Held) {
        let gate = self
            .gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(method);
        if let Some(gate) = gate {
            gate.open.send_replace(held);
        }
    }

    /// Waits while a call of `method` is to be held. Returns whether the
    /// call's answer is to be lost ([`Faulty::let_go_and_lose`]).
    pub(crate) async fn gate(&self, method: &'static str) -> bool {
        let mut open = {
            let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
            match gates.get_mut(method) {
                Some(gate) if gate.left > 0 => {
                    gate.left -= 1;
                    gate.waiting += 1;
                    gate.open.subscribe()
                }
                _ => return false,
            }
        };
        open.wait_for(|held| *held != Held::Wait)
            .await
            .is_ok_and(|held| *held == Held::Lose)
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

    pub(crate) fn after<T>(
        &self,
        method: &'static str,
        answer: StoreResult<T>,
        lose: bool,
    ) -> StoreResult<T> {
        add_one(&self.calls, method);
        let value = answer?;
        if lose || take_one(&self.armed, method) {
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
