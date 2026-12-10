//! The clock every timer of this crate goes through, with a fake that tests
//! advance by hand.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

/// A sleep handed out by a clock.
pub type Sleep = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Time as the dispatcher sees it.
pub trait Clock: Send + Sync + 'static {
    /// Milliseconds on a clock that never goes back. Only differences
    /// between two readings mean anything.
    fn now(&self) -> u64;

    /// Milliseconds since the Unix epoch, for events and metadata.
    fn wall_ms(&self) -> i64;

    /// Completes once `duration` has passed on this clock.
    fn sleep(&self, duration: Duration) -> Sleep;
}

/// The real clock.
#[derive(Clone, Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn wall_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    }

    fn sleep(&self, duration: Duration) -> Sleep {
        Box::pin(tokio::time::sleep(duration))
    }
}

struct FakeInner {
    now: u64,
    wall_origin: i64,
    sleepers: Vec<(u64, oneshot::Sender<()>)>,
}

/// A clock that stands still until a test moves it. Clones share one time.
#[derive(Clone)]
pub struct FakeClock {
    inner: Arc<Mutex<FakeInner>>,
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeClock {
    /// A clock whose wall time starts at a fixed moment in 2026.
    pub fn new() -> Self {
        Self::starting_at(1_780_000_000_000)
    }

    pub fn starting_at(wall_ms: i64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeInner {
                now: 0,
                wall_origin: wall_ms,
                sleepers: Vec::new(),
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, FakeInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Moves time forward and wakes every sleep that is now over.
    pub fn advance(&self, duration: Duration) {
        let due = {
            let mut inner = self.lock();
            let step = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
            inner.now = inner.now.saturating_add(step);
            let now = inner.now;
            let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut inner.sleepers)
                .into_iter()
                .filter(|(_, tx)| !tx.is_closed())
                .partition(|(at, _)| *at <= now);
            inner.sleepers = rest;
            due
        };
        for (_, tx) in due {
            let _ = tx.send(());
        }
    }

    /// Moves the wall clock by `by` milliseconds, forward or back, as a
    /// clock that is set does. Time that never goes back, and every sleep,
    /// stay as they are.
    pub fn move_wall(&self, by: i64) {
        let mut inner = self.lock();
        inner.wall_origin = inner.wall_origin.saturating_add(by);
    }

    /// How long until the nearest sleep that somebody still waits for is
    /// over, or `None`: a test sees from it that a space asks to be woken
    /// every few milliseconds (C131(3)).
    pub fn soonest(&self) -> Option<Duration> {
        let inner = self.lock();
        inner
            .sleepers
            .iter()
            .filter(|(_, tx)| !tx.is_closed())
            .map(|(at, _)| Duration::from_millis(at.saturating_sub(inner.now)))
            .min()
    }

    /// The number of sleeps still waiting, for tests of the clock itself.
    pub fn sleepers(&self) -> usize {
        self.lock()
            .sleepers
            .iter()
            .filter(|(_, tx)| !tx.is_closed())
            .count()
    }
}

impl Clock for FakeClock {
    fn now(&self) -> u64 {
        self.lock().now
    }

    fn wall_ms(&self) -> i64 {
        let inner = self.lock();
        inner
            .wall_origin
            .saturating_add(i64::try_from(inner.now).unwrap_or(i64::MAX))
    }

    fn sleep(&self, duration: Duration) -> Sleep {
        let step = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        if step == 0 {
            return Box::pin(async {});
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut inner = self.lock();
            let at = inner.now.saturating_add(step);
            // Sleeps that nobody waits for any more would otherwise pile up
            // while time stands still.
            if inner.sleepers.len() >= 256 {
                inner.sleepers.retain(|(_, tx)| !tx.is_closed());
            }
            inner.sleepers.push((at, tx));
        }
        Box::pin(async move {
            let _ = rx.await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Poll, Waker};

    fn is_ready(sleep: &mut Sleep) -> bool {
        let mut context = Context::from_waker(Waker::noop());
        matches!(sleep.as_mut().poll(&mut context), Poll::Ready(()))
    }

    #[test]
    fn a_sleep_ends_when_its_time_has_come_and_not_before() {
        let clock = FakeClock::new();
        let mut sleep = clock.sleep(Duration::from_secs(5));
        assert!(!is_ready(&mut sleep));
        clock.advance(Duration::from_millis(4_999));
        assert!(!is_ready(&mut sleep));
        clock.advance(Duration::from_millis(1));
        assert!(is_ready(&mut sleep));
        assert_eq!(clock.now(), 5_000);
    }

    #[test]
    fn wall_time_moves_with_the_clock() {
        let clock = FakeClock::starting_at(1_000);
        clock.advance(Duration::from_millis(250));
        assert_eq!(clock.wall_ms(), 1_250);
    }

    #[test]
    fn the_wall_clock_can_be_set_back_without_moving_time() {
        let clock = FakeClock::starting_at(10_000);
        let mut sleep = clock.sleep(Duration::from_secs(1));
        clock.move_wall(-5_000);
        assert_eq!(clock.wall_ms(), 5_000);
        assert_eq!(clock.now(), 0);
        assert!(!is_ready(&mut sleep));
        clock.move_wall(7_000);
        assert_eq!(clock.wall_ms(), 12_000);
        assert!(!is_ready(&mut sleep));
    }

    #[test]
    fn an_abandoned_sleep_is_forgotten() {
        let clock = FakeClock::new();
        drop(clock.sleep(Duration::from_secs(1)));
        let _kept = clock.sleep(Duration::from_secs(1));
        assert_eq!(clock.sleepers(), 1);
        let mut none = clock.sleep(Duration::ZERO);
        assert!(is_ready(&mut none));
    }

    #[tokio::test]
    async fn the_system_clock_moves_by_itself() {
        let clock = SystemClock::new();
        let before = clock.now();
        clock.sleep(Duration::from_millis(5)).await;
        assert!(clock.now() >= before + 4);
        assert!(clock.wall_ms() > 1_600_000_000_000);
    }
}
