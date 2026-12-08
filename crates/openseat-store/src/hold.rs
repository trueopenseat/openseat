//! What a Hub's hold on its database is timed and named by (stage 5,
//! C56): the clock of the lease's local deadline, and this process's
//! identity.

use std::sync::OnceLock;
use std::time::Duration;

/// The time on the clock that the lease's local deadline is counted by:
/// it does not step, and it goes on while the host sleeps, so that a
/// deadline counted by it is never later than the server's expiry (C56).
pub fn lease_clock() -> Duration {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    Duration::new(
        u64::try_from(now.tv_sec).unwrap_or(0),
        u32::try_from(now.tv_nsec).unwrap_or(0),
    )
}

/// A random identity made once per process (C56): the `hub` lease and
/// every connection of the process name it, so that two processes with
/// the same pid and host name are never taken for one another.
pub fn process_identity() -> &'static str {
    static IDENTITY: OnceLock<String> = OnceLock::new();
    IDENTITY.get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
}

/// How the `hub` lease is held (C44, C56).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseTiming {
    /// How long the server keeps the lease without a renewal.
    pub ttl: Duration,
    /// How long after a renewal was sent the store still sends writes:
    /// shorter than `ttl`, so that no write is sent once the server may
    /// have let another holder in.
    pub writes_for: Duration,
    /// The longest one renewal may wait for its answer; one cut off drops
    /// its connection.
    pub answer_within: Duration,
}

/// How long after a heartbeat that succeeded was sent a member's hold
/// still sends writes (C96): shorter than the node timeout, so that no
/// write is sent once a janitor may have declared the member gone.
pub const MEMBER_WRITES_FOR: Duration = Duration::from_secs(20);

/// The statement timeout of a heartbeat sent through a hold.
pub const MEMBER_BEAT_LIMIT: Duration = Duration::from_secs(5);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lease_clock_goes_forward() {
        let a = lease_clock();
        std::thread::sleep(Duration::from_millis(5));
        assert!(lease_clock() > a);
    }

    #[test]
    fn the_identity_is_one_per_process() {
        assert_eq!(process_identity(), process_identity());
        assert_eq!(process_identity().len(), 32);
    }
}
