//! When and how the answer is written (C13, §2.6 of the design).
//!
//! The moment the whole request was read is noted. A refusal, before or
//! after PAM, is written 4 seconds after it (`REFUSAL_AFTER`); an
//! acceptance no sooner than half a second after it. `pam_unix` keeps its
//! own failure delay of about 2 seconds, which Linux-PAM varies by a
//! quarter (measured up to 2.7 seconds); without a fixed time the answer's
//! time would say which accounts exist. A PAM call that takes longer is
//! answered when it ends: the time then says that PAM was slow, not which
//! account exists. On a loaded host that can happen for real accounts
//! only, so a refusal written late is logged, with by how much.
//!
//! A watchdog sends `SIGKILL` to the process 20 seconds after the request
//! was read, whatever PAM is doing: a module that hangs cannot be stopped
//! from inside. Not `abort`, which runs handlers and may write a core. The
//! unit's `RuntimeMaxSec=25s` and `KillMode=control-group` end what
//! remains, the children of such a module included.

use openseat_types::pam_protocol::{Answer, encode_answer, limits};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// When a refusal is written, after the request was read. The tests and
/// the host tests measure against this constant.
pub const REFUSAL_AFTER: Duration = Duration::from_secs(4);

/// How late a refusal may be written before the delay is logged: sleeping
/// and waking take a few milliseconds.
pub const LATE_TOLERANCE: Duration = Duration::from_millis(50);

/// The times of one connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// How long the caller has to send its whole request.
    pub read: Duration,
    /// When a refusal is written, after the request was read.
    pub refusal: Duration,
    /// The earliest an acceptance is written, after the request was read.
    pub acceptance: Duration,
    /// How long the caller has to take the answer.
    pub write: Duration,
    /// When the process is killed, after the request was read. `None` in
    /// the tests that serve in their own process.
    pub watchdog: Option<Duration>,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            read: limits::READ_REQUEST,
            refusal: REFUSAL_AFTER,
            acceptance: Duration::from_millis(500),
            write: Duration::from_secs(5),
            watchdog: Some(Duration::from_secs(20)),
        }
    }
}

/// Starts the watchdog: a thread that kills this process at `at`.
pub fn start_watchdog(at: Instant) {
    let spawned = std::thread::Builder::new()
        .name("watchdog".to_owned())
        .spawn(move || {
            loop {
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left);
            }
            let me = rustix::process::getpid();
            let _ = rustix::process::kill_process(me, rustix::process::Signal::KILL);
            // Not reached: SIGKILL cannot be caught.
            std::process::exit(1);
        });
    if spawned.is_err() {
        // Without a watchdog the program must not go on: nothing would
        // stop a module that hangs but the unit's limit.
        std::process::exit(1);
    }
}

/// Sleeps until `at`.
pub fn wait_until(at: Instant) {
    loop {
        let left = at.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left);
    }
}

/// Writes an answer, not before `not_before`. A caller that went away
/// gets nothing; the attempt was logged. Returns how long after
/// `not_before` the writing began.
pub fn respond(
    stream: &mut UnixStream,
    answer: &Answer,
    not_before: Instant,
    timing: &Timing,
) -> Result<Duration, String> {
    let bytes = encode_answer(answer).map_err(|e| format!("the answer cannot be written: {e}"))?;
    wait_until(not_before);
    let late = Instant::now().saturating_duration_since(not_before);
    stream
        .set_write_timeout(Some(timing.write))
        .and_then(|()| stream.write_all(&bytes))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("the answer was not taken: {e}"))?;
    Ok(late)
}
