//! Bounds on uploads of bundles, the same for both kinds: bundles of this
//! Hub (`POST /spaces/{name}/bundles`) and archives in another program's
//! format (`POST /spaces/{name}/foreign-bundles`).
//!
//! Each upload in progress holds a thread that unpacks or checks the
//! archive as it arrives, so the uploads are bounded by the operator's
//! `[limits]`: `uploads_per_user` of one user and `concurrent_uploads` in
//! all at once, each kind with places of its own so that many uploads of
//! one kind never refuse the other. A place is held until the thread has
//! ended, not only until the answer. An upload takes at most
//! `upload_time`, sends some bytes in its first minute and at least
//! `upload_min_per_minute` in every minute after; a slower one is ended
//! with `408 request.timeout`, and what arrived is removed. The time the
//! Hub itself takes with the bytes (waiting on the thread that unpacks
//! them) is not counted against the pace.
//!
//! A refusal does not read the rest of the body: the listener closes the
//! connection politely (it stops sending, then reads and drops what the
//! client still sends, for a bounded time), so that a client which sends
//! its whole body before it reads gets the answer and not a reset.

use super::ApiError;
use axum::body::{Body, Bytes};
use http_body_util::BodyExt;
use openseat_types::config::LimitsConfig;
use openseat_types::id::UserId;
use openseat_types::{Error, ErrorCode};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// The window the least pace is counted in.
pub const WINDOW: Duration = Duration::from_secs(60);

/// The bounds of one kind of upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadLimits {
    /// Uploads of one user at once.
    pub per_user: usize,
    /// Uploads of everyone at once.
    pub total: usize,
    /// The longest one upload may take.
    pub time: Duration,
    /// The least an upload sends in each window after the first.
    pub min_per_window: u64,
    /// [`WINDOW`], except in tests.
    pub window: Duration,
}

impl UploadLimits {
    /// The operator's limits.
    pub fn of(limits: &LimitsConfig) -> Self {
        Self {
            per_user: usize::try_from(limits.uploads_per_user).unwrap_or(usize::MAX),
            total: usize::try_from(limits.concurrent_uploads).unwrap_or(usize::MAX),
            time: limits.upload_time.as_std(),
            min_per_window: limits.upload_min_per_minute.as_bytes(),
            window: WINDOW,
        }
    }
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self::of(&LimitsConfig::default())
    }
}

/// The uploads of one kind in progress: of each user, and in all.
#[derive(Debug)]
pub struct Uploads {
    /// What is uploaded, for the messages: "bundles" or "archives".
    what: &'static str,
    limits: Mutex<UploadLimits>,
    open: Mutex<(HashMap<UserId, usize>, usize)>,
}

/// One upload in progress. Dropping it gives the place back.
#[derive(Debug)]
pub struct UploadSlot {
    uploads: Arc<Uploads>,
    user: UserId,
}

impl Uploads {
    pub fn new(what: &'static str, limits: UploadLimits) -> Self {
        Self {
            what,
            limits: Mutex::new(limits),
            open: Mutex::new((HashMap::new(), 0)),
        }
    }

    /// The bounds that apply.
    pub fn limits(&self) -> UploadLimits {
        *self.limits.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replaces the bounds, for uploads that begin after. For tests, which
    /// cannot wait a minute for a window.
    #[doc(hidden)]
    pub fn set_limits(&self, limits: UploadLimits) {
        *self.limits.lock().unwrap_or_else(|e| e.into_inner()) = limits;
    }

    /// Takes a place for one more upload of `user`, or refuses with
    /// `auth.throttled`.
    pub fn open(self: &Arc<Self>, user: UserId) -> Result<UploadSlot, Error> {
        let limits = self.limits();
        let mut guard = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let (users, total) = &mut *guard;
        let count = users.get(&user).copied().unwrap_or(0);
        if count >= limits.per_user {
            return Err(Error::new(
                ErrorCode::AuthThrottled,
                format!(
                    "You are uploading {} {} already, which is the most one user may at once. \
                     Wait for them to end.",
                    limits.per_user, self.what
                ),
            ));
        }
        if *total >= limits.total {
            return Err(Error::new(
                ErrorCode::AuthThrottled,
                format!(
                    "The Hub is taking {} uploads of {} already, which is the most it takes at \
                     once. Try again in a minute.",
                    limits.total, self.what
                ),
            ));
        }
        *users.entry(user).or_insert(0) += 1;
        *total += 1;
        Ok(UploadSlot {
            uploads: Arc::clone(self),
            user,
        })
    }

    /// How many uploads `user` sends now, and how many there are in all.
    pub fn count(&self, user: UserId) -> (usize, usize) {
        let guard = self.open.lock().unwrap_or_else(|e| e.into_inner());
        (guard.0.get(&user).copied().unwrap_or(0), guard.1)
    }
}

impl Drop for UploadSlot {
    fn drop(&mut self) {
        let mut guard = self.uploads.open.lock().unwrap_or_else(|e| e.into_inner());
        let (users, total) = &mut *guard;
        *total = total.saturating_sub(1);
        if let Some(count) = users.get_mut(&self.user) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                users.remove(&self.user);
            }
        }
    }
}

/// Why an upload stopped before its end.
#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    /// Too slow: over its time, or under the least pace.
    Slow,
    /// The body broke off.
    Broken,
}

impl Stopped {
    /// The answer: `408 request.timeout`, or `request.invalid`.
    pub fn error(&self, limits: &UploadLimits) -> ApiError {
        match self {
            Stopped::Slow => Error::new(
                ErrorCode::RequestTimeout,
                format!(
                    "The upload was too slow: under {} bytes in a minute, or longer than {} \
                     minutes in all. Send it again. The operator sets these limits as \
                     limits.upload_min_per_minute and limits.upload_time.",
                    limits.min_per_window,
                    limits.time.as_secs().div_ceil(60)
                ),
            )
            .into(),
            Stopped::Broken => {
                super::invalid("The upload ended before the whole archive arrived; send it again.")
            }
        }
    }
}

/// Reads the body of an upload chunk by chunk, holding it to its time and
/// its least pace.
#[derive(Debug)]
pub struct Pace {
    limits: UploadLimits,
    deadline: Instant,
    window_end: Instant,
    /// What the current window needs, and what it got.
    need: u64,
    got: u64,
}

impl Pace {
    pub fn new(limits: UploadLimits) -> Self {
        let now = Instant::now();
        Self {
            limits,
            deadline: now + limits.time,
            window_end: now + limits.window,
            // The first window needs some bytes, as a client may take a
            // while to begin.
            need: 1,
            got: 0,
        }
    }

    /// Runs `work`, the Hub's own handling of bytes already received (as
    /// writing them to the thread that unpacks the archive), with the
    /// clock of the window stopped: the window's end moves forward by the
    /// time it took, so that only the time spent waiting on the body
    /// counts against the client. The upload's whole time still runs.
    pub async fn paused<F: std::future::Future>(&mut self, work: F) -> F::Output {
        let started = Instant::now();
        let output = work.await;
        self.window_end += started.elapsed();
        output
    }

    /// The next bytes of the body, or `None` at its end.
    pub async fn next(&mut self, body: &mut Body) -> Result<Option<Bytes>, Stopped> {
        loop {
            let now = Instant::now();
            if now >= self.deadline {
                return Err(Stopped::Slow);
            }
            while now >= self.window_end {
                if self.got < self.need {
                    return Err(Stopped::Slow);
                }
                self.got = 0;
                self.need = self.limits.min_per_window;
                self.window_end += self.limits.window;
            }
            let until = self.window_end.min(self.deadline);
            match tokio::time::timeout_at(until, body.frame()).await {
                Ok(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        self.got = self.got.saturating_add(data.len() as u64);
                        return Ok(Some(data));
                    }
                }
                Ok(Some(Err(_))) => return Err(Stopped::Broken),
                Ok(None) => return Ok(None),
                // The window or the time is over: judged above.
                Err(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(per_user: usize, total: usize) -> UploadLimits {
        UploadLimits {
            per_user,
            total,
            ..UploadLimits::default()
        }
    }

    #[test]
    fn the_defaults_are_the_operator_s() {
        let l = UploadLimits::default();
        assert_eq!((l.per_user, l.total), (2, 32));
        assert_eq!(l.time, Duration::from_secs(2 * 60 * 60));
        assert_eq!(l.min_per_window, 64 * 1024);
        assert_eq!(l.window, WINDOW);
    }

    #[test]
    fn a_user_has_their_share_at_once_and_everyone_the_total() {
        let uploads = Arc::new(Uploads::new("bundles", limits(2, 4)));
        let (u, v) = (UserId::new(), UserId::new());
        let a = uploads.open(u).unwrap();
        let _b = uploads.open(u).unwrap();
        let refused = uploads.open(u).unwrap_err();
        assert_eq!(refused.code, ErrorCode::AuthThrottled);
        assert!(refused.message.contains("2 bundles"), "{}", refused.message);
        drop(a);
        assert_eq!(uploads.count(u), (1, 1));
        let _c = uploads.open(u).unwrap();
        let _d = uploads.open(v).unwrap();
        let e = uploads.open(UserId::new()).unwrap();
        assert!(uploads.open(v).is_err(), "the Hub is full");
        drop(e);
        assert!(uploads.open(v).is_ok());
    }

    fn paced(window_ms: u64, time_ms: u64, min: u64) -> Pace {
        Pace::new(UploadLimits {
            time: Duration::from_millis(time_ms),
            min_per_window: min,
            window: Duration::from_millis(window_ms),
            ..UploadLimits::default()
        })
    }

    /// A body that sends `size` bytes every `every`, `times` times.
    fn trickle(size: usize, every: Duration, times: usize) -> Body {
        let chunks = futures_util::stream::unfold(0, move |n| async move {
            if n == times {
                return None;
            }
            tokio::time::sleep(every).await;
            Some((Ok::<_, std::io::Error>(vec![7u8; size]), n + 1))
        });
        Body::from_stream(chunks)
    }

    async fn read_all(pace: &mut Pace, body: &mut Body) -> Result<u64, Stopped> {
        let mut read = 0;
        while let Some(data) = pace.next(body).await? {
            read += data.len() as u64;
        }
        Ok(read)
    }

    #[tokio::test]
    async fn an_upload_at_a_good_pace_is_read_to_its_end() {
        let mut pace = paced(200, 10_000, 1000);
        let mut body = trickle(400, Duration::from_millis(50), 12);
        assert_eq!(read_all(&mut pace, &mut body).await, Ok(4800));
    }

    #[tokio::test]
    async fn a_byte_now_and_then_does_not_keep_an_upload_alive() {
        // Never idle for a whole window, but under the least in each one
        // after the first: an idle limit alone would let it go on.
        let mut pace = paced(200, 10_000, 1000);
        let mut body = trickle(1, Duration::from_millis(50), 1000);
        let started = std::time::Instant::now();
        assert_eq!(read_all(&mut pace, &mut body).await, Err(Stopped::Slow));
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(400) && took < Duration::from_secs(3),
            "{took:?}"
        );
    }

    #[tokio::test]
    async fn the_first_window_needs_some_bytes_and_a_stall_is_ended() {
        let mut pace = paced(200, 10_000, 1000);
        let mut stalled = Body::from_stream(futures_util::stream::pending::<
            Result<Vec<u8>, std::io::Error>,
        >());
        assert_eq!(read_all(&mut pace, &mut stalled).await, Err(Stopped::Slow));
        // One byte in the first window is enough for it.
        let mut pace = paced(200, 10_000, 1000);
        let mut body = trickle(1, Duration::from_millis(100), 1);
        assert_eq!(read_all(&mut pace, &mut body).await, Ok(1));
    }

    #[tokio::test]
    async fn an_upload_is_ended_at_its_time_whatever_its_pace() {
        let mut pace = paced(100, 600, 10);
        let mut body = trickle(1000, Duration::from_millis(20), 10_000);
        let started = std::time::Instant::now();
        assert_eq!(read_all(&mut pace, &mut body).await, Err(Stopped::Slow));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn time_spent_writing_does_not_count_against_a_fast_client() {
        // A client that sends 400 bytes every 10 ms is fast; a writer that
        // takes 150 ms a chunk is slow. With the writing counted, a window
        // of 200 ms would see little more than one chunk, under the least
        // of 1000 bytes.
        let slow_write = || tokio::time::sleep(Duration::from_millis(150));
        let mut pace = paced(200, 60_000, 1000);
        let mut body = trickle(400, Duration::from_millis(10), 10);
        let mut read = 0;
        loop {
            match pace.next(&mut body).await {
                Ok(Some(data)) => {
                    read += data.len();
                    pace.paused(slow_write()).await;
                }
                Ok(None) => break,
                Err(e) => panic!("ended after {read} bytes: {e:?}"),
            }
        }
        assert_eq!(read, 4000);
        // The same writer without the clock stopped ends the upload: the
        // test above would fail without `paused`.
        let mut pace = paced(200, 60_000, 1000);
        let mut body = trickle(400, Duration::from_millis(10), 10);
        let mut ended = None;
        loop {
            match pace.next(&mut body).await {
                Ok(Some(_)) => slow_write().await,
                Ok(None) => break,
                Err(e) => {
                    ended = Some(e);
                    break;
                }
            }
        }
        assert_eq!(ended, Some(Stopped::Slow));
    }

    #[tokio::test]
    async fn a_broken_body_is_told_apart() {
        let chunks =
            futures_util::stream::iter([Ok(vec![1u8; 10]), Err(std::io::Error::other("cut"))]);
        let mut body = Body::from_stream(chunks);
        let mut pace = paced(200, 10_000, 1);
        assert_eq!(read_all(&mut pace, &mut body).await, Err(Stopped::Broken));
    }
}
