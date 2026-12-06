//! The Hub socket (stage 2b, milestone 2b.3; core §18).
//!
//! Each unit of a space, an instance or a run, has a Unix socket of its
//! own in a directory of its own (`Layout::hub_socket_dir`). The Hub binds
//! it before the unit starts, binds it again in the same directory when it
//! adopts the unit after a restart, and lets it go when the unit ends. A
//! connection is served only if its peer's user is the space's user
//! (S2B-24); the socket therefore identifies the space, not the unit.
//!
//! The Hub answers HTTP/1.1 with JSON bodies of at most 16 KiB, and counts
//! requests per socket and again per space (S2B-25). A connection serves
//! one request, which must arrive whole within a deadline; the connections
//! open at once are capped per socket and per space, so that the code of a
//! space cannot use up the Hub's file descriptors.

mod backend;
mod requests;

pub use backend::SocketBackend;
pub use requests::UNKNOWN_INTEGRATION;

use crate::state::App;
use bytes::Bytes;
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use openseat_exec::HubSocketPlace;
use openseat_types::api::ErrorBody;
use openseat_types::api::hub_socket::{
    CONNECTION_SECONDS, MAX_BODY, MAX_CONNECTIONS, MAX_SPACE_CONNECTIONS, RATE_BURST,
    RATE_PER_SECOND, REQUEST_SECONDS, SPACE_RATE_FACTOR,
};
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::paths::HUB_SOCKET_NAME;
use openseat_types::{Error, ErrorCode};
use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::net::UnixListener;
use tokio::task::JoinHandle;

/// How long the accept loop waits after a failed accept at first, and at
/// most; and how often it logs that accepting fails.
const ACCEPT_BACKOFF_FIRST: Duration = Duration::from_millis(100);
const ACCEPT_BACKOFF_MOST: Duration = Duration::from_secs(5);
const ACCEPT_LOG_EVERY: Duration = Duration::from_secs(60);

/// The limits of the connections on the Hub sockets.
#[derive(Clone, Copy, Debug)]
pub struct SocketLimits {
    /// From the connection to the end of the request's body.
    pub request: Duration,
    /// From the connection to the end of the answer.
    pub connection: Duration,
    /// Connections open at once on one socket.
    pub per_socket: usize,
    /// Connections open at once on all the sockets of one space.
    pub per_space: usize,
    /// Connections open at once on all the Hub sockets together
    /// (`limits.hub_socket_connections`), so that the spaces together
    /// cannot use up the Hub's file descriptors.
    pub total: usize,
}

impl Default for SocketLimits {
    fn default() -> Self {
        Self {
            request: Duration::from_secs(REQUEST_SECONDS),
            connection: Duration::from_secs(CONNECTION_SECONDS),
            per_socket: MAX_CONNECTIONS,
            per_space: MAX_SPACE_CONNECTIONS,
            total: 4096,
        }
    }
}

/// How often at most a socket logs that it refused a request for its
/// rate.
const RATE_LOG_EVERY: Duration = Duration::from_secs(1);

/// A token bucket: `rate` a second, at most `burst` at once.
#[derive(Debug)]
pub struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
    /// When a request's worth was last taken.
    taken: Option<Instant>,
}

/// What a bucket held when it refused a request, for the log.
#[derive(Clone, Copy, Debug)]
pub struct Empty {
    pub tokens: f64,
    /// Since a request's worth was last taken; `None` if never.
    pub since_last_take: Option<Duration>,
}

impl Bucket {
    pub fn new(rate: u32, burst: u32, now: Instant) -> Self {
        Self {
            rate: f64::from(rate),
            burst: f64::from(burst),
            tokens: f64::from(burst),
            last: now,
            taken: None,
        }
    }

    /// Takes one request's worth if there is one.
    pub fn take(&mut self, now: Instant) -> bool {
        self.try_take(now).is_ok()
    }

    /// Takes one request's worth if there is one, or says what the bucket
    /// held.
    pub fn try_take(&mut self, now: Instant) -> Result<(), Empty> {
        let passed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + passed * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            self.taken = Some(now);
            Ok(())
        } else {
            Err(Empty {
                tokens: self.tokens,
                since_last_take: self.taken.map(|t| now.saturating_duration_since(t)),
            })
        }
    }
}

/// The requests a socket admitted in the last second, and when it last
/// logged a refusal; for the log of a refusal.
#[derive(Debug, Default)]
struct Admissions {
    /// At most a second's worth: the burst and the rate.
    recent: std::collections::VecDeque<Instant>,
    logged: Option<Instant>,
    /// Refusals since the last line logged.
    refused: u64,
}

impl Admissions {
    fn forget_before(&mut self, now: Instant) {
        while self
            .recent
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= Duration::from_secs(1))
        {
            self.recent.pop_front();
        }
    }
}

/// Whether a connecting process may use a unit's socket: its user must be
/// the space's user. A peer whose credentials cannot be read is refused.
pub fn peer_allowed(peer_uid: Option<u32>, space_uid: u32) -> bool {
    peer_uid == Some(space_uid)
}

/// What a socket serves: one unit of one space.
pub struct UnitContext {
    pub instance: InstanceId,
    pub space: SpaceId,
    /// The version the unit runs.
    pub version: VersionId,
    /// The state of the space the unit was made from, for the owner's
    /// approval (B13); `None` where the Hub does not know it: for an
    /// instance, and for a unit adopted after a restart of the Hub.
    pub state: Option<String>,
    pub peer_uid: u32,
    bucket: Mutex<Bucket>,
    admissions: Mutex<Admissions>,
    /// Connections open on this socket.
    connections: AtomicUsize,
}

struct Bound {
    context: Arc<UnitContext>,
    accept: JoinHandle<()>,
}

/// The sockets of the units this Hub serves.
pub struct HubSockets {
    app: OnceLock<Weak<App>>,
    units: Mutex<HashMap<InstanceId, Bound>>,
    spaces: Mutex<HashMap<SpaceId, Bucket>>,
    /// Connections open on all the sockets of a space, and on all of them.
    open: Mutex<Open>,
    limits: SocketLimits,
}

/// The connections open, by space and in all.
#[derive(Default)]
struct Open {
    spaces: HashMap<SpaceId, usize>,
    total: usize,
}

/// A connection's place in the counts; given back when it closes.
struct Slot {
    sockets: Arc<HubSockets>,
    context: Arc<UnitContext>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = lock(&self.sockets.open);
        self.context.connections.fetch_sub(1, Ordering::SeqCst);
        open.total = open.total.saturating_sub(1);
        if let Some(n) = open.spaces.get_mut(&self.context.space) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                open.spaces.remove(&self.context.space);
            }
        }
    }
}

impl Default for HubSockets {
    fn default() -> Self {
        Self::new()
    }
}

impl HubSockets {
    pub fn new() -> Self {
        Self::with_limits(SocketLimits::default())
    }

    pub fn with_limits(limits: SocketLimits) -> Self {
        Self {
            app: OnceLock::new(),
            units: Mutex::default(),
            spaces: Mutex::default(),
            open: Mutex::default(),
            limits,
        }
    }

    /// Counts a new connection on the unit's socket, if the socket, its
    /// space and the Hub have room for it.
    fn take_slot(self: &Arc<Self>, context: &Arc<UnitContext>) -> Option<Slot> {
        let mut open = lock(&self.open);
        if open.total >= self.limits.total {
            return None;
        }
        let in_space = open.spaces.entry(context.space).or_default();
        if *in_space >= self.limits.per_space
            || context.connections.load(Ordering::SeqCst) >= self.limits.per_socket
        {
            if *in_space == 0 {
                open.spaces.remove(&context.space);
            }
            return None;
        }
        *in_space += 1;
        open.total += 1;
        context.connections.fetch_add(1, Ordering::SeqCst);
        Some(Slot {
            sockets: Arc::clone(self),
            context: Arc::clone(context),
        })
    }

    /// Gives the sockets the Hub they answer for. The Hub is made after
    /// its backend, so this comes later.
    pub fn attach(&self, app: &Arc<App>) {
        let _ = self.app.set(Arc::downgrade(app));
    }

    fn app(&self) -> Option<Arc<App>> {
        self.app.get().and_then(Weak::upgrade)
    }

    /// Whether the unit's socket is served.
    pub fn is_bound(&self, instance: &InstanceId) -> bool {
        lock(&self.units).contains_key(instance)
    }

    /// The units whose sockets are served.
    pub fn bound(&self) -> Vec<InstanceId> {
        lock(&self.units).keys().cloned().collect()
    }

    /// The units of a space whose sockets are served, with the state each
    /// was made from.
    pub fn units_of(&self, space: SpaceId) -> Vec<(InstanceId, Option<String>)> {
        lock(&self.units)
            .values()
            .filter(|b| b.context.space == space)
            .map(|b| (b.context.instance.clone(), b.context.state.clone()))
            .collect()
    }

    /// Binds the unit's socket in its directory and serves it. A socket
    /// left there by an earlier Hub is replaced; anything else in its
    /// place is refused. Returns the socket's path.
    pub fn bind(
        self: &Arc<Self>,
        place: &HubSocketPlace,
        instance: &InstanceId,
        space: SpaceId,
        version: VersionId,
        state: Option<String>,
    ) -> io::Result<PathBuf> {
        let socket = place.dir.join(HUB_SOCKET_NAME);
        // A directory whose access list names the space's user (the
        // `podman` kind's): the socket gets the mode a new one gets at the
        // instance's start, 0600 and `u:<space>:rw`, also when the Hub
        // binds it again for a running instance (C91, C134(7)). A list
        // that cannot be read fails the bind: the socket is never left
        // open to all (C137(2)).
        let given = gives_to(&place.dir, place.peer_uid, |dir| {
            openseat_exec::podman::rundir::read_acl(dir, "system.posix_acl_access")
        })?;
        clear_stale(&socket)?;
        let listener = UnixListener::bind(&socket)?;
        if given {
            openseat_exec::podman::rundir::open_socket_to(
                &place.dir,
                HUB_SOCKET_NAME,
                place.peer_uid,
            )?;
        } else {
            // The directory decides who can connect; the helper gives it
            // to the space's group. The socket itself is open, because the
            // Hub (with its umask of 0077) cannot give a file to another
            // group.
            std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))?;
        }
        let context = Arc::new(UnitContext {
            instance: instance.clone(),
            space,
            version,
            state,
            peer_uid: place.peer_uid,
            bucket: Mutex::new(Bucket::new(RATE_PER_SECOND, RATE_BURST, Instant::now())),
            admissions: Mutex::default(),
            connections: AtomicUsize::new(0),
        });
        let accept = tokio::spawn(accept_loop(
            Arc::downgrade(self),
            listener,
            Arc::clone(&context),
        ));
        if let Some(old) = lock(&self.units).insert(instance.clone(), Bound { context, accept }) {
            old.accept.abort();
        }
        Ok(socket)
    }

    /// Stops serving the unit's socket. The backend removes its directory.
    pub fn release(&self, instance: &InstanceId) {
        let removed = lock(&self.units).remove(instance);
        if let Some(bound) = removed {
            bound.accept.abort();
            let space = bound.context.space;
            let units = lock(&self.units);
            if !units.values().any(|b| b.context.space == space) {
                lock(&self.spaces).remove(&space);
            }
        }
    }

    /// Takes one request from the unit's allowance and its space's. A
    /// refusal is logged, at most once a second per socket, with what the
    /// refusing bucket held, so that a refusal can be explained.
    fn admit(&self, context: &UnitContext) -> bool {
        let now = Instant::now();
        let taken = lock(&context.bucket)
            .try_take(now)
            .map_err(|empty| ("socket", empty))
            .and_then(|()| {
                let mut spaces = lock(&self.spaces);
                spaces
                    .entry(context.space)
                    .or_insert_with(|| {
                        Bucket::new(
                            RATE_PER_SECOND * SPACE_RATE_FACTOR,
                            RATE_BURST * SPACE_RATE_FACTOR,
                            now,
                        )
                    })
                    .try_take(now)
                    .map_err(|empty| ("space", empty))
            });
        let mut admissions = lock(&context.admissions);
        admissions.forget_before(now);
        let (which, empty) = match taken {
            Ok(()) => {
                admissions.recent.push_back(now);
                return true;
            }
            Err(refused) => refused,
        };
        admissions.refused += 1;
        if admissions
            .logged
            .is_none_or(|at| now.saturating_duration_since(at) >= RATE_LOG_EVERY)
        {
            tracing::warn!(
                instance = %context.instance,
                space = %context.space,
                bucket = which,
                tokens = format!("{:.3}", empty.tokens),
                since_last_take_ms = empty.since_last_take.map(|d| d.as_millis()),
                admitted_last_second = admissions.recent.len(),
                refused = admissions.refused,
                "a request on a Hub socket was refused for its rate"
            );
            admissions.logged = Some(now);
            admissions.refused = 0;
        }
        false
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the directory's access list, as `read` gives it, has an entry
/// for the user `uid`. No list (or a file system without lists) is no
/// entry; any other error, or a list that is not one, is an error: not
/// seen is not "not given" (C137(2)).
fn gives_to(dir: &Path, uid: u32, read: impl Fn(&Path) -> io::Result<Vec<u8>>) -> io::Result<bool> {
    use openseat_exec::podman::rundir;
    let list = match read(dir) {
        Ok(list) => list,
        Err(e)
            if [rustix::io::Errno::NODATA, rustix::io::Errno::OPNOTSUPP]
                .iter()
                .any(|n| e.raw_os_error() == Some(n.raw_os_error())) =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    let users = rundir::named_users(&list).ok_or_else(|| {
        io::Error::other("the directory's access-control list cannot be read as one")
    })?;
    Ok(users.iter().any(|(id, _)| *id == uid))
}

/// Removes a socket or a file left where the socket goes, without
/// following a link. A directory there is refused.
fn clear_stale(socket: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(socket) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "`{}` is a directory where the unit's Hub socket goes",
                socket.display()
            ),
        )),
        Ok(_) => std::fs::remove_file(socket),
    }
}

async fn accept_loop(sockets: Weak<HubSockets>, listener: UnixListener, context: Arc<UnitContext>) {
    let mut backoff = ACCEPT_BACKOFF_FIRST;
    let mut failed: u64 = 0;
    let mut logged: Option<Instant> = None;
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => {
                backoff = ACCEPT_BACKOFF_FIRST;
                stream
            }
            Err(e) => {
                // Out of descriptors, most likely: wait longer each time,
                // and say so once a minute rather than at every try.
                failed += 1;
                if logged.is_none_or(|at| at.elapsed() >= ACCEPT_LOG_EVERY) {
                    tracing::warn!(
                        instance = %context.instance,
                        failed,
                        "the Hub socket failed to accept: {e}"
                    );
                    logged = Some(Instant::now());
                    failed = 0;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(ACCEPT_BACKOFF_MOST);
                continue;
            }
        };
        let peer = stream.peer_cred().ok().map(|c| c.uid());
        if !peer_allowed(peer, context.peer_uid) {
            tracing::warn!(
                instance = %context.instance,
                space = %context.space,
                peer_uid = ?peer,
                "a process of another user connected to a unit's Hub socket; it was refused"
            );
            drop(stream);
            continue;
        }
        let Some(sockets) = sockets.upgrade() else {
            return;
        };
        let Some(slot) = sockets.take_slot(&context) else {
            // Too many connections at once on this socket, this space or
            // all the Hub's sockets: closed without an answer.
            drop(stream);
            continue;
        };
        let limits = sockets.limits;
        let deadline = tokio::time::Instant::now() + limits.request;
        let context = Arc::clone(&context);
        tokio::spawn(async move {
            let _slot = slot;
            let service = service_fn(move |request: Request<Incoming>| {
                let sockets = Arc::clone(&sockets);
                let context = Arc::clone(&context);
                async move { Ok::<_, Infallible>(handle(&sockets, &context, request, deadline).await) }
            });
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(limits.request)
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service);
            let _ = tokio::time::timeout(limits.connection, connection).await;
        });
    }
}

/// An answer on a Hub socket.
pub type Answer = Response<Full<Bytes>>;

pub fn json_answer(status: StatusCode, value: &impl serde::Serialize) -> Answer {
    let body = serde_json::to_vec(value).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(body)))
        .unwrap_or_default()
}

/// The answer to a refusal; `url` is where the application sends the
/// viewer, for the refusals that have one.
pub fn error_answer(error: impl Into<ErrorBody>, url: Option<String>) -> Answer {
    let body: ErrorBody = error.into();
    let status = StatusCode::from_u16(body.http_status()).unwrap_or(StatusCode::BAD_REQUEST);
    let mut value = serde_json::to_value(&body).unwrap_or_default();
    if let (Some(url), Some(map)) = (url, value.as_object_mut()) {
        map.insert("url".to_owned(), serde_json::Value::String(url));
    }
    json_answer(status, &value)
}

async fn handle(
    sockets: &HubSockets,
    context: &UnitContext,
    request: Request<Incoming>,
    deadline: tokio::time::Instant,
) -> Answer {
    if !sockets.admit(context) {
        let mut answer = error_answer(
            Error::new(
                ErrorCode::RequestRateLimited,
                format!(
                    "more than {RATE_PER_SECOND} requests a second on this Hub socket, or \
                     {} on all of the space's; wait a moment",
                    RATE_PER_SECOND * SPACE_RATE_FACTOR
                ),
            ),
            None,
        );
        answer
            .headers_mut()
            .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
        return answer;
    }
    let too_large = || {
        error_answer(
            Error::new(
                ErrorCode::RequestTooLarge,
                format!("a request on the Hub socket may have a body of at most {MAX_BODY} bytes"),
            ),
            None,
        )
    };
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MAX_BODY as u64) {
        return too_large();
    }
    let (parts, body) = request.into_parts();
    let collected = tokio::time::timeout_at(deadline, Limited::new(body, MAX_BODY).collect()).await;
    let body = match collected {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(e)) if e.is::<http_body_util::LengthLimitError>() => return too_large(),
        Err(_) => {
            return error_answer(
                Error::new(
                    ErrorCode::RequestInvalid,
                    format!(
                        "the request did not arrive whole within {} seconds of the connection",
                        sockets.limits.request.as_secs()
                    ),
                ),
                None,
            );
        }
        Ok(Err(_)) => {
            return error_answer(
                Error::new(
                    ErrorCode::RequestInvalid,
                    "the request's body could not be read",
                ),
                None,
            );
        }
    };
    let Some(app) = sockets.app() else {
        return error_answer(
            Error::new(
                ErrorCode::IntegrationUnavailable,
                "the Hub is starting or stopping",
            ),
            None,
        );
    };
    requests::route(&app, context, &parts.method, parts.uri.path(), &body).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_allows_its_burst_then_its_rate() {
        let start = Instant::now();
        let mut bucket = Bucket::new(RATE_PER_SECOND, RATE_BURST, start);
        for _ in 0..RATE_BURST {
            assert!(bucket.take(start));
        }
        assert!(!bucket.take(start));
        // A tenth of a second gives one more.
        let later = start + Duration::from_millis(100);
        assert!(bucket.take(later));
        assert!(!bucket.take(later));
        // A long pause refills to the burst, not beyond.
        let much_later = later + Duration::from_secs(60);
        for _ in 0..RATE_BURST {
            assert!(bucket.take(much_later));
        }
        assert!(!bucket.take(much_later));
    }

    #[test]
    fn a_refusing_bucket_says_what_it_held_and_since_when() {
        let start = Instant::now();
        let mut bucket = Bucket::new(RATE_PER_SECOND, RATE_BURST, start);
        for _ in 0..RATE_BURST {
            bucket.try_take(start).unwrap();
        }
        let later = start + Duration::from_millis(50);
        let empty = bucket.try_take(later).unwrap_err();
        assert!((empty.tokens - 0.5).abs() < 1e-9, "{empty:?}");
        assert_eq!(empty.since_last_take, Some(Duration::from_millis(50)));
        let never = Bucket::new(RATE_PER_SECOND, 0, start).try_take(start);
        assert_eq!(never.unwrap_err().since_last_take, None);
    }

    #[tokio::test]
    async fn a_socket_counts_what_it_admitted_in_the_last_second() {
        let sockets = HubSockets::new();
        let unit = UnitContext {
            instance: InstanceId::new(),
            space: SpaceId::new(),
            version: VersionId::new(),
            state: None,
            peer_uid: 1,
            bucket: Mutex::new(Bucket::new(RATE_PER_SECOND, RATE_BURST, Instant::now())),
            admissions: Mutex::default(),
            connections: AtomicUsize::new(0),
        };
        let admitted = (0..RATE_BURST + 5).filter(|_| sockets.admit(&unit)).count();
        assert!((20..=21).contains(&admitted), "{admitted}");
        let admissions = lock(&unit.admissions);
        assert_eq!(admissions.recent.len(), admitted);
        assert!(admissions.logged.is_some());
        // Logged once; the refusals after it are counted for the next line.
        assert_eq!(
            admissions.refused,
            (RATE_BURST as usize + 5 - admitted - 1) as u64
        );
    }

    #[test]
    fn only_the_spaces_own_user_may_connect() {
        assert!(peer_allowed(Some(61200), 61200));
        assert!(!peer_allowed(Some(61201), 61200));
        assert!(!peer_allowed(Some(0), 61200));
        assert!(!peer_allowed(None, 61200));
    }

    #[test]
    fn a_stale_socket_or_file_is_replaced_and_a_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        clear_stale(&socket).unwrap();
        std::fs::write(&socket, b"x").unwrap();
        clear_stale(&socket).unwrap();
        assert!(!socket.exists());
        let target = dir.path().join("target");
        std::fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, &socket).unwrap();
        clear_stale(&socket).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        std::fs::create_dir(&socket).unwrap();
        assert!(clear_stale(&socket).is_err());
    }

    /// Writes a request and reads the whole answer.
    async fn ask(socket: &Path) -> Vec<u8> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        let _ = stream
            .write_all(b"GET /v1/space HTTP/1.1\r\nHost: hub\r\nConnection: close\r\n\r\n")
            .await;
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut answer))
            .await
            .unwrap();
        answer
    }

    #[tokio::test]
    async fn a_peer_of_another_user_is_refused_and_the_spaces_user_is_served() {
        let dir = tempfile::tempdir().unwrap();
        let me = rustix::process::geteuid().as_raw();
        let sockets = Arc::new(HubSockets::new());
        let unit = InstanceId::new();
        let other_user = HubSocketPlace {
            dir: dir.path().to_owned(),
            peer_uid: me.wrapping_add(1),
        };
        let socket = sockets
            .bind(&other_user, &unit, SpaceId::new(), VersionId::new(), None)
            .unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o666);
        // Closed without a byte of an answer.
        assert!(ask(&socket).await.is_empty());
        // Bound again in the same place, as after a restart, for the
        // connecting user: answered (the Hub is not there, so 503).
        let own = HubSocketPlace {
            dir: dir.path().to_owned(),
            peer_uid: me,
        };
        sockets
            .bind(&own, &unit, SpaceId::new(), VersionId::new(), None)
            .unwrap();
        let answer = String::from_utf8(ask(&socket).await).unwrap();
        assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
        sockets.release(&unit);
        assert!(!sockets.is_bound(&unit));
    }

    /// [C91, C134(7), F14] A directory whose access list names the
    /// space's user (the `podman` kind's): the socket, bound again as at
    /// an adoption, gets 0600 and `u:<space>:rw`, as a new one gets at the
    /// instance's start. Mutation caught: the bind leaving 0666.
    #[tokio::test]
    async fn a_socket_in_a_directory_given_to_the_space_is_the_spaces_alone() {
        use openseat_exec::podman::rundir;
        let dir = tempfile::tempdir().unwrap();
        let me = rustix::process::geteuid().as_raw();
        let space = me.wrapping_add(7);
        rustix::fs::setxattr(
            dir.path(),
            "system.posix_acl_access",
            &rundir::acl(7, &[(space, 1)]),
            rustix::fs::XattrFlags::empty(),
        )
        .unwrap();
        let sockets = Arc::new(HubSockets::new());
        let unit = InstanceId::new();
        let place = HubSocketPlace {
            dir: dir.path().to_owned(),
            peer_uid: space,
        };
        for _ in 0..2 {
            let socket = sockets
                .bind(&place, &unit, SpaceId::new(), VersionId::new(), None)
                .unwrap();
            let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
            // The group class shows the access list's mask.
            assert_eq!(mode & 0o707, 0o600, "{mode:o}");
            let list = rundir::read_acl(&socket, "system.posix_acl_access").unwrap();
            assert_eq!(rundir::named_users(&list).unwrap(), [(space, 6)]);
        }
        sockets.release(&unit);
    }

    /// [C137(2), F5 of the second review of 4.3-F] An access list that
    /// cannot be read fails the bind, and nothing is left open to all; no
    /// list at all is a directory not given to anyone. Mutation caught:
    /// an error read as "not given" (the socket is then 0666).
    #[tokio::test]
    async fn an_access_list_that_cannot_be_read_fails_the_bind() {
        let dir = tempfile::tempdir().unwrap();
        let errno = |n: rustix::io::Errno| {
            move |_: &Path| -> io::Result<Vec<u8>> {
                Err(io::Error::from_raw_os_error(n.raw_os_error()))
            }
        };
        assert!(!gives_to(dir.path(), 7, errno(rustix::io::Errno::NODATA)).unwrap());
        assert!(!gives_to(dir.path(), 7, errno(rustix::io::Errno::OPNOTSUPP)).unwrap());
        for n in [
            rustix::io::Errno::ACCESS,
            rustix::io::Errno::IO,
            rustix::io::Errno::NOMEM,
        ] {
            assert!(gives_to(dir.path(), 7, errno(n)).is_err(), "{n:?}");
        }
        assert!(gives_to(dir.path(), 7, |_| Ok(vec![9])).is_err());
    }

    #[tokio::test]
    async fn the_space_limit_is_five_times_a_units_and_counts_every_unit() {
        let sockets = HubSockets::new();
        let space = SpaceId::new();
        let units: Vec<UnitContext> = (0..10)
            .map(|_| UnitContext {
                instance: InstanceId::new(),
                space,
                version: VersionId::new(),
                state: None,
                peer_uid: 1,
                bucket: Mutex::new(Bucket::new(RATE_PER_SECOND, RATE_BURST, Instant::now())),
                admissions: Mutex::default(),
                connections: AtomicUsize::new(0),
            })
            .collect();
        let mut admitted = 0;
        for unit in &units {
            for _ in 0..RATE_BURST {
                if sockets.admit(unit) {
                    admitted += 1;
                }
            }
        }
        // Ten units with a burst of 20 each, and the space's burst is 100.
        assert!((100..=101).contains(&admitted), "{admitted}");
    }

    fn short_limits() -> SocketLimits {
        SocketLimits {
            request: Duration::from_millis(300),
            connection: Duration::from_secs(2),
            per_socket: 2,
            per_space: 3,
            total: 100,
        }
    }

    fn own_place(dir: &Path) -> HubSocketPlace {
        HubSocketPlace {
            dir: dir.to_owned(),
            peer_uid: rustix::process::geteuid().as_raw(),
        }
    }

    /// Reads until the Hub closes the connection; panics if it does not
    /// within `limit`.
    async fn read_until_closed(stream: &mut tokio::net::UnixStream, limit: Duration) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
        let mut answer = Vec::new();
        tokio::time::timeout(limit, stream.read_to_end(&mut answer))
            .await
            .expect("the Hub kept the connection open")
            .unwrap();
        answer
    }

    #[tokio::test]
    async fn a_request_that_does_not_arrive_whole_in_time_is_closed() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        let sockets = Arc::new(HubSockets::with_limits(short_limits()));
        let socket = sockets
            .bind(
                &own_place(dir.path()),
                &InstanceId::new(),
                SpaceId::new(),
                VersionId::new(),
                None,
            )
            .unwrap();
        // Headers that announce a body, and no body.
        let started = Instant::now();
        let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
        stream
            .write_all(
                b"POST /v1/integrations/x/token HTTP/1.1\r\nHost: hub\r\n\
                  Content-Length: 100\r\n\r\n{",
            )
            .await
            .unwrap();
        let answer = read_until_closed(&mut stream, Duration::from_secs(5)).await;
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
        assert!(answer.contains("did not arrive whole"), "{answer}");
        assert!(started.elapsed() < Duration::from_secs(2));
        // Nothing at all: closed too.
        let started = Instant::now();
        let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
        read_until_closed(&mut stream, Duration::from_secs(5)).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        // Half the headers.
        let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
        stream
            .write_all(b"GET /v1/space HTTP/1.1\r\n")
            .await
            .unwrap();
        read_until_closed(&mut stream, Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn connections_beyond_the_cap_of_a_socket_and_of_a_space_are_closed() {
        let dir = tempfile::tempdir().unwrap();
        let limits = SocketLimits {
            request: Duration::from_secs(30),
            connection: Duration::from_secs(30),
            ..short_limits()
        };
        let sockets = Arc::new(HubSockets::with_limits(limits));
        let space = SpaceId::new();
        let first_dir = dir.path().join("a");
        let second_dir = dir.path().join("b");
        std::fs::create_dir(&first_dir).unwrap();
        std::fs::create_dir(&second_dir).unwrap();
        let first = sockets
            .bind(
                &own_place(&first_dir),
                &InstanceId::new(),
                space,
                VersionId::new(),
                None,
            )
            .unwrap();
        let second = sockets
            .bind(
                &own_place(&second_dir),
                &InstanceId::new(),
                space,
                VersionId::new(),
                None,
            )
            .unwrap();
        let wait = |n: usize| {
            let sockets = Arc::clone(&sockets);
            async move {
                for _ in 0..200 {
                    if lock(&sockets.open).spaces.get(&space).copied().unwrap_or(0) == n {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("not {n} connections open");
            }
        };
        // Two idle connections fill the first socket.
        let a = tokio::net::UnixStream::connect(&first).await.unwrap();
        let b = tokio::net::UnixStream::connect(&first).await.unwrap();
        wait(2).await;
        let mut refused = tokio::net::UnixStream::connect(&first).await.unwrap();
        assert!(
            read_until_closed(&mut refused, Duration::from_secs(5))
                .await
                .is_empty()
        );
        // The second socket of the space takes one more, then the space is
        // full.
        let c = tokio::net::UnixStream::connect(&second).await.unwrap();
        wait(3).await;
        let mut refused = tokio::net::UnixStream::connect(&second).await.unwrap();
        assert!(
            read_until_closed(&mut refused, Duration::from_secs(5))
                .await
                .is_empty()
        );
        // A connection that closes gives its place back.
        drop(a);
        wait(2).await;
        let answer = String::from_utf8(ask(&first).await).unwrap();
        assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
        drop((b, c));
        wait(0).await;
    }

    /// L2 of the second review: the connections of all the spaces together
    /// are capped too, so that the Hub keeps file descriptors for itself.
    #[tokio::test]
    async fn connections_beyond_the_cap_of_the_hub_are_closed() {
        let dir = tempfile::tempdir().unwrap();
        let limits = SocketLimits {
            request: Duration::from_secs(30),
            connection: Duration::from_secs(30),
            total: 2,
            ..short_limits()
        };
        let sockets = Arc::new(HubSockets::with_limits(limits));
        let mut bound = Vec::new();
        for name in ["a", "b"] {
            let unit_dir = dir.path().join(name);
            std::fs::create_dir(&unit_dir).unwrap();
            bound.push(
                sockets
                    .bind(
                        &own_place(&unit_dir),
                        &InstanceId::new(),
                        SpaceId::new(),
                        VersionId::new(),
                        None,
                    )
                    .unwrap(),
            );
        }
        let wait = |n: usize| {
            let sockets = Arc::clone(&sockets);
            async move {
                for _ in 0..200 {
                    if lock(&sockets.open).total == n {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("not {n} connections open");
            }
        };
        // One idle connection in each of two spaces fills the Hub.
        let a = tokio::net::UnixStream::connect(&bound[0]).await.unwrap();
        let b = tokio::net::UnixStream::connect(&bound[1]).await.unwrap();
        wait(2).await;
        for socket in &bound {
            let mut refused = tokio::net::UnixStream::connect(socket).await.unwrap();
            assert!(
                read_until_closed(&mut refused, Duration::from_secs(5))
                    .await
                    .is_empty()
            );
        }
        drop(a);
        wait(1).await;
        let answer = String::from_utf8(ask(&bound[0]).await).unwrap();
        assert!(answer.starts_with("HTTP/1.1 "), "{answer}");
        drop(b);
        wait(0).await;
    }
}
