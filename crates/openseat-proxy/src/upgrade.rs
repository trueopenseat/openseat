//! WebSocket pass-through: recognising the upgrade, copying in both
//! directions, pings, and telling the dispatcher that the slot is in use.
//!
//! The proxy does not read the application's messages. It follows the
//! frame boundaries of the stream towards the client only so that it can
//! put a ping between two frames. A client that is still there answers
//! with a pong; a client from which nothing at all arrives for
//! `idle_timeout` is taken to be gone and the connection is closed, which
//! frees its slot.

use crate::slots::Slot;
use http::header::{CONNECTION, UPGRADE};
use http::{HeaderMap, Method};
use openseat_types::id::AddressId;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::time::{Instant, MissedTickBehavior};

/// A ping without a payload, as a server sends it: not masked.
const PING: [u8; 2] = [0x89, 0x00];

/// How often, at most, the dispatcher is told about traffic.
const ACTIVITY_EVERY: Duration = Duration::from_secs(1);

/// Whether a request asks for a WebSocket: a `GET` whose `Connection`
/// names `upgrade` and whose `Upgrade` is `websocket`.
pub fn is_websocket(method: &Method, headers: &HeaderMap) -> bool {
    let has_token = |name, token: &str| {
        headers
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|item| item.trim().eq_ignore_ascii_case(token))
    };
    *method == Method::GET && has_token(CONNECTION, "upgrade") && has_token(UPGRADE, "websocket")
}

/// Follows WebSocket frames in a byte stream, to know when the stream is
/// between two frames.
#[derive(Debug, Default)]
pub(crate) struct FrameTracker {
    head: [u8; 14],
    /// Bytes of the current frame's header seen so far.
    have: usize,
    /// Bytes of the current frame's payload still to come.
    payload: u64,
}

impl FrameTracker {
    pub fn at_boundary(&self) -> bool {
        self.have == 0 && self.payload == 0
    }

    /// The length of the header that is being read, as far as it is known.
    fn header_len(&self) -> usize {
        if self.have < 2 {
            return 2;
        }
        let extended = match self.head[1] & 0x7f {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        let mask = if self.head[1] & 0x80 != 0 { 4 } else { 0 };
        2 + extended + mask
    }

    pub fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.payload > 0 {
                let take = self.payload.min(data.len() as u64);
                self.payload -= take;
                data = &data[take as usize..];
                continue;
            }
            let take = (self.header_len() - self.have).min(data.len());
            self.head[self.have..self.have + take].copy_from_slice(&data[..take]);
            self.have += take;
            data = &data[take..];
            if self.have >= 2 && self.have == self.header_len() {
                self.payload = match self.head[1] & 0x7f {
                    126 => u64::from(u16::from_be_bytes([self.head[2], self.head[3]])),
                    127 => {
                        let mut length = [0u8; 8];
                        length.copy_from_slice(&self.head[2..10]);
                        u64::from_be_bytes(length)
                    }
                    short => u64::from(short),
                };
                self.have = 0;
            }
        }
    }
}

/// The timing of an open WebSocket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebSocketOptions {
    /// How often the proxy pings the client.
    pub ping_interval: Duration,
    /// After this long without a byte from the client the connection is
    /// closed. More than one ping interval, so that a pong can arrive.
    pub idle_timeout: Duration,
}

impl Default for WebSocketOptions {
    fn default() -> Self {
        Self {
            ping_interval: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(90),
        }
    }
}

/// Tells the dispatcher about traffic, not more often than it can use.
struct Activity<'a> {
    slot: &'a dyn Slot,
    last: Mutex<Instant>,
}

impl Activity<'_> {
    fn seen(&self) {
        let now = Instant::now();
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if now.duration_since(*last) >= ACTIVITY_EVERY {
            *last = now;
            drop(last);
            self.slot.activity();
        }
    }
}

/// One address's signal to close.
#[derive(Default)]
pub(crate) struct Closer {
    closed: AtomicBool,
    notify: Notify,
}

impl Closer {
    /// Returns once the address was closed, also when that happened
    /// before the call.
    pub(crate) async fn closed(&self) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        // Registered before the flag is read: a close in between is seen
        // by one of the two.
        notified.as_mut().enable();
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

/// How many removed addresses are remembered. An upgrade can be under
/// way for a few seconds at most, so only the latest removals matter.
const REMEMBERED: usize = 4096;

#[derive(Default)]
struct Open {
    watched: HashMap<AddressId, Arc<Closer>>,
    /// Addresses that were closed, oldest first. An address's id is never
    /// used again, so a closed address stays closed, unless it is opened
    /// again with [`OpenAddresses::reopen`].
    closed: std::collections::VecDeque<AddressId>,
    /// The same addresses, to look one up without reading the queue.
    closed_set: std::collections::HashSet<AddressId>,
}

/// The addresses that have WebSockets open, so that removing an alias or
/// a domain can close them: a connection that was opened through an
/// address does not outlive it. The hub creates one, gives it to the proxy
/// and calls [`OpenAddresses::close`] when an address is removed, and when
/// a space's addresses on the content host stop serving because its first
/// custom domain was attached in `host` mode.
///
/// Only WebSockets are closed. An ordinary response that is still being
/// sent through a removed alias ends by itself, at the latest when the
/// space's `request_timeout` has passed.
#[derive(Default)]
pub struct OpenAddresses(Mutex<Open>);

impl OpenAddresses {
    /// Closes every WebSocket that is open through this address, and
    /// every one that is still being opened through it: a request that
    /// found the address before it was removed and gets its `101` after
    /// this call is given a closer that is closed already.
    pub fn close(&self, address: AddressId) {
        let closer = {
            let mut open = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if open.closed_set.insert(address) {
                if open.closed.len() >= REMEMBERED
                    && let Some(oldest) = open.closed.pop_front()
                {
                    open.closed_set.remove(&oldest);
                }
                open.closed.push_back(address);
            }
            open.watched.remove(&address)
        };
        if let Some(closer) = closer {
            closer.closed.store(true, Ordering::SeqCst);
            closer.notify.notify_waiters();
        }
    }

    pub(crate) fn watch(&self, address: AddressId) -> Arc<Closer> {
        let mut open = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if open.closed_set.contains(&address) {
            // Closed before the WebSocket was open: it ends at once.
            return Arc::new(Closer {
                closed: AtomicBool::new(true),
                notify: Notify::new(),
            });
        }
        Arc::clone(open.watched.entry(address).or_default())
    }

    /// Lets WebSockets opened through an address from now on stay open:
    /// for an address that was closed while it was not served, such as the
    /// content-host addresses of a space with a custom domain in `host`
    /// mode, and that is served again.
    pub fn reopen(&self, address: AddressId) {
        let mut open = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if open.closed_set.remove(&address) {
            open.closed.retain(|closed| *closed != address);
        }
    }

    /// Forgets an address nothing is open through any more.
    pub(crate) fn done(&self, address: AddressId, closer: Arc<Closer>) {
        let mut open = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Two holders are left: this call's and the map's.
        if Arc::strong_count(&closer) == 2
            && open
                .watched
                .get(&address)
                .is_some_and(|kept| Arc::ptr_eq(kept, &closer))
        {
            open.watched.remove(&address);
        }
    }
}

/// Copies between the client and the instance until either side closes or
/// the client goes silent. The slot is in use for as long as this runs.
pub(crate) async fn pump<C, U>(client: C, upstream: U, slot: &dyn Slot, options: WebSocketOptions)
where
    C: AsyncRead + AsyncWrite,
    U: AsyncRead + AsyncWrite,
{
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut upstream_read, mut upstream_write) = tokio::io::split(upstream);
    slot.activity();
    let activity = Activity {
        slot,
        last: Mutex::new(Instant::now()),
    };
    let heard = Mutex::new(Instant::now());

    let to_instance = async {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match client_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    *heard.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
                    activity.seen();
                    if upstream_write.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = upstream_write.shutdown().await;
    };

    let to_client = async {
        let mut buf = vec![0u8; 16 * 1024];
        let mut frames = FrameTracker::default();
        let mut ping_due = false;
        let mut ticker = tokio::time::interval_at(
            Instant::now() + options.ping_interval,
            options.ping_interval,
        );
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                read = upstream_read.read(&mut buf) => match read {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        frames.feed(&buf[..n]);
                        activity.seen();
                        if client_write.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                },
                _ = ticker.tick() => {
                    let silent = heard.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
                    if silent >= options.idle_timeout {
                        break;
                    }
                    ping_due = true;
                }
            }
            // A ping may only stand between two frames of the application.
            if ping_due && frames.at_boundary() {
                ping_due = false;
                if client_write.write_all(&PING).await.is_err() {
                    break;
                }
            }
        }
        let _ = client_write.shutdown().await;
    };

    tokio::select! {
        () = to_instance => {}
        () = to_client => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn request(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn a_websocket_upgrade_is_recognised_whatever_its_case() {
        let headers = request(&[
            ("connection", "keep-alive, Upgrade"),
            ("upgrade", "WebSocket"),
        ]);
        assert!(is_websocket(&Method::GET, &headers));
        assert!(!is_websocket(&Method::POST, &headers));
        assert!(!is_websocket(
            &Method::GET,
            &request(&[("connection", "upgrade"), ("upgrade", "h2c")])
        ));
        assert!(!is_websocket(
            &Method::GET,
            &request(&[("upgrade", "websocket")])
        ));
        assert!(!is_websocket(
            &Method::GET,
            &request(&[("connection", "upgrade")])
        ));
    }

    fn frame(length: usize, masked: bool) -> Vec<u8> {
        let mask_bit = if masked { 0x80 } else { 0 };
        let mut out = vec![0x82];
        if length < 126 {
            out.push(mask_bit | length as u8);
        } else if length < 65536 {
            out.push(mask_bit | 126);
            out.extend_from_slice(&(length as u16).to_be_bytes());
        } else {
            out.push(mask_bit | 127);
            out.extend_from_slice(&(length as u64).to_be_bytes());
        }
        if masked {
            out.extend_from_slice(&[1, 2, 3, 4]);
        }
        out.extend(std::iter::repeat_n(0x89, length));
        out
    }

    #[test]
    fn the_tracker_is_at_a_boundary_only_between_frames() {
        for (length, masked) in [
            (0, false),
            (5, false),
            (125, true),
            (126, false),
            (300, true),
            (70000, false),
        ] {
            let bytes = frame(length, masked);
            // Byte by byte: never at a boundary inside the frame, even
            // though the payload is full of bytes that look like pings.
            let mut tracker = FrameTracker::default();
            assert!(tracker.at_boundary());
            for (i, byte) in bytes.iter().enumerate() {
                tracker.feed(std::slice::from_ref(byte));
                assert_eq!(
                    tracker.at_boundary(),
                    i + 1 == bytes.len(),
                    "{length} at {i}"
                );
            }
        }
    }

    #[test]
    fn the_tracker_follows_several_frames_in_one_read() {
        let mut bytes = frame(3, false);
        bytes.extend(frame(200, false));
        bytes.extend(frame(0, false));
        let mut tracker = FrameTracker::default();
        tracker.feed(&bytes);
        assert!(tracker.at_boundary());
        let half = frame(10, false);
        tracker.feed(&half[..5]);
        assert!(!tracker.at_boundary());
        tracker.feed(&half[5..]);
        assert!(tracker.at_boundary());
    }
}

#[cfg(test)]
mod open_addresses_tests {
    use super::*;
    use std::time::Duration;

    fn address() -> AddressId {
        AddressId::new()
    }

    async fn is_closed(closer: &Closer) -> bool {
        tokio::time::timeout(Duration::from_millis(50), closer.closed())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_websocket_that_opens_after_its_alias_was_removed_is_closed_at_once() {
        let open = OpenAddresses::default();
        let (removed, kept) = (address(), address());
        // The request found its route, the alias is removed, and only
        // then does the instance answer `101`.
        open.close(removed);
        let late = open.watch(removed);
        assert!(is_closed(&late).await);
        // Every later one through that address too; another address is
        // untouched.
        assert!(is_closed(&open.watch(removed)).await);
        let other = open.watch(kept);
        assert!(!is_closed(&other).await);
        // Nothing of the removed address is kept among the watched.
        open.done(removed, late);
        assert!(!open.0.lock().unwrap().watched.contains_key(&removed));
    }

    #[tokio::test]
    async fn a_websocket_that_is_open_when_its_alias_is_removed_is_closed_then() {
        let open = OpenAddresses::default();
        let alias = address();
        let first = open.watch(alias);
        let second = open.watch(alias);
        assert!(!is_closed(&first).await);
        open.close(alias);
        assert!(is_closed(&first).await && is_closed(&second).await);
        // Closing twice is harmless and remembered once.
        open.close(alias);
        assert_eq!(open.0.lock().unwrap().closed.len(), 1);
    }

    #[test]
    fn the_removed_addresses_that_are_remembered_are_bounded() {
        let open = OpenAddresses::default();
        let first = address();
        open.close(first);
        for _ in 0..REMEMBERED {
            open.close(address());
        }
        let inner = open.0.lock().unwrap();
        assert_eq!(inner.closed.len(), REMEMBERED);
        assert!(!inner.closed.contains(&first));
        // The set holds what the queue holds.
        assert_eq!(inner.closed_set.len(), REMEMBERED);
        assert!(!inner.closed_set.contains(&first));
        assert!(inner.closed.iter().all(|id| inner.closed_set.contains(id)));
    }
}
