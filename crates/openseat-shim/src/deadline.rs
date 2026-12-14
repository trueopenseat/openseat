//! A run's deadline, held as what is left on a clock that counts through a
//! suspension (stage 6, C36).
//!
//! The Hub and the agent run on different machines, so no time is shared
//! between them. The Hub confirms a run ([`RelativeDeadline::confirm`]
//! with `grace`, from the message `confirm_run`) and the agent's deadline
//! becomes *now plus the grace*, on the agent's own clock: `CLOCK_BOOTTIME`,
//! which counts from boot and goes on while the machine is suspended
//! ([`Boottime`]). A confirmation that comes later moves the deadline on
//! from then; one that never comes lets it pass. What is held is the time
//! to wait, never a time of day of the Hub's, so a clock that jumps on
//! either side changes nothing.
//!
//! When the deadline passes ([`RelativeDeadline::wait_expired`] returns),
//! the agent tells the launcher to stop the workload (the `stop` message on
//! their socket, C53) and writes the mark `deadline` ([`write_mark`]) in
//! its own directory, where the application cannot write.
//!
//! The clock is a trait so that the tests count on a clock of their own.

use rustix::fs::{AtFlags, Mode, OFlags};
use std::os::fd::BorrowedFd;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// A clock that only moves forward.
pub trait Clock: Send + Sync {
    /// The time since the clock's start.
    fn now(&self) -> Duration;
}

/// `CLOCK_BOOTTIME`: counts from boot and through a suspension.
#[derive(Clone, Copy, Debug, Default)]
pub struct Boottime;

impl Clock for Boottime {
    fn now(&self) -> Duration {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        Duration::new(
            u64::try_from(t.tv_sec).unwrap_or(0),
            u32::try_from(t.tv_nsec).unwrap_or(0),
        )
    }
}

/// The longest grace a confirmation may ask for: ten years, as a deadline
/// of the shim.
pub const MAX_GRACE: Duration = Duration::from_secs(10 * 365 * 24 * 3600);

/// How often [`RelativeDeadline::wait_expired`] looks at its clock and at
/// the flag that ends the wait, at most: a suspension of the machine, which
/// a sleep does not count, is seen within it.
pub const WAIT_SLICE: Duration = Duration::from_millis(250);

/// The deadline of a run, from its last accepted confirmation.
pub struct RelativeDeadline<C: Clock = Boottime> {
    clock: C,
    /// The clock's reading at which the run is over; `None` until the
    /// first confirmation (a run with no confirmation has none).
    at: Mutex<Option<Duration>>,
}

impl RelativeDeadline<Boottime> {
    /// A deadline on `CLOCK_BOOTTIME`, with no confirmation yet.
    pub fn new() -> Self {
        RelativeDeadline::with_clock(Boottime)
    }
}

impl Default for RelativeDeadline<Boottime> {
    fn default() -> Self {
        RelativeDeadline::new()
    }
}

impl<C: Clock> RelativeDeadline<C> {
    pub fn with_clock(clock: C) -> Self {
        RelativeDeadline {
            clock,
            at: Mutex::new(None),
        }
    }

    fn at(&self) -> std::sync::MutexGuard<'_, Option<Duration>> {
        self.at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Accepts a confirmation: the deadline is now plus `grace` (at most
    /// [`MAX_GRACE`]), whatever it was. Returns the time left, which is
    /// `grace` as it was taken.
    pub fn confirm(&self, grace: Duration) -> Duration {
        let grace = grace.min(MAX_GRACE);
        *self.at() = Some(self.clock.now().saturating_add(grace));
        grace
    }

    /// The time left: `None` while no confirmation has been accepted,
    /// zero once the deadline has passed.
    pub fn left(&self) -> Option<Duration> {
        let at = (*self.at())?;
        Some(at.saturating_sub(self.clock.now()))
    }

    /// Whether a confirmation was accepted and its time has passed.
    pub fn expired(&self) -> bool {
        self.left() == Some(Duration::ZERO)
    }

    /// Waits until the deadline has passed, and returns `true`; returns
    /// `false` as soon as `cancel` is set. A confirmation that arrives
    /// while it waits moves the end. With no confirmation yet it waits for
    /// one.
    pub fn wait_expired(&self, cancel: &AtomicBool) -> bool {
        loop {
            if cancel.load(Ordering::SeqCst) {
                return false;
            }
            match self.left() {
                Some(left) if left.is_zero() => return true,
                Some(left) => std::thread::sleep(left.min(WAIT_SLICE)),
                None => std::thread::sleep(WAIT_SLICE),
            }
        }
    }
}

/// The name of the mark that says a deadline ended the run (C36).
pub const MARK_NAME: &str = "deadline";

/// Writes the mark `deadline` into the directory `dir` (the agent's own
/// directory, which the application's container does not mount), whole
/// and synced. A mark that is there already is left as it is, and a link
/// at its name is never followed: `Ok(false)` says it was there.
pub fn write_mark(dir: BorrowedFd<'_>, name: &str) -> std::io::Result<bool> {
    use std::io::Write;
    let fd = match rustix::fs::openat(
        dir,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::EXIST) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let mut file = std::fs::File::from(fd);
    file.write_all(b"deadline\n")?;
    file.sync_all()?;
    // The name itself reaches the disk with the directory.
    rustix::fs::fsync(dir)?;
    Ok(true)
}

/// Whether the mark is there as a regular file (a link or anything else at
/// its name is not a mark). For the reader of the agent's directory.
pub fn mark_is_set(dir: BorrowedFd<'_>, name: &str) -> bool {
    rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .map(|stat| rustix::fs::FileType::from_raw_mode(stat.st_mode).is_file())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    /// A clock the test moves by hand, in milliseconds.
    #[derive(Clone, Default)]
    struct Hand(Arc<AtomicU64>);

    impl Hand {
        fn move_by(&self, ms: u64) {
            self.0.fetch_add(ms, Ordering::SeqCst);
        }
    }

    impl Clock for Hand {
        fn now(&self) -> Duration {
            Duration::from_millis(self.0.load(Ordering::SeqCst))
        }
    }

    #[test]
    fn there_is_no_deadline_until_the_first_confirmation() {
        let hand = Hand::default();
        let d = RelativeDeadline::with_clock(hand.clone());
        assert_eq!(d.left(), None);
        hand.move_by(1_000_000);
        assert!(!d.expired());
    }

    #[test]
    fn a_confirmation_sets_now_plus_the_grace_and_the_last_one_counts() {
        let hand = Hand::default();
        let d = RelativeDeadline::with_clock(hand.clone());
        hand.move_by(5_000);
        d.confirm(Duration::from_secs(60));
        hand.move_by(50_000);
        assert_eq!(d.left(), Some(Duration::from_secs(10)));
        // A later confirmation counts from then, not from the first.
        d.confirm(Duration::from_secs(60));
        hand.move_by(59_999);
        assert!(!d.expired());
        hand.move_by(1);
        assert!(d.expired());
        assert_eq!(d.left(), Some(Duration::ZERO));
    }

    #[test]
    fn a_shorter_confirmation_also_moves_the_deadline_in() {
        let hand = Hand::default();
        let d = RelativeDeadline::with_clock(hand.clone());
        d.confirm(Duration::from_secs(600));
        d.confirm(Duration::from_secs(5));
        assert_eq!(d.left(), Some(Duration::from_secs(5)));
    }

    #[test]
    fn an_unreasonable_grace_is_cut() {
        let d = RelativeDeadline::with_clock(Hand::default());
        assert_eq!(d.confirm(Duration::MAX), MAX_GRACE);
        assert_eq!(d.left(), Some(MAX_GRACE));
    }

    #[test]
    fn the_wait_ends_at_the_deadline_and_on_a_cancel() {
        // On the real clock: boottime does move.
        let d = Arc::new(RelativeDeadline::new());
        d.confirm(Duration::from_millis(300));
        let cancel = AtomicBool::new(false);
        let started = std::time::Instant::now();
        assert!(d.wait_expired(&cancel));
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert!(d.expired());

        let waiting = Arc::new(RelativeDeadline::new());
        waiting.confirm(Duration::from_secs(3600));
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = {
            let (waiting, cancel) = (Arc::clone(&waiting), Arc::clone(&cancel));
            std::thread::spawn(move || waiting.wait_expired(&cancel))
        };
        std::thread::sleep(Duration::from_millis(100));
        cancel.store(true, Ordering::SeqCst);
        assert!(!handle.join().unwrap());
    }

    #[test]
    fn a_confirmation_during_the_wait_moves_the_end() {
        let d = Arc::new(RelativeDeadline::new());
        d.confirm(Duration::from_millis(400));
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = {
            let (d, cancel) = (Arc::clone(&d), Arc::clone(&cancel));
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                d.wait_expired(&cancel);
                started.elapsed()
            })
        };
        std::thread::sleep(Duration::from_millis(200));
        d.confirm(Duration::from_millis(600));
        let waited = handle.join().unwrap();
        assert!(
            waited >= Duration::from_millis(700),
            "the end did not move: {waited:?}"
        );
    }

    #[test]
    fn the_boottime_clock_moves_forward() {
        let a = Boottime.now();
        std::thread::sleep(Duration::from_millis(20));
        assert!(Boottime.now() > a);
        assert!(a > Duration::ZERO);
    }

    #[test]
    fn the_mark_is_written_once_and_a_link_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let fd = rustix::fs::open(
            dir.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        assert!(!mark_is_set(fd.as_fd(), MARK_NAME));
        assert!(write_mark(fd.as_fd(), MARK_NAME).unwrap());
        assert!(mark_is_set(fd.as_fd(), MARK_NAME));
        assert!(!write_mark(fd.as_fd(), MARK_NAME).unwrap());
        // A link planted at the name is not a mark and is not written through.
        std::os::unix::fs::symlink("/nonexistent/target", dir.path().join("linked")).unwrap();
        assert!(!mark_is_set(fd.as_fd(), "linked"));
        assert!(!write_mark(fd.as_fd(), "linked").unwrap());
        assert!(!std::path::Path::new("/nonexistent/target").exists());
    }
}
