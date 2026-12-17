//! The gate of `hub.lock` (stage 6, piece 6.4-D; design §10.5, C89).
//!
//! A Hub that serves a `kubernetes` backend holds `hub.lock` on the shared
//! volume for its life, and confirms it every [`CONFIRM_EVERY`]: a write
//! of a few bytes and a sync on the lock's own descriptor, which fails
//! once the NFS client has lost the lock. A confirmation counts from the
//! moment it was **issued**, read on the clock of the machine since boot
//! (`CLOCK_BOOTTIME`), never from when it completed: a confirmation that
//! waited on a hard mount for a minute says nothing of that minute.
//!
//! [`Fence`] keeps the issue time of the last confirmation that succeeded.
//! An action that changes the installation asks it first
//! ([`Fence::begin`]): it may begin only while that confirmation is less
//! than [`WINDOW`] old, and its own deadline is cut so that it ends inside
//! the window. A mount that blocks makes the confirmations block, the last
//! success ages, and the gate shuts by itself; nothing has to notice.
//!
//! Once the lock is found lost ([`Fence::lose`]) the gate never opens
//! again, whatever a later confirmation says: a lost lock is never taken
//! back silently. The Hub ends.
//!
//! The clock is given ([`BootClock`]): the Hub gives the machine's, a test
//! gives its own. This crate reads no clock of the system itself.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// How often the lock is confirmed.
pub const CONFIRM_EVERY: Duration = Duration::from_secs(5);

/// How long after the issue of the last confirmation that succeeded an
/// action may still begin, its deadline included (C89).
pub const WINDOW: Duration = Duration::from_secs(20);

/// The deadline of a request to the cluster's API that changes something
/// (C89): reads keep their own (30 s).
pub const MUTATE_DEADLINE: Duration = Duration::from_secs(10);

/// The time since the machine booted, suspended time included.
pub type BootClock = Arc<dyn Fn() -> Duration + Send + Sync>;

/// Why the gate is shut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shut(pub String);

impl std::fmt::Display for Shut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Shut {}

struct State {
    /// The issue time of the last confirmation that succeeded.
    last: Option<Duration>,
    /// Why the lock is lost, once it is.
    lost: Option<String>,
}

struct Inner {
    clock: BootClock,
    window: Duration,
    /// What the lock is, for the texts: its path.
    what: String,
    state: Mutex<State>,
}

/// The gate of one Hub's `hub.lock`. Cloning gives the same gate.
#[derive(Clone)]
pub struct Fence(Arc<Inner>);

impl std::fmt::Debug for Fence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = locked(&self.0.state);
        f.debug_struct("Fence")
            .field("what", &self.0.what)
            .field("last", &state.last)
            .field("lost", &state.lost)
            .finish()
    }
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Fence {
    /// A gate that is shut until the first confirmation. `what` names the
    /// lock in the texts (its path).
    pub fn new(what: &str, clock: BootClock) -> Fence {
        Fence::with_window(what, clock, WINDOW)
    }

    /// [`Fence::new`] with another window, for tests.
    pub fn with_window(what: &str, clock: BootClock, window: Duration) -> Fence {
        Fence(Arc::new(Inner {
            clock,
            window,
            what: what.to_owned(),
            state: Mutex::new(State {
                last: None,
                lost: None,
            }),
        }))
    }

    /// Now, on the gate's clock.
    pub fn now(&self) -> Duration {
        (self.0.clock)()
    }

    /// A confirmation issued at `issued` (on the gate's clock) succeeded.
    /// A lost lock stays lost.
    pub fn confirmed(&self, issued: Duration) {
        let mut state = locked(&self.0.state);
        if state.lost.is_none() {
            state.last = Some(state.last.map_or(issued, |last| last.max(issued)));
        }
    }

    /// The lock is lost: the gate is shut for good.
    pub fn lose(&self, why: &str) {
        let mut state = locked(&self.0.state);
        state.lost.get_or_insert_with(|| why.to_owned());
    }

    /// Why the lock is lost, once it is.
    pub fn lost(&self) -> Option<String> {
        locked(&self.0.state).lost.clone()
    }

    /// How long ago the last confirmation that succeeded was issued;
    /// `None` before the first.
    pub fn age(&self) -> Option<Duration> {
        let last = locked(&self.0.state).last?;
        Some(self.now().saturating_sub(last))
    }

    /// Asks to begin an action whose own deadline is `wanted`. The answer
    /// is the deadline it may have: `wanted`, cut to end inside the
    /// window. Zero asks only whether it may begin now (the volume's
    /// calls, which are checked at their issue).
    pub fn begin(&self, wanted: Duration) -> Result<Duration, Shut> {
        let now = self.now();
        let state = locked(&self.0.state);
        if let Some(why) = &state.lost {
            return Err(Shut(format!(
                "{} is lost ({why}): this Hub changes nothing and ends",
                self.0.what
            )));
        }
        let Some(last) = state.last else {
            return Err(Shut(format!(
                "{} was not confirmed yet: nothing that changes the installation begins",
                self.0.what
            )));
        };
        let end = last + self.0.window;
        match end.checked_sub(now).filter(|left| !left.is_zero()) {
            Some(left) => Ok(wanted.min(left)),
            None => Err(Shut(format!(
                "{} was last confirmed {} s ago, more than {} s: the volume or its lock does \
                 not answer, and nothing that changes the installation begins until it is \
                 confirmed again",
                self.0.what,
                now.saturating_sub(last).as_secs(),
                self.0.window.as_secs()
            ))),
        }
    }

    /// Whether an action may begin now: [`Fence::begin`] with no deadline.
    pub fn check(&self) -> Result<(), Shut> {
        self.begin(Duration::ZERO).map(drop)
    }

    fn downgrade(&self) -> Weak<Inner> {
        Arc::downgrade(&self.0)
    }
}

/// The gate of this process's Hub, for the calls on the data directory
/// ([`crate::shared::files`]). Kept weakly: once the Hub that holds the
/// lock is gone, its gate no longer shuts anything.
static INSTALLED: Mutex<Option<Weak<Inner>>> = Mutex::new(None);

/// Makes `fence` the gate that this process's calls on the data directory
/// ask at their issue. A later one takes the place of the one before.
pub fn install(fence: &Fence) {
    *locked(&INSTALLED) = Some(fence.downgrade());
}

/// The gate this process's calls on the data directory ask, while the Hub
/// that holds it lives.
pub fn installed() -> Option<Fence> {
    locked(&INSTALLED).as_ref()?.upgrade().map(Fence)
}

/// Whether the installed gate lets a call on the data directory begin now.
pub fn check_installed() -> Result<(), Shut> {
    match installed() {
        Some(fence) => fence.check(),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A clock that moves only when told to, in milliseconds.
    fn clock() -> (BootClock, Arc<AtomicU64>) {
        let at = Arc::new(AtomicU64::new(1_000_000));
        let read = Arc::clone(&at);
        (
            Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst))),
            at,
        )
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn the_gate_is_shut_before_the_first_confirmation() {
        let (clock, _) = clock();
        let fence = Fence::new("hub.lock", clock);
        assert!(fence.check().unwrap_err().0.contains("not confirmed yet"));
    }

    #[test]
    fn an_action_begins_only_within_20_s_of_the_last_issued_success_and_ends_inside_them() {
        let (clock, at) = clock();
        let fence = Fence::new("hub.lock", clock);
        let issued = fence.now();
        // The confirmation took 4 s to complete: it counts from its issue.
        at.fetch_add(4_000, Ordering::SeqCst);
        fence.confirmed(issued);
        assert_eq!(fence.begin(MUTATE_DEADLINE), Ok(MUTATE_DEADLINE));
        // 12 s after the issue a 10 s request is cut to the 8 s left.
        at.fetch_add(8_000, Ordering::SeqCst);
        assert_eq!(fence.begin(MUTATE_DEADLINE), Ok(secs(8)));
        assert_eq!(fence.begin(Duration::ZERO), Ok(Duration::ZERO));
        // At 20 s nothing begins, a call checked at its issue neither.
        at.fetch_add(8_000, Ordering::SeqCst);
        let shut = fence.begin(MUTATE_DEADLINE).unwrap_err();
        assert!(shut.0.contains("last confirmed 20 s ago"), "{shut}");
        assert!(fence.check().is_err());
        // A later confirmation opens it again.
        let issued = fence.now();
        fence.confirmed(issued);
        assert_eq!(fence.begin(MUTATE_DEADLINE), Ok(MUTATE_DEADLINE));
    }

    #[test]
    fn a_confirmation_that_completes_late_counts_from_its_issue_and_does_not_open_the_gate() {
        let (clock, at) = clock();
        let fence = Fence::new("hub.lock", clock);
        fence.confirmed(fence.now());
        // The next one is issued at 5 s and blocks on a hard mount for
        // a minute.
        at.fetch_add(5_000, Ordering::SeqCst);
        let issued = fence.now();
        at.fetch_add(60_000, Ordering::SeqCst);
        assert!(fence.check().is_err());
        // It completes: it was issued 60 s ago, and the gate stays shut.
        fence.confirmed(issued);
        assert!(fence.check().is_err());
        assert_eq!(fence.age(), Some(secs(60)));
    }

    #[test]
    fn a_lost_lock_shuts_the_gate_for_good() {
        let (clock, _) = clock();
        let fence = Fence::new("hub.lock", clock);
        fence.confirmed(fence.now());
        fence.lose("the write failed: Input/output error");
        let shut = fence.check().unwrap_err();
        assert!(shut.0.contains("is lost"), "{shut}");
        // Never taken back: a confirmation that succeeds later (the
        // client took the lock again behind the Hub's back) opens nothing.
        fence.confirmed(fence.now());
        assert!(fence.check().is_err());
        assert_eq!(
            fence.lost().as_deref(),
            Some("the write failed: Input/output error")
        );
    }
}
