//! The one listener: TLS by server name, and each request sent by its
//! host to the API and pages, to the proxy, or refused with `421`.

use crate::api::{Ctx, ErrorMark, StraightFromHere, error_response};
use crate::certs::{Certificates, certified};
use crate::origin;
use crate::shared::Ready;
use crate::state::App;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode, header};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use openseat_proxy::resolve::normalize_host;
use openseat_proxy::{ConnInfo, FramingWatch, Guarded, ProxyService};
use openseat_telemetry::request_id;
use openseat_types::api::meta::ContentMode;
use openseat_types::config::{HubConfig, TrustedProxy, any_trusted};
use openseat_types::{Error, ErrorCode};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::rustls::{self, ServerConfig};
use tower::ServiceExt;
use tracing::Instrument;

/// The header the CLI reads the request id from.
const REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
/// The same id under the name the proxy uses on space hosts.
const OPENSEAT_REQUEST_ID: HeaderName = HeaderName::from_static(request_id::HEADER);

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// What a connection the Hub closes reads at most of what the client still
/// sends, and for how long. See [`Lingering`].
pub const LINGER_BYTES: u64 = 64 * 1024 * 1024;
pub const LINGER_TIME: Duration = Duration::from_secs(10);
/// The most connections that linger at once, in the whole Hub. Beyond it
/// a connection is closed at once.
pub const LINGER_MAX: usize = 256;
/// The buffer one lingering connection reads into.
const LINGER_BUFFER: usize = 8 * 1024;

/// The connections that linger now, and the most that may.
#[derive(Debug)]
pub struct LingerPlaces {
    open: AtomicUsize,
    max: usize,
}

/// One lingering connection's place. Dropping it gives the place back.
struct LingerPlace(&'static LingerPlaces);

impl LingerPlaces {
    pub const fn new(max: usize) -> Self {
        Self {
            open: AtomicUsize::new(0),
            max,
        }
    }

    /// How many connections linger now.
    pub fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    fn take(&'static self) -> Option<LingerPlace> {
        self.open
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.max).then_some(n + 1)
            })
            .ok()
            .map(|_| LingerPlace(self))
    }
}

impl Drop for LingerPlace {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The places of the Hub's connections.
static LINGERING: LingerPlaces = LingerPlaces::new(LINGER_MAX);

/// What serves every connection.
pub struct Server {
    pub app: Arc<App>,
    pub router: Router,
    pub proxy: ProxyService,
    /// What `/.openseat-hub/live` and `/.openseat-hub/ready` answer.
    pub health: Arc<Health>,
}

/// The address that answers while the process runs (C28).
pub const LIVE_PATH: &str = "/.openseat-hub/live";
/// The address that answers while the database answered within
/// `access.max_stale` (C28, C49).
pub const READY_PATH: &str = "/.openseat-hub/ready";
/// The address that answers `200` while the node serves the sessions it
/// has: an active or a draining member, and the database answered within
/// `access.max_stale` (C80, §7). For a balancer that knows only up and
/// down.
pub const SERVING_PATH: &str = "/.openseat-hub/serving";
/// How often the database is pinged for readiness, in the background.
pub const PING_EVERY: Duration = Duration::from_secs(10);
/// The longest one ping may take; a longer one counts as failed.
const PING_LIMIT: Duration = Duration::from_secs(5);

/// The health addresses. They are answered on any host, before the Hub
/// routes by host, with no sign-in, no log line and a short fixed text.
/// No request touches the database: `/ready` reads the time of the last
/// successful ping, which a background task makes every [`PING_EVERY`].
pub struct Health {
    started: Instant,
    /// Milliseconds after `started` of the last successful ping.
    answered: AtomicU64,
    max_stale: Duration,
    pinger: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    /// Also needed for `/ready`: that the Hub is an active member of its
    /// database's cluster (stage 5, piece 5.2a2), and what the state of
    /// its data directory makes of the answer (piece 5.2b1, C103).
    gate: std::sync::Mutex<Option<Gate>>,
    /// Also needed for `/serving`: that the Hub is an active or a
    /// draining member (piece 5.2e1).
    serving_gate: std::sync::Mutex<Option<ServingGate>>,
    /// The node's name, which `/.openseat-hub/node` answers: what a
    /// request through the ingress reached (piece 6.3-C). Unset: the
    /// address is not answered.
    node: std::sync::OnceLock<String>,
}

/// What the Hub's membership says of `/ready`. It reads memory only.
pub type Gate = Arc<dyn Fn() -> Ready + Send + Sync>;

/// Whether the Hub's membership says that the node serves its sessions:
/// it is an active or a draining member. It reads memory only.
pub type ServingGate = Arc<dyn Fn() -> bool + Send + Sync>;

impl Health {
    /// Starts pinging with `ping` in the background, from now. The store
    /// answered when it was opened, so a new Hub is ready at once. Must be
    /// called inside a tokio runtime for the pings to run.
    pub fn start<F, Fut>(ping: F, max_stale: Duration) -> Arc<Health>
    where
        F: Fn() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = bool> + Send,
    {
        let health = Arc::new(Health {
            started: Instant::now(),
            answered: AtomicU64::new(0),
            max_stale,
            pinger: std::sync::Mutex::new(None),
            gate: std::sync::Mutex::new(None),
            serving_gate: std::sync::Mutex::new(None),
            node: std::sync::OnceLock::new(),
        });
        // Outside a runtime (a test that builds the server by itself)
        // nothing pings, and `/ready` turns false after `max_stale`.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return health;
        };
        let weak = Arc::downgrade(&health);
        let task = runtime.spawn(async move {
            // Often enough that a short `access.max_stale` sees pings.
            let every = PING_EVERY.min(max_stale / 3).max(Duration::from_secs(1));
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick is at once, and the store answered at start.
            tick.tick().await;
            loop {
                tick.tick().await;
                let answered = tokio::time::timeout(PING_LIMIT, ping())
                    .await
                    .unwrap_or(false);
                let Some(health) = weak.upgrade() else {
                    return;
                };
                if answered {
                    health.answered_now();
                }
            }
        });
        if let Ok(mut pinger) = health.pinger.lock() {
            *pinger = Some(task.abort_handle());
        }
        health
    }

    fn answered_now(&self) {
        let millis = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.answered.store(millis, Ordering::SeqCst);
    }

    /// Makes `/ready` also follow `gate`.
    pub fn with_gate(self: Arc<Self>, gate: Gate) -> Arc<Self> {
        if let Ok(mut held) = self.gate.lock() {
            *held = Some(gate);
        }
        self
    }

    /// Makes `/serving` also follow `gate`.
    pub fn with_serving_gate(self: Arc<Self>, gate: ServingGate) -> Arc<Self> {
        if let Ok(mut held) = self.serving_gate.lock() {
            *held = Some(gate);
        }
        self
    }

    /// Makes `/.openseat-hub/node` answer `name`. The first call counts.
    pub fn with_node(self: Arc<Self>, name: impl Into<String>) -> Arc<Self> {
        let _ = self.node.set(name.into());
        self
    }

    /// Whether `/serving` answers `200`: the last successful ping is at
    /// most `access.max_stale` old, and the serving gate, if any, says
    /// yes. Not `404`: the address knows only up and down (C80).
    pub fn is_serving(&self) -> bool {
        let last = self.started + Duration::from_millis(self.answered.load(Ordering::SeqCst));
        if last.elapsed() > self.max_stale {
            return false;
        }
        let gate = self.serving_gate.lock().ok().and_then(|gate| gate.clone());
        gate.is_none_or(|gate| gate())
    }

    /// Whether `/ready` answers `200`: the last successful ping is at
    /// most `access.max_stale` old, and the gate, if any, says yes.
    pub fn is_ready(&self) -> bool {
        self.ready() == Ready::Yes
    }

    /// What `/ready` answers. `503` when the last successful ping is
    /// older than `access.max_stale`, whatever the gate says; else the
    /// gate's answer: `200`, or `404` for a node that keeps its browsers
    /// and gets no new ones (C103), or `503`. No request touches the
    /// database or the data directory: this reads memory.
    pub fn ready(&self) -> Ready {
        let last = self.started + Duration::from_millis(self.answered.load(Ordering::SeqCst));
        if last.elapsed() > self.max_stale {
            return Ready::No;
        }
        let gate = self.gate.lock().ok().and_then(|gate| gate.clone());
        gate.map_or(Ready::Yes, |gate| gate())
    }

    /// The answer to a request for a health address; `None` for any other
    /// path.
    fn answer<B>(&self, request: &Request<B>) -> Option<Response<Body>> {
        let path = request.uri().path();
        let (status, text) = if path == LIVE_PATH {
            (StatusCode::OK, "live\n".to_owned())
        } else if path == READY_PATH {
            match self.ready() {
                Ready::Yes => (StatusCode::OK, "ready\n".to_owned()),
                // The answer that keeps a node's browsers and brings it
                // no new ones.
                Ready::KeepOnly => (StatusCode::NOT_FOUND, "no new sessions\n".to_owned()),
                Ready::No => (StatusCode::SERVICE_UNAVAILABLE, "not ready\n".to_owned()),
            }
        } else if path == SERVING_PATH {
            if self.is_serving() {
                (StatusCode::OK, "serving\n".to_owned())
            } else {
                (StatusCode::SERVICE_UNAVAILABLE, "not serving\n".to_owned())
            }
        } else if path == crate::sticky::NODE_PATH
            && let Some(name) = self.node.get()
        {
            // The name is no secret: a `503` of a space held elsewhere
            // names its holder too (C98).
            (StatusCode::OK, format!("{name}\n"))
        } else {
            return None;
        };
        let method = request.method();
        let (status, text) =
            if method == axum::http::Method::GET || method == axum::http::Method::HEAD {
                (status, text)
            } else {
                (StatusCode::METHOD_NOT_ALLOWED, String::new())
            };
        let mut response = Response::new(Body::from(text));
        *response.status_mut() = status;
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        if status == StatusCode::METHOD_NOT_ALLOWED {
            headers.insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        }
        Some(response)
    }
}

impl Drop for Health {
    fn drop(&mut self) {
        if let Ok(mut pinger) = self.pinger.lock()
            && let Some(task) = pinger.take()
        {
            task.abort();
        }
    }
}

/// The health of `app`: its store pinged in the background.
pub fn health_of(app: &App) -> Arc<Health> {
    // The connections kept for background work, so that requests that take
    // every other connection do not make the Hub look unready (C42).
    let store = app.store.background();
    let holding = Arc::clone(&app.holding);
    let serving = Arc::clone(&app.holding);
    let health = Health::start(
        move || {
            let store = store.clone();
            async move { store.ping().await }
        },
        Duration::from_millis(app.config.access.max_stale.as_millis()),
    )
    // An active member (stage 5, piece 5.2a2): `503` while the node is
    // joining, and unchanged while it rejoins (C92). `404` while it is
    // draining (piece 5.2e1, C80), and while its data directory is stuck
    // and another member's answers (piece 5.2b1, C103). `/serving`
    // answers `200` for an active or a draining member.
    .with_gate(Arc::new(move || match holding.member() {
        Some(member) => member.readiness(),
        None if holding.serves() => Ready::Yes,
        None => Ready::No,
    }))
    .with_serving_gate(Arc::new(move || serving.serving()));
    // The node's name, for the test of Traefik's cookie through the
    // ingress (piece 6.3-C). A command holds no membership.
    match app.holding.member() {
        Some(member) => health.with_node(member.name()),
        None => health,
    }
}

/// Chooses the certificate by the server name the client asks for: the
/// content certificate (or the Hub's, when there is none) for a content
/// name, a listed certificate for a custom domain, the Hub's for
/// everything else.
#[derive(Debug)]
struct ByServerName {
    hub: Arc<CertifiedKey>,
    content: Option<(ContentNames, Arc<CertifiedKey>)>,
    /// With custom domains on: the Hub host, and the listed certificates.
    /// A name that is neither the Hub's, nor content, nor covered by a
    /// listed certificate then gets no certificate, so that a domain
    /// without one is not answered with another name's certificate.
    domains: Option<(String, Arc<Certificates>)>,
}

/// The server names the content certificate is for.
#[derive(Debug, PartialEq, Eq)]
enum ContentNames {
    /// Every name under the content domain (`subdomain` mode).
    Under(String),
    /// The one content host (`host` mode).
    Exactly(String),
}

impl ContentNames {
    fn covers(&self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        match self {
            ContentNames::Under(domain) => name
                .strip_suffix(domain.as_str())
                .is_some_and(|rest| rest.ends_with('.')),
            ContentNames::Exactly(host) => name == host.to_ascii_lowercase(),
        }
    }
}

impl ResolvesServerCert for ByServerName {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let name = hello.server_name();
        if let (Some(name), Some((names, content))) = (name, &self.content)
            && names.covers(name)
        {
            return Some(Arc::clone(content));
        }
        if let (Some(name), Some((hub_host, listed))) = (name, &self.domains)
            && !name.eq_ignore_ascii_case(hub_host)
        {
            return listed.choose(name);
        }
        Some(Arc::clone(&self.hub))
    }
}

/// The TLS set-up of the configuration; `None` when the Hub serves plain
/// HTTP. The provider is `ring`, so nothing needs a C toolchain.
pub fn tls_config(
    config: &HubConfig,
    listed: &Arc<Certificates>,
) -> Result<Option<Arc<ServerConfig>>, String> {
    let (Some(cert), Some(key)) = (&config.server.tls_cert, &config.server.tls_key) else {
        return Ok(None);
    };
    let hub = certified(cert, key)?;
    let hub_key = Arc::clone(&hub);
    let names = match config.content.mode {
        ContentMode::Subdomain => config.content.domain.clone().map(ContentNames::Under),
        ContentMode::Host => config.content.host.clone().map(ContentNames::Exactly),
        ContentMode::SameOrigin => None,
    };
    // The content names are known from the configuration, whether or not
    // they have a certificate of their own; without one they are served
    // with the Hub's, which then has to cover them.
    let content = match (names, &config.content.tls_cert, &config.content.tls_key) {
        (Some(names), Some(cert), Some(key)) => Some((names, certified(cert, key)?)),
        (Some(names), _, _) => Some((names, Arc::clone(&hub))),
        (None, _, _) => None,
    };
    let domains = (!config.content.custom_domains.is_off())
        .then(|| (config.server.hub_host.clone(), Arc::clone(listed)));
    let mut tls = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS cannot be set up: {e}"))?
        .with_no_client_auth()
        .with_cert_resolver(crate::dashboard::resolver(
            config,
            hub_key,
            Arc::new(ByServerName {
                hub,
                content,
                domains,
            }),
        ));
    // HTTP/1.1 only: the framing guard of the proxy reads HTTP/1.
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Some(Arc::new(tls)))
}

/// The client's address and scheme, and the host it asked for. Forwarded
/// headers count only from a peer in `server.trusted_proxies`.
pub fn client_of(
    headers: &HeaderMap,
    peer: SocketAddr,
    tls: bool,
    trusted: &[TrustedProxy],
) -> (IpAddr, bool, Option<String>) {
    let peer_ip = peer.ip().to_canonical();
    if !any_trusted(trusted, peer_ip) {
        return (peer_ip, tls, None);
    }
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    // The right-most address that is not itself a trusted proxy: what is
    // left of it was written by whoever sent the request.
    let client = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|part| part.trim().parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
        .rev()
        .find(|ip| !any_trusted(trusted, *ip))
        .unwrap_or(peer_ip);
    let https = match text("x-forwarded-proto") {
        Some(proto) => proto
            .split(',')
            .next()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("https")),
        None => tls,
    };
    let host = text("x-forwarded-host").map(|h| h.split(',').next().unwrap_or(h).trim().to_owned());
    (client, https, host)
}

/// The headers by which a proxy reports a client. A request that carries
/// any of them came through a proxy, or claims to.
const FORWARDING: [&str; 4] = [
    "x-forwarded-for",
    "forwarded",
    "x-forwarded-proto",
    "x-real-ip",
];

/// Whether a plain-HTTP request came straight from this machine to a Hub
/// that serves this machine alone: the connection's peer is a loopback
/// address, no forwarding header is present, and the Hub's host name is a
/// loopback name. Only then may it carry a host password (S3C-22). The
/// client address worked out from trusted proxies is not enough: a proxy
/// on this machine that is not listed makes every client look local.
pub fn straight_from_here(headers: &HeaderMap, peer: SocketAddr, hub_host: &str) -> bool {
    peer.ip().to_canonical().is_loopback()
        && !FORWARDING.iter().any(|name| headers.contains_key(*name))
        && openseat_types::config::is_loopback_host(hub_host)
}

/// Whether the peer is in `server.trusted_proxies`.
fn is_trusted(peer: SocketAddr, trusted: &[TrustedProxy]) -> bool {
    any_trusted(trusted, peer.ip())
}

fn set(headers: &mut HeaderMap, name: HeaderName, value: &'static str) {
    headers
        .entry(name)
        .or_insert(HeaderValue::from_static(value));
}

/// The headers every response of the Hub host carries.
fn secure(headers: &mut HeaderMap, https: bool) {
    set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(headers, header::X_FRAME_OPTIONS, "DENY");
    // `same-origin`, not `no-referrer`: under `no-referrer` a browser
    // sends `Origin: null` with the form of the sign-in page, and the
    // origin rule would refuse the Hub's own form. This value still tells
    // no other site where the viewer came from.
    set(headers, header::REFERRER_POLICY, "same-origin");
    set(headers, header::CACHE_CONTROL, "no-store");
    set(
        headers,
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; frame-ancestors 'none'",
    );
    set(
        headers,
        HeaderName::from_static("cross-origin-resource-policy"),
        "same-origin",
    );
    // A window another origin opened keeps no handle on a page of the
    // Hub, and a page of the Hub none on a window it is sent on to: a
    // page of a space cannot watch the Hub's part of a sign-in.
    set(
        headers,
        HeaderName::from_static("cross-origin-opener-policy"),
        "same-origin",
    );
    if https {
        set(
            headers,
            header::STRICT_TRANSPORT_SECURITY,
            "max-age=31536000",
        );
    }
}

impl Server {
    fn hub_host(&self) -> &str {
        &self.app.config.server.hub_host
    }

    /// Answers one request, whatever its host.
    pub async fn handle(&self, request: Request<Incoming>, conn: ConnInfo) -> Response<Body> {
        // Before anything else, on any host: a load balancer often sends
        // its own address as the host (C49).
        if let Some(answer) = self.health.answer(&request) {
            return answer;
        }
        let trusted = &self.app.config.server.trusted_proxies;
        let (client, https, forwarded_host) =
            client_of(request.headers(), conn.peer, conn.tls, trusted);
        let host_header = request
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .or_else(|| request.uri().authority().map(|a| a.as_str().to_owned()))
            .unwrap_or_default();
        // A connection made for one name serves that name only: a request
        // whose `Host` differs from the server name of the handshake is
        // not answered. A trusted proxy's connections carry many names.
        if let Some(sni) = &conn.server_name
            && !is_trusted(conn.peer, trusted)
            && normalize_host(&host_header).as_deref() != Some(sni.to_ascii_lowercase().as_str())
        {
            return misdirected();
        }
        // `server.forwarded_host = false`: the host is the `Host` header's,
        // whatever a trusted proxy says.
        let forwarded_host = forwarded_host.filter(|_| self.app.config.server.forwarded_host);
        let raw_host = forwarded_host.unwrap_or(host_header);
        let host = normalize_host(&raw_host);
        if host.as_deref() == Some(self.hub_host()) {
            // In the development mode `same-origin` the spaces are on this
            // host too, under `/s/<space>/`. Everything else is the Hub's.
            if self.proxy.is_space_path(request.uri().path()) {
                return self.proxy.handle(request, conn).await.map(Body::new);
            }
            return self.hub(request, &conn, client, https, &raw_host).await;
        }
        if self.app.dashboard.is_host(host.as_deref()) {
            return crate::dashboard::handle(&self.app, request, https).await;
        }
        if self.app.config.content.mode != ContentMode::SameOrigin
            && self.proxy.is_space_host(&raw_host)
        {
            return self.proxy.handle(request, conn).await.map(Body::new);
        }
        if let Some(domain) = host.filter(|_| !self.app.config.content.custom_domains.is_off())
            && self.may_serve_domain(&domain, &conn)
        {
            return self.proxy.handle(request, conn).await.map(Body::new);
        }
        misdirected()
    }

    /// Whether a request for a host that may be a custom domain is served.
    /// Behind a proxy that ends TLS, only a request from a peer in
    /// `server.trusted_proxies` is. Otherwise only one that came over TLS
    /// for that name, with a listed certificate that covers it. Whether the
    /// name is a space's domain is the proxy's question.
    fn may_serve_domain(&self, domain: &str, conn: &ConnInfo) -> bool {
        let config = &self.app.config;
        if config.content.tls_terminated_upstream {
            return is_trusted(conn.peer, &config.server.trusted_proxies);
        }
        conn.tls
            && conn
                .server_name
                .as_deref()
                .is_some_and(|sni| sni.eq_ignore_ascii_case(domain))
            && self.app.certificates.covers(domain)
    }
}

/// The answer for a host this server does not serve.
fn misdirected() -> Response<Body> {
    let id = request_id::generate();
    let mut response = error_response(
        Error::new(
            ErrorCode::RequestInvalid,
            "This server does not serve the host the request names on this connection. Use the \
             Hub's own host name, or a space's.",
        )
        .into(),
        Some(StatusCode::MISDIRECTED_REQUEST),
    );
    finish(&mut response, &id);
    // Marked like the health answers: no guessing of the type, no keeping.
    let headers = response.headers_mut();
    set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(headers, header::CACHE_CONTROL, "no-store");
    response
}

impl Server {
    /// A request for the Hub host: the API and the pages.
    async fn hub(
        &self,
        mut request: Request<Incoming>,
        conn: &ConnInfo,
        client: IpAddr,
        https: bool,
        raw_host: &str,
    ) -> Response<Body> {
        let started = Instant::now();
        let incoming = request
            .headers()
            .get(request_id::HEADER)
            .and_then(|v| v.to_str().ok());
        let id = request_id::accept_or_generate(incoming);
        let method = request.method().clone();
        let span = tracing::info_span!(
            "http.server",
            otel.name = "http.server",
            request_id = %id,
            http.request.method = %method,
            url.path = %request.uri().path(),
            http.response.status_code = tracing::field::Empty,
        );
        // The origin this request was addressed to, beside the configured
        // one: the same Hub may be reached on another port.
        let scheme = if https { "https" } else { "http" };
        let own = [
            self.app.hub_origin.clone(),
            format!("{scheme}://{}", raw_host.trim().to_ascii_lowercase()),
        ];
        let refusal = if let Some(violation) = conn.framing.as_ref().and_then(|w| w.violation()) {
            Some(Error::new(ErrorCode::RequestInvalid, violation.message()))
        } else {
            origin::check(&method, request.uri().path(), request.headers(), &own).err()
        };
        let mut response = match refusal {
            Some(error) => error_response(error.into(), None),
            None => {
                let here = straight_from_here(request.headers(), conn.peer, self.hub_host());
                request.extensions_mut().insert(StraightFromHere(here));
                request.extensions_mut().insert(Ctx {
                    request_id: id.clone(),
                    client,
                    https,
                });
                let answered = self
                    .router
                    .clone()
                    .oneshot(request.map(Body::new))
                    .instrument(span.clone())
                    .await;
                match answered {
                    Ok(response) => response,
                    Err(never) => match never {},
                }
            }
        };
        plain_error_to_body(&mut response);
        finish(&mut response, &id);
        secure(response.headers_mut(), https);
        let status = response.status().as_u16();
        span.record("http.response.status_code", status);
        if let Some(metrics) = &self.app.metrics {
            metrics.request(started.elapsed(), method.as_str(), status, None);
        }
        response
    }
}

/// Gives an error answer that is not in the API's shape that shape: the
/// refusals of the router itself, such as a method a path does not take.
fn plain_error_to_body(response: &mut Response<Body>) {
    let status = response.status();
    if !status.is_client_error() || response.extensions().get::<ErrorMark>().is_some() {
        return;
    }
    let shaped = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("application/json") || t.starts_with("text/html"));
    if shaped {
        return;
    }
    let (code, message) = match status {
        StatusCode::NOT_FOUND => (
            ErrorCode::RequestNotFound,
            "The Hub has nothing at this address.",
        ),
        StatusCode::METHOD_NOT_ALLOWED => (
            ErrorCode::RequestInvalid,
            "This address does not take this method.",
        ),
        _ => (
            ErrorCode::RequestInvalid,
            "The request is not one this address takes; check its body and headers.",
        ),
    };
    *response = error_response(Error::new(code, message).into(), Some(status));
}

/// Puts the request id on a response: in its headers, and in the body of
/// an error.
fn finish(response: &mut Response<Body>, id: &str) {
    if let Some(ErrorMark(mut body)) = response.extensions_mut().remove::<ErrorMark>() {
        body.request_id = Some(id.to_owned());
        let bytes = serde_json::to_vec(&*body).unwrap_or_default();
        response.headers_mut().remove(header::CONTENT_LENGTH);
        *response.body_mut() = Body::from(bytes);
    }
    if let Ok(value) = HeaderValue::from_str(id) {
        response.headers_mut().insert(REQUEST_ID, value.clone());
        response.headers_mut().insert(OPENSEAT_REQUEST_ID, value);
    }
}

/// Completes when the Hub was asked to stop.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow() {
        if stop.changed().await.is_err() {
            // The sender is gone without a word: nothing will ask.
            std::future::pending::<()>().await;
        }
    }
}

/// A connection that closes politely. The HTTP library closes a
/// connection whose request body it did not read to the end, as after an
/// upload refused before its body; a socket closed with bytes unread is
/// reset by the system, and a client that sends its whole body before it
/// reads loses the answer it was sent. So once the library has shut the
/// sending side (the client sees the end of the answer), what the client
/// still sends is read and dropped on a task of its own, at most
/// [`LINGER_BYTES`] for at most [`LINGER_TIME`], before the socket is
/// closed.
///
/// Only a connection closed in the middle of a request body lingers: the
/// framing guard, which reads every byte before the library does, knows
/// where the requests end ([`FramingWatch::in_body`]). An idle connection,
/// or one whose bodies were read, is closed at once, and so is one that
/// was upgraded (a WebSocket), which no longer carries HTTP. At most
/// [`LINGER_MAX`] connections linger at once; beyond, one is closed at
/// once. The buffer is allocated only when lingering begins.
struct Lingering<I: AsyncRead + Unpin + Send + 'static> {
    io: Option<I>,
    /// Whether the sending side was shut.
    shut: bool,
    /// What the framing guard of the connection has seen.
    watch: FramingWatch,
    places: &'static LingerPlaces,
}

impl<I: AsyncRead + Unpin + Send + 'static> Lingering<I> {
    fn new(io: I, watch: FramingWatch, places: &'static LingerPlaces) -> Self {
        Self {
            io: Some(io),
            shut: false,
            watch,
            places,
        }
    }

    fn io(&mut self) -> std::io::Result<&mut I> {
        self.io
            .as_mut()
            .ok_or_else(|| std::io::ErrorKind::NotConnected.into())
    }
}

impl<I: AsyncRead + Unpin + Send + 'static> AsyncRead for Lingering<I> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.io() {
            Ok(io) => std::pin::Pin::new(io).poll_read(cx, buf),
            Err(e) => std::task::Poll::Ready(Err(e)),
        }
    }
}

impl<I: AsyncRead + AsyncWrite + Unpin + Send + 'static> AsyncWrite for Lingering<I> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.io() {
            Ok(io) => std::pin::Pin::new(io).poll_write(cx, buf),
            Err(e) => std::task::Poll::Ready(Err(e)),
        }
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.io() {
            Ok(io) => std::pin::Pin::new(io).poll_write_vectored(cx, bufs),
            Err(e) => std::task::Poll::Ready(Err(e)),
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.io.as_ref().is_some_and(AsyncWrite::is_write_vectored)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.io() {
            Ok(io) => std::pin::Pin::new(io).poll_flush(cx),
            Err(e) => std::task::Poll::Ready(Err(e)),
        }
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let polled = match self.io() {
            Ok(io) => std::pin::Pin::new(io).poll_shutdown(cx),
            Err(e) => return std::task::Poll::Ready(Err(e)),
        };
        if matches!(polled, std::task::Poll::Ready(Ok(()))) {
            self.shut = true;
        }
        polled
    }
}

impl<I: AsyncRead + Unpin + Send + 'static> Drop for Lingering<I> {
    fn drop(&mut self) {
        let Some(io) = self.io.take() else { return };
        if !self.shut || self.watch.is_opaque() || !self.watch.in_body() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Without a place, the socket is closed here.
        let Some(place) = self.places.take() else {
            return;
        };
        runtime.spawn(async move {
            let _place = place;
            linger(io).await;
        });
    }
}

/// Reads and drops what the client still sends, until it closes its side,
/// [`LINGER_BYTES`] are read or [`LINGER_TIME`] is over.
async fn linger<I: AsyncRead + Unpin>(mut io: I) {
    use tokio::io::AsyncReadExt;
    let deadline = tokio::time::Instant::now() + LINGER_TIME;
    let mut buffer = vec![0u8; LINGER_BUFFER];
    let mut read = 0u64;
    while read < LINGER_BYTES {
        match tokio::time::timeout_at(deadline, io.read(&mut buffer)).await {
            Ok(Ok(n)) if n > 0 => read += n as u64,
            _ => return,
        }
    }
}

/// A connection with its framing guard, closed politely.
fn polite<I>(io: I, places: &'static LingerPlaces) -> (Guarded<Lingering<I>>, FramingWatch)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let watch = FramingWatch::default();
    let lingering = Lingering::new(io, watch.clone(), places);
    (Guarded::with_watch(lingering, watch.clone()), watch)
}

async fn connection<I>(
    server: Arc<Server>,
    io: I,
    peer: SocketAddr,
    tls: bool,
    server_name: Option<String>,
    mut stop: watch::Receiver<bool>,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // The guard sees the bytes before the HTTP library does.
    let (guarded, watch) = polite(io, &LINGERING);
    let info = ConnInfo::new(peer, tls)
        .server_name(server_name)
        .framing(watch.clone());
    let service = service_fn(move |request: Request<Incoming>| {
        let server = Arc::clone(&server);
        let info = info.clone();
        let watch = watch.clone();
        async move {
            let response = server.handle(request, info).await;
            // An upgraded connection no longer carries HTTP: the guard
            // stops reading it, and it does not linger when it closes.
            if response.status() == StatusCode::SWITCHING_PROTOCOLS {
                watch.set_opaque();
            }
            Ok::<_, Infallible>(response)
        }
    });
    let conn = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .serve_connection(TokioIo::new(guarded), service)
        // WebSockets to instances pass through upgrades.
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        _ = conn.as_mut() => {}
        () = stopped(&mut stop) => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
    }
}

/// Accepts connections until `stop` turns true, then waits up to `limit`
/// for the open requests to finish.
pub async fn serve(
    server: Arc<Server>,
    listener: TcpListener,
    tls: Option<Arc<ServerConfig>>,
    mut stop: watch::Receiver<bool>,
    limit: Duration,
) {
    let acceptor = tls.map(TlsAcceptor::from);
    // Every connection holds a sender; the receiver ends when all are gone.
    let (open, mut all_closed) = mpsc::channel::<()>(1);
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = stopped(&mut stop) => break,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                // Out of file descriptors, most likely: wait, do not spin.
                tracing::warn!("accepting a connection failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let server = Arc::clone(&server);
        let acceptor = acceptor.clone();
        let stop = stop.clone();
        let open = open.clone();
        tokio::spawn(async move {
            let _open = open;
            match acceptor {
                Some(acceptor) => {
                    let handshake =
                        tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream));
                    if let Ok(Ok(stream)) = handshake.await {
                        let name = stream.get_ref().1.server_name().map(str::to_owned);
                        connection(server, stream, peer, true, name, stop).await;
                    }
                }
                None => connection(server, stream, peer, false, None, stop).await,
            }
        });
    }
    drop(listener);
    drop(open);
    if tokio::time::timeout(limit, all_closed.recv())
        .await
        .is_err()
    {
        tracing::info!("some connections were still open after {limit:?} and are cut");
    }
}

/// Keeps `rustls` linked to the provider chosen here even if another
/// crate of the program asks for the default one.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::CryptoProvider::install_default(ring::default_provider());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        map
    }

    const PEER: &str = "10.0.0.1:5000";

    #[test]
    fn only_a_request_straight_from_this_machine_counts_as_local() {
        let local: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let local6: SocketAddr = "[::1]:5000".parse().unwrap();
        assert!(straight_from_here(&headers(&[]), local, "localhost"));
        assert!(straight_from_here(&headers(&[]), local6, "127.0.0.1"));
        // A proxy on this machine forwards for someone else.
        for name in FORWARDING {
            let h = headers(&[(name, "203.0.113.9")]);
            assert!(!straight_from_here(&h, local, "localhost"), "{name}");
        }
        // Another peer, or a Hub named for the network.
        assert!(!straight_from_here(
            &headers(&[]),
            PEER.parse().unwrap(),
            "localhost"
        ));
        assert!(!straight_from_here(&headers(&[]), local, "hub.example.com"));
    }

    #[test]
    fn forwarded_headers_from_a_stranger_are_discarded() {
        let h = headers(&[
            ("x-forwarded-for", "203.0.113.9"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "hub.example.com"),
        ]);
        let (client, https, host) = client_of(&h, PEER.parse().unwrap(), false, &[]);
        assert_eq!(client, "10.0.0.1".parse::<IpAddr>().unwrap());
        assert!(!https);
        assert_eq!(host, None);
    }

    #[test]
    fn a_trusted_proxy_reports_the_client_the_scheme_and_the_host() {
        let trusted: Vec<TrustedProxy> =
            vec!["10.0.0.1".parse().unwrap(), "10.0.0.2".parse().unwrap()];
        let h = headers(&[
            // The left-most entry is whatever the client claimed.
            ("x-forwarded-for", "198.51.100.7, 203.0.113.9, 10.0.0.2"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "hub.example.com"),
        ]);
        let (client, https, host) = client_of(&h, PEER.parse().unwrap(), false, &trusted);
        assert_eq!(client, "203.0.113.9".parse::<IpAddr>().unwrap());
        assert!(https);
        assert_eq!(host.as_deref(), Some("hub.example.com"));
        // Without the headers, the proxy itself is the client.
        let (client, https, host) =
            client_of(&HeaderMap::new(), PEER.parse().unwrap(), false, &trusted);
        assert_eq!(client, "10.0.0.1".parse::<IpAddr>().unwrap());
        assert!(!https);
        assert_eq!(host, None);
    }

    #[test]
    fn hub_responses_carry_the_security_headers_and_keep_a_page_s_own_policy() {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'sha256-x'".parse().unwrap(),
        );
        secure(&mut h, true);
        assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(h[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(h["cross-origin-opener-policy"], "same-origin");
        assert_eq!(h[header::REFERRER_POLICY], "same-origin");
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert!(
            h[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("sha256-x")
        );
        assert!(h.contains_key(header::STRICT_TRANSPORT_SECURITY));
        let mut plain = HeaderMap::new();
        secure(&mut plain, false);
        assert!(!plain.contains_key(header::STRICT_TRANSPORT_SECURITY));
        assert_eq!(
            plain[header::CONTENT_SECURITY_POLICY],
            "default-src 'none'; frame-ancestors 'none'"
        );
    }

    /// Serves connections on a port of its own as the Hub's listener does,
    /// with an answer that never reads the request body.
    async fn refusing_server(places: &'static LingerPlaces) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let (guarded, _) = polite(stream, places);
                    let service = service_fn(|_: Request<Incoming>| async {
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::BAD_REQUEST)
                                .body(Body::from("no"))
                                .unwrap(),
                        )
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(guarded), service)
                        .await;
                });
            }
        });
        address
    }

    /// Whether the server end of the connection is closed within `within`:
    /// what is written then is answered with a reset. A lingering
    /// connection reads it instead.
    async fn closed_within(stream: &mut tokio::net::TcpStream, within: Duration) -> bool {
        use tokio::io::AsyncWriteExt;
        let deadline = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < deadline {
            if stream.write_all(&[0u8; 1024]).await.is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(tokio::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_idle_connection_closed_by_the_hub_does_not_linger() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        static PLACES: LingerPlaces = LingerPlaces::new(4);
        let address = refusing_server(&PLACES).await;
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 400"));
        let started = std::time::Instant::now();
        assert!(
            closed_within(&mut stream, Duration::from_secs(2)).await,
            "the connection lingered"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(PLACES.open(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_body_left_unread_lingers_up_to_the_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        static PLACES: LingerPlaces = LingerPlaces::new(2);
        let address = refusing_server(&PLACES).await;
        let head = b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1000000\r\n\
                     Connection: close\r\n\r\n0123456789";
        let mut lingering = Vec::new();
        for n in 1..=2 {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream.write_all(head).await.unwrap();
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).await.unwrap();
            assert!(answer.starts_with(b"HTTP/1.1 400"));
            wait_for("the connection lingers", || PLACES.open() == n).await;
            lingering.push(stream);
        }
        // The cap is reached: the next one is closed at once.
        let mut third = tokio::net::TcpStream::connect(address).await.unwrap();
        third.write_all(head).await.unwrap();
        assert!(closed_within(&mut third, Duration::from_secs(3)).await);
        assert_eq!(PLACES.open(), 2);
        // The two that linger still take what is sent.
        for stream in &mut lingering {
            assert!(!closed_within(stream, Duration::from_millis(300)).await);
        }
        // When their clients close, the places are given back.
        drop(lingering);
        wait_for("the places were given back", || PLACES.open() == 0).await;
    }

    /// Piece 6.3-C: `/.openseat-hub/node` answers the node's name, which
    /// a request through the ingress reads to know which replica it
    /// reached; without a name the address is not one of the health
    /// addresses.
    #[tokio::test]
    async fn the_node_address_answers_the_node_s_name() {
        use http_body_util::BodyExt;
        let plain = Health::start(|| async { true }, Duration::from_secs(60));
        let request = || {
            Request::builder()
                .uri(crate::sticky::NODE_PATH)
                .body(())
                .unwrap()
        };
        assert!(plain.answer(&request()).is_none());
        let named = Health::start(|| async { true }, Duration::from_secs(60)).with_node("hub-1");
        let answer = named.answer(&request()).unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"hub-1\n");
        let post = Request::builder()
            .method("POST")
            .uri(crate::sticky::NODE_PATH)
            .body(())
            .unwrap();
        assert_eq!(
            named.answer(&post).unwrap().status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    /// C103: `/ready` answers `200`, `404` or `503` as the gate says, and
    /// `503` whatever it says once the database has not answered for
    /// `access.max_stale`; `/live` answers `200` throughout.
    #[tokio::test]
    async fn ready_answers_two_hundred_four_o_four_or_five_o_three() {
        use std::sync::Mutex;
        let said = Arc::new(Mutex::new(Ready::Yes));
        let gate = Arc::clone(&said);
        let health = Health::start(|| async { true }, Duration::from_secs(60))
            .with_gate(Arc::new(move || *gate.lock().unwrap()));
        let status = |path: &str| {
            let request = Request::builder().uri(path).body(()).unwrap();
            health.answer(&request).unwrap().status()
        };
        for (answer, code) in [
            (Ready::Yes, StatusCode::OK),
            (Ready::KeepOnly, StatusCode::NOT_FOUND),
            (Ready::No, StatusCode::SERVICE_UNAVAILABLE),
        ] {
            *said.lock().unwrap() = answer;
            assert_eq!(status(READY_PATH), code, "{answer:?}");
            assert_eq!(health.is_ready(), answer == Ready::Yes);
            assert_eq!(status(LIVE_PATH), StatusCode::OK);
        }
        // `/serving` knows only up and down: `200` while the serving gate
        // says yes (an active or a draining member), `503` otherwise, and
        // `503` whatever it says once the database did not answer in time
        // (piece 5.2e1, C80).
        let serves = Arc::new(Mutex::new(true));
        let gate = Arc::clone(&serves);
        let serving = Health::start(|| async { true }, Duration::from_secs(60))
            .with_gate(Arc::new(|| Ready::KeepOnly))
            .with_serving_gate(Arc::new(move || *gate.lock().unwrap()));
        let status_of = |path: &str| {
            let request = Request::builder().uri(path).body(()).unwrap();
            serving.answer(&request).unwrap().status()
        };
        assert_eq!(status_of(SERVING_PATH), StatusCode::OK);
        assert_eq!(status_of(READY_PATH), StatusCode::NOT_FOUND);
        *serves.lock().unwrap() = false;
        assert_eq!(status_of(SERVING_PATH), StatusCode::SERVICE_UNAVAILABLE);
        let stale_serving =
            Health::start(|| async { false }, Duration::ZERO).with_serving_gate(Arc::new(|| true));
        tokio::time::sleep(Duration::from_millis(5)).await;
        let request = Request::builder().uri(SERVING_PATH).body(()).unwrap();
        assert_eq!(
            stale_serving.answer(&request).unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        // The database did not answer in time: 503, not 404.
        let stale = Health::start(|| async { false }, Duration::ZERO)
            .with_gate(Arc::new(|| Ready::KeepOnly));
        tokio::time::sleep(Duration::from_millis(5)).await;
        let request = Request::builder().uri(READY_PATH).body(()).unwrap();
        assert_eq!(
            stale.answer(&request).unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
