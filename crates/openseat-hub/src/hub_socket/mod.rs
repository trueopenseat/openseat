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
//! requests per socket and again per space (S2B-25).

mod backend;
mod requests;

pub use backend::SocketBackend;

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
use openseat_types::api::hub_socket::{MAX_BODY, RATE_BURST, RATE_PER_SECOND, SPACE_RATE_FACTOR};
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::paths::HUB_SOCKET_NAME;
use openseat_types::{Error, ErrorCode};
use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::net::UnixListener;
use tokio::task::JoinHandle;

/// How long a client may take to send a request's headers.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// A token bucket: `rate` a second, at most `burst` at once.
#[derive(Debug)]
pub struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl Bucket {
    pub fn new(rate: u32, burst: u32, now: Instant) -> Self {
        Self {
            rate: f64::from(rate),
            burst: f64::from(burst),
            tokens: f64::from(burst),
            last: now,
        }
    }

    /// Takes one request's worth if there is one.
    pub fn take(&mut self, now: Instant) -> bool {
        let passed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + passed * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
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
}

impl Default for HubSockets {
    fn default() -> Self {
        Self::new()
    }
}

impl HubSockets {
    pub fn new() -> Self {
        Self {
            app: OnceLock::new(),
            units: Mutex::default(),
            spaces: Mutex::default(),
        }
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
        clear_stale(&socket)?;
        let listener = UnixListener::bind(&socket)?;
        // The directory decides who can connect; the helper gives it to
        // the space's group. The socket itself is open, because the Hub
        // (with its umask of 0077) cannot give a file to another group.
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))?;
        let context = Arc::new(UnitContext {
            instance: instance.clone(),
            space,
            version,
            state,
            peer_uid: place.peer_uid,
            bucket: Mutex::new(Bucket::new(RATE_PER_SECOND, RATE_BURST, Instant::now())),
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

    /// Takes one request from the unit's allowance and its space's.
    fn admit(&self, context: &UnitContext) -> bool {
        let now = Instant::now();
        if !lock(&context.bucket).take(now) {
            return false;
        }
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
            .take(now)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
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
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                tracing::warn!(instance = %context.instance, "the Hub socket failed to accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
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
        let context = Arc::clone(&context);
        tokio::spawn(async move {
            let service = service_fn(move |request: Request<Incoming>| {
                let sockets = Arc::clone(&sockets);
                let context = Arc::clone(&context);
                async move { Ok::<_, Infallible>(handle(&sockets, &context, request).await) }
            });
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT)
                .serve_connection(TokioIo::new(stream), service)
                .await;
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

async fn handle(sockets: &HubSockets, context: &UnitContext, request: Request<Incoming>) -> Answer {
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
    let body = match Limited::new(body, MAX_BODY).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => return too_large(),
        Err(_) => {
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
}
