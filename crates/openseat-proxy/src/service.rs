//! Handling a request for a space host: the entry point of the proxy.
//!
//! The order is that of the core specification, section 10: refuse what
//! is malformed, resolve the space, serve the reserved path, apply the
//! origin rule, authenticate, authorise, ask for a slot, rewrite and
//! forward, and stream the answer.

use crate::content_session::{self, CALLBACK_PATH, CookieKind, Cookies};
use crate::elsewhere;
use crate::forward::{self, BoxError, Finish, ProxyBody, Tracked};
use crate::framing::FramingWatch;
use crate::pages::{self, Page, PageText};
use crate::resolve::{
    self, ContentPathError, HostError, PathError, Resolved, SpaceResolver, SpaceRoute,
};
use crate::slots::{Connector, DispatcherSlots, Grant, Slot, Slots};
use crate::upgrade::{self, OpenAddresses, WebSocketOptions};
use crate::{framing, origin, rewrite, static_output};
use bytes::Bytes;
use http::header::{
    AUTHORIZATION, CONNECTION, HOST, HeaderValue, LOCATION, ORIGIN, WWW_AUTHENTICATE,
};
use http::{Method, Request, Response, StatusCode, Version};
use http_body_util::{BodyExt, Limited};
use hyper::body::Body;
use hyper_util::rt::TokioIo;
use openseat_dispatch::Dispatcher;
use openseat_telemetry::metrics::spans;
use openseat_telemetry::{Metrics, request_id};
use openseat_types::api::meta::ContentMode;
use openseat_types::api::tokens::is_connect_token_shape;
use openseat_types::config::{HubConfig, TrustedProxy};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::params::VariantName;
use openseat_types::ports::{
    AccessDecider, AccessDecision, ContentSessionValue, Credential, OutputLocator, SessionScope,
    Signer, StaticContent, TokenValue, Viewer, Visitor,
};
use openseat_types::settings::Identity;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;
use tracing::Instrument;

/// How many different pieces of the shape of a Connect key one request's
/// `Authorization` may hold and still be passed to the application.
const MAX_CHECKED_KEYS: usize = 4;

/// What a request is told of a space that no account owns, with
/// [`ErrorCode::NodeSpaceElsewhere`]: this release does not serve it.
pub const NO_ACCOUNT_OWNS_IT: &str = "This space belongs to a galaxy, or to an owner this node cannot read. A node of a newer release serves it. Try again in a moment, or when every node of the Hub runs that release.";

/// What the listener knows about the connection a request came on.
#[derive(Clone, Debug)]
pub struct ConnInfo {
    /// The address of the peer of the connection.
    pub peer: SocketAddr,
    /// Whether the connection itself is TLS.
    pub tls: bool,
    /// The watch of the connection's [`framing::Guarded`] wrapper. Without
    /// it only the framing checks on parsed headers are made.
    pub framing: Option<FramingWatch>,
    /// The server name the client sent in the TLS handshake.
    pub server_name: Option<String>,
}

impl ConnInfo {
    pub fn new(peer: SocketAddr, tls: bool) -> Self {
        Self {
            peer,
            tls,
            framing: None,
            server_name: None,
        }
    }

    /// States the server name of the TLS handshake.
    #[must_use]
    pub fn server_name(mut self, name: Option<String>) -> Self {
        self.server_name = name;
        self
    }

    #[must_use]
    pub fn framing(mut self, watch: FramingWatch) -> Self {
        self.framing = Some(watch);
        self
    }
}

/// The server settings the proxy needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyConfig {
    /// `content.domain`: spaces are served at `<space>.<domain>`.
    pub content_domain: String,
    /// `content.mode = "same-origin"`: the Hub's own host. Spaces are then
    /// served on it under `/s/<space>/`, and no host is a space host.
    /// For development only.
    pub same_origin_host: Option<String>,
    /// `content.mode = "host"`: the content host. Every space is then
    /// served on it, the address made from its name under `/s/<space>/`
    /// and an alias under `/<alias>/`, and no other host is a space host.
    pub content_host: Option<String>,
    /// The Hub's origin, such as `https://hub.example.com`. In `host` mode
    /// the callback of the content-session flow is a form that only a
    /// page of this origin may post. Unset: no such form is taken.
    pub hub_origin: Option<String>,
    /// `server.trusted_proxies`.
    pub trusted_proxies: Vec<TrustedProxy>,
    /// `server.forwarded_host`: whether `X-Forwarded-Host` from a trusted
    /// peer is believed.
    pub forwarded_host: bool,
    /// `server.allow_insecure_cookies`.
    pub allow_insecure_cookies: bool,
    /// Whether custom domains are on: a host that is not a content host
    /// is then looked up as a domain. The listener has already decided
    /// that such a request may be served.
    pub custom_domains: bool,
    pub websocket: WebSocketOptions,
    /// The `Retry-After` of a `503` that is not the dispatcher's.
    pub retry_after: Duration,
    /// `cluster.balancer_cookie`: the name of the cookie the balancer
    /// routes by (C110). An application's cookie of that name is removed
    /// from its answers, and a node that does not hold a space sends a
    /// browser to the holder with it.
    pub balancer_cookie: Option<String>,
}

impl ProxyConfig {
    pub fn new(content_domain: impl Into<String>) -> Self {
        Self {
            content_domain: content_domain.into(),
            same_origin_host: None,
            content_host: None,
            hub_origin: None,
            trusted_proxies: Vec::new(),
            forwarded_host: true,
            allow_insecure_cookies: false,
            custom_domains: false,
            websocket: WebSocketOptions::default(),
            retry_after: Duration::from_secs(10),
            balancer_cookie: None,
        }
    }

    /// The settings of the development mode in which spaces are served
    /// under `/s/<space>/` on `hub_host`.
    pub fn same_origin(hub_host: impl Into<String>) -> Self {
        Self {
            same_origin_host: Some(hub_host.into()),
            ..Self::new("")
        }
    }

    /// The settings of `host` mode: every space under a path of
    /// `content_host`.
    pub fn host_mode(content_host: impl Into<String>) -> Self {
        Self {
            content_host: Some(content_host.into()),
            ..Self::new("")
        }
    }

    /// States the Hub's origin.
    #[must_use]
    pub fn with_hub_origin(mut self, origin: impl Into<String>) -> Self {
        self.hub_origin = Some(origin.into());
        self
    }

    /// From the server configuration, without the Hub's origin. Without a
    /// content domain no host is a space host.
    pub fn from_config(config: &HubConfig) -> Self {
        let base = match config.content.mode {
            ContentMode::Subdomain => Self::new(config.content.domain.clone().unwrap_or_default()),
            ContentMode::SameOrigin => Self::same_origin(config.server.hub_host.clone()),
            ContentMode::Host => Self::host_mode(config.content.host.clone().unwrap_or_default()),
        };
        Self {
            trusted_proxies: config.server.trusted_proxies.clone(),
            forwarded_host: config.server.forwarded_host,
            allow_insecure_cookies: config.server.allow_insecure_cookies,
            custom_domains: !config.content.custom_domains.is_off(),
            balancer_cookie: config.cluster.balancer_cookie.clone(),
            ..base
        }
    }
}

struct Inner {
    slots: Arc<dyn Slots>,
    access: Arc<dyn AccessDecider>,
    signer: Arc<dyn Signer>,
    resolver: Arc<dyn SpaceResolver>,
    config: ProxyConfig,
    cookies: Cookies<'static>,
    metrics: Option<Metrics>,
    /// Where the outputs of job-kind spaces are. Unset: every space is
    /// forwarded to an instance.
    outputs: OnceLock<Arc<dyn OutputLocator>>,
    /// The aliases with open WebSockets. Unset: none is watched.
    open: OnceLock<Arc<OpenAddresses>>,
    /// What the balancer's cookie holds when it is not a node's name
    /// (stage 6, piece 6.3-C). Unset: the holder's name.
    route: OnceLock<Arc<dyn elsewhere::BalancerRoute>>,
    /// The spaces whose application was seen to set a `__Host-` cookie
    /// under a path prefix: the log says so once for each.
    host_cookies: std::sync::Mutex<std::collections::HashSet<openseat_types::id::SpaceId>>,
}

/// The proxy. Cheap to clone; one serves every connection.
#[derive(Clone)]
pub struct ProxyService {
    inner: Arc<Inner>,
}

/// What is known about a request while it is handled.
struct Rq {
    id: String,
    method: Method,
    /// The client is a browser asking for a page: errors are pages.
    html: bool,
    /// The space's name once it is known; before that, nothing.
    space: Option<String>,
    started: Instant,
}

/// A response, and whether its request is counted later, when its body
/// has ended.
struct Answer {
    response: Response<ProxyBody>,
    counted_later: bool,
}

impl From<Response<ProxyBody>> for Answer {
    fn from(response: Response<ProxyBody>) -> Self {
        Self {
            response,
            counted_later: false,
        }
    }
}

impl ProxyService {
    /// The proxy over the dispatcher. `connector` opens the connection to
    /// the instance of a lease; the hub implements it with the backend.
    pub fn new(
        dispatcher: Arc<Dispatcher>,
        connector: Arc<dyn Connector>,
        access: Arc<dyn AccessDecider>,
        signer: Arc<dyn Signer>,
        resolver: Arc<dyn SpaceResolver>,
        config: ProxyConfig,
        metrics: Option<Metrics>,
    ) -> Self {
        Self::with_slots(
            Arc::new(DispatcherSlots::new(dispatcher, connector)),
            access,
            signer,
            resolver,
            config,
            metrics,
        )
    }

    /// The proxy over any source of slots.
    pub fn with_slots(
        slots: Arc<dyn Slots>,
        access: Arc<dyn AccessDecider>,
        signer: Arc<dyn Signer>,
        resolver: Arc<dyn SpaceResolver>,
        config: ProxyConfig,
        metrics: Option<Metrics>,
    ) -> Self {
        let cookies = Cookies::new(config.allow_insecure_cookies);
        Self {
            inner: Arc::new(Inner {
                slots,
                access,
                signer,
                resolver,
                config,
                cookies,
                metrics,
                outputs: OnceLock::new(),
                open: OnceLock::new(),
                route: OnceLock::new(),
                host_cookies: Default::default(),
            }),
        }
    }

    /// Makes the proxy serve the published output of scripts and
    /// documents. The first call counts; the hub makes it once, before
    /// it listens.
    pub fn serve_outputs(&self, outputs: Arc<dyn OutputLocator>) {
        let _ = self.inner.outputs.set(outputs);
    }

    /// Makes the proxy close the WebSockets that are open through an alias
    /// when `open` is told that the alias was removed. The first call
    /// counts.
    pub fn close_with(&self, open: Arc<OpenAddresses>) {
        let _ = self.inner.open.set(open);
    }

    /// Makes the balancer's cookie hold what `route` computes for a node,
    /// in place of the node's name, and lets a draining node send a
    /// browser it does not keep to an active node (stage 6, piece 6.3-C;
    /// C63). The first call counts.
    pub fn route_with(&self, route: Arc<dyn elsewhere::BalancerRoute>) {
        let _ = self.inner.route.set(route);
    }

    /// The host of a redirect to the space itself: its own host, never a
    /// forwarded header, with the port the browser used when the request's
    /// own `Host` names the same host.
    fn space_host(&self, label: &str, at_domain: bool, host_of_request: &str) -> String {
        let mut host = if at_domain {
            label.to_owned()
        } else {
            format!("{label}.{}", self.inner.config.content_domain)
        };
        if let Some((_, port)) = host_of_request.rsplit_once(':')
            && !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && resolve::normalize_host(host_of_request) == resolve::normalize_host(&host)
        {
            host = format!("{host}:{port}");
        }
        host
    }

    /// Whether a host is a space host: one label under the content
    /// domain, or in `host` mode the content host. The listener sends
    /// such requests here. In `same-origin` mode no host is one; see
    /// [`ProxyService::is_space_path`].
    pub fn is_space_host(&self, host: &str) -> bool {
        if let Some(content_host) = &self.inner.config.content_host {
            let asked = resolve::normalize_host(host);
            return asked.is_some() && asked == resolve::normalize_host(content_host);
        }
        self.inner.config.same_origin_host.is_none()
            && !matches!(
                resolve::space_of_host(host, &self.inner.config.content_domain),
                Err(HostError::NotContentHost)
            )
    }

    /// The host as a custom domain may be named, when custom domains are
    /// on: lower case, without the port. `None` for a host that cannot be
    /// one.
    fn domain_of(&self, host: &str) -> Option<String> {
        if !self.inner.config.custom_domains {
            return None;
        }
        resolve::normalize_host(host).filter(|name| name.contains('.') && !name.starts_with('['))
    }

    /// Whether, in `same-origin` mode, a path of the Hub's host is a
    /// space's: everything under `/s/<something>`. The listener sends
    /// such requests here and keeps every other path for the Hub.
    pub fn is_space_path(&self, path: &str) -> bool {
        self.inner.config.same_origin_host.is_some() && resolve::is_space_path(path)
    }

    /// Answers one request for a space host. It never fails: every
    /// failure is a response.
    ///
    /// The connection must be served with upgrades enabled, or WebSockets
    /// cannot pass.
    pub async fn handle<B>(&self, request: Request<B>, conn: ConnInfo) -> Response<ProxyBody>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        let incoming = request
            .headers()
            .get(request_id::HEADER)
            .and_then(|value| value.to_str().ok());
        let mut rq = Rq {
            id: request_id::accept_or_generate(incoming),
            method: request.method().clone(),
            html: pages::prefers_html(request.headers()),
            space: None,
            started: Instant::now(),
        };
        let span = tracing::info_span!(
            "proxy.request",
            otel.name = spans::PROXY_REQUEST,
            request_id = %rq.id,
            openseat.space = tracing::field::Empty,
            openseat.instance = tracing::field::Empty,
            openseat.slot_wait_ms = tracing::field::Empty,
        );
        let Answer {
            mut response,
            counted_later,
        } = self.route(request, conn, &mut rq).instrument(span).await;
        if let Ok(value) = HeaderValue::from_str(&rq.id) {
            response.headers_mut().insert(rewrite::REQUEST_ID, value);
        }
        if !counted_later && let Some(metrics) = &self.inner.metrics {
            metrics.request(
                rq.started.elapsed(),
                rq.method.as_str(),
                response.status().as_u16(),
                rq.space.as_deref(),
            );
        }
        response
    }

    /// An error as the client can read it: a page for a browser, JSON for
    /// anything else.
    fn fail(
        &self,
        rq: &Rq,
        page: Page,
        status: StatusCode,
        error: Error,
        retry: Option<Duration>,
    ) -> Response<ProxyBody> {
        if rq.html {
            let text = PageText {
                space: rq.space.as_deref().unwrap_or(""),
                message: &error.message,
                request_id: &rq.id,
                retry_s: retry.map_or(2, |r| r.as_secs()),
            };
            pages::html(page, status, &text, retry)
        } else {
            pages::json(status, error, &rq.id, retry)
        }
    }

    /// The answer of a node that does not hold the space (C75, C98).
    fn held_elsewhere(
        &self,
        rq: &Rq,
        refusal: openseat_dispatch::Refusal,
        holder: &str,
        answered: elsewhere::Answer,
    ) -> Response<ProxyBody> {
        match answered {
            elsewhere::Answer::Redirect { location, cookies } => self.redirect(&location, cookies),
            elsewhere::Answer::Refuse => {
                let error = Error::new(refusal.code, refusal.message);
                let mut response = self.fail(
                    rq,
                    Page::Error,
                    StatusCode::SERVICE_UNAVAILABLE,
                    error,
                    Some(refusal.retry_after),
                );
                if let Ok(value) = HeaderValue::from_str(holder) {
                    response.headers_mut().insert(
                        http::header::HeaderName::from_static(elsewhere::HOLDER_HEADER),
                        value,
                    );
                }
                response
            }
        }
    }

    /// A `307` to `location` that sets `cookies`, never kept by a cache.
    fn redirect(&self, location: &str, cookies: Vec<String>) -> Response<ProxyBody> {
        let mut response = Response::new(pages::empty_body());
        *response.status_mut() = StatusCode::TEMPORARY_REDIRECT;
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(location) {
            headers.insert(LOCATION, value);
        }
        headers.insert(
            http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        for cookie in cookies {
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                headers.append(http::header::SET_COOKIE, value);
            }
        }
        response
    }

    fn fail_code(
        &self,
        rq: &Rq,
        page: Page,
        code: ErrorCode,
        message: &str,
    ) -> Response<ProxyBody> {
        let status = code
            .http_status()
            .and_then(|s| StatusCode::from_u16(s).ok())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry =
            (status == StatusCode::SERVICE_UNAVAILABLE).then_some(self.inner.config.retry_after);
        self.fail(rq, page, status, Error::new(code, message), retry)
    }

    async fn route<B>(&self, mut request: Request<B>, conn: ConnInfo, rq: &mut Rq) -> Answer
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        let inner = &*self.inner;

        // 1. Framing. After a violation the connection is closed: nothing
        // that follows on it can be trusted.
        let violation = conn
            .framing
            .as_ref()
            .and_then(FramingWatch::violation)
            .or_else(|| framing::check_headers(request.headers()).err());
        if let Some(violation) = violation {
            let mut response = self.fail_code(
                rq,
                Page::Error,
                ErrorCode::RequestInvalid,
                violation.message(),
            );
            response
                .headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));
            return response.into();
        }
        if request.method() == Method::CONNECT {
            return self
                .fail_code(
                    rq,
                    Page::Error,
                    ErrorCode::RequestInvalid,
                    "CONNECT is not supported on a space's address.",
                )
                .into();
        }
        // A dot segment or a backslash, plain or encoded, is refused in
        // every mode, before anything reads the path: the application, or
        // a server before it, could take it for another path than the one
        // checked here, and reach `/.openseat/` that way.
        if content_session::has_dot_segment_or_backslash(request.uri().path()) {
            return self
                .fail_code(
                    rq,
                    Page::Error,
                    ErrorCode::RequestInvalid,
                    "The request's path is not valid: it has a backslash or a dot segment.",
                )
                .into();
        }

        // 2. The host, and who the client is.
        let host = match request_host(&request) {
            Some(host) => host,
            None => {
                return self
                    .fail_code(
                        rq,
                        Page::Error,
                        ErrorCode::RequestInvalid,
                        "The request must name exactly one host.",
                    )
                    .into();
            }
        };
        let host_of_request = host.clone();
        let mut forwarded = forward::forwarded(
            request.headers(),
            conn.peer.ip(),
            conn.tls,
            &host,
            &inner.config.trusted_proxies,
        );
        if !inner.config.forwarded_host {
            forwarded.host.clone_from(&host);
        }
        let https = forwarded.https;

        // 3. The space: named by the host, or in `same-origin` mode by
        // the path on the Hub's own host.
        let misdirected = |rq: &Rq| {
            let error = Error::new(
                ErrorCode::RequestNotFound,
                "This server does not serve the host that was asked for.",
            );
            self.fail(
                rq,
                Page::Error,
                StatusCode::MISDIRECTED_REQUEST,
                error,
                None,
            )
        };
        // `base` is the path prefix of the space, empty at the root of a
        // host; `path` is the path inside the space, which the instance
        // is asked for.
        // `alias_path` says, in `host` mode, which of the two forms the
        // path has; the address found must be of that kind.
        let mut alias_path = None;
        // Whether the host is a custom domain: a host of its own, which
        // the listener let through.
        let mut at_domain = false;
        let shared_host = inner
            .config
            .content_host
            .as_ref()
            .or(inner.config.same_origin_host.as_ref());
        let (label, base, path) = match shared_host {
            None => match resolve::space_of_host(&forwarded.host, &inner.config.content_domain) {
                Ok(label) => (
                    label.as_str().to_owned(),
                    String::new(),
                    request.uri().path().to_owned(),
                ),
                Err(HostError::NotContentHost) => match self.domain_of(&forwarded.host) {
                    Some(domain) => {
                        at_domain = true;
                        (domain, String::new(), request.uri().path().to_owned())
                    }
                    None => return misdirected(rq).into(),
                },
                Err(HostError::NoSuchSpace) => return self.no_space(rq).into(),
            },
            Some(content_host) if inner.config.content_host.is_some() => {
                let asked = resolve::normalize_host(&forwarded.host);
                if asked.is_none() || asked != resolve::normalize_host(content_host) {
                    match self.domain_of(&forwarded.host) {
                        Some(domain) => {
                            at_domain = true;
                            (domain, String::new(), request.uri().path().to_owned())
                        }
                        None => return misdirected(rq).into(),
                    }
                } else {
                    // The root's reserved path is the Hub's: the end of the
                    // content-session flow. It is no space's and is never
                    // forwarded.
                    if content_session::is_reserved(request.uri().path()) {
                        return self.host_reserved(request, rq, https).await.into();
                    }
                    match resolve::address_of_content_path(request.uri().path()) {
                        Ok(found) => {
                            alias_path = Some(found.alias);
                            (found.address.as_str().to_owned(), found.base, found.rest)
                        }
                        Err(ContentPathError::NotNormal) => {
                            return self
                                .fail_code(
                                    rq,
                                    Page::Error,
                                    ErrorCode::RequestInvalid,
                                    "The request's path is not valid: it has an encoded separator or a dot segment.",
                                )
                                .into();
                        }
                        Err(ContentPathError::NoSuchSpace) => return self.no_space(rq).into(),
                    }
                }
            }
            Some(hub_host) => {
                let asked = resolve::normalize_host(&forwarded.host);
                if asked.is_none() || asked != resolve::normalize_host(hub_host) {
                    return misdirected(rq).into();
                }
                match resolve::space_of_path(request.uri().path()) {
                    Ok(found) => (found.name.as_str().to_owned(), found.base, found.rest),
                    Err(PathError::NotSpacePath | PathError::NoSuchSpace) => {
                        return self.no_space(rq).into();
                    }
                }
            }
        };
        let route = match inner.resolver.resolve(&label).await {
            Resolved::Found(route) => route,
            // A domain that is no space's is a host this server does not
            // serve: one that was removed reaches no space.
            Resolved::NotFound if at_domain => return misdirected(rq).into(),
            Resolved::NotFound => return self.no_space(rq).into(),
            Resolved::Unavailable => {
                return self
                    .fail_code(
                        rq,
                        Page::Error,
                        ErrorCode::StorageDatabaseUnavailable,
                        "The Hub cannot look up this space at the moment. Try again shortly.",
                    )
                    .into();
            }
        };
        if at_domain != route.domain {
            return self.no_space(rq).into();
        }
        // On the content host the address made from a name is under
        // `/s/`, and an alias is not: each address has one path.
        if alias_path.is_some_and(|alias| alias != route.alias) {
            return self.no_space(rq).into();
        }
        // In `host` mode a space with a custom domain is served there
        // only, never on the content host it shares with every other
        // space; also while its domain cannot be served.
        if alias_path.is_some() && route.has_domain {
            return self.no_space(rq).into();
        }
        rq.space = Some(route.name.as_str().to_owned());
        tracing::Span::current().record("openseat.space", route.name.as_str());

        // A path that begins with two slashes is, to a browser that is
        // sent there by a redirect, another host. An application that
        // answers `/x` with a redirect to `/x/` would send `//evil.example/x`
        // on to `evil.example`, so no such path is forwarded: there is nothing
        // there, on a host of its own as under a prefix.
        if path.starts_with("//") {
            return self.nothing_here(rq).into();
        }

        // Under a path prefix the space's front page is `<prefix>/`. A
        // page at `<prefix>` would resolve its relative links against the
        // parent directory, outside the space.
        if path.is_empty() {
            let mut target = format!("{base}/");
            if let Some(query) = request.uri().query() {
                target.push('?');
                target.push_str(query);
            }
            return match redirect_permanently(&target) {
                Some(response) => response,
                None => self.no_space(rq),
            }
            .into();
        }
        let cookies = if inner.config.content_host.is_some() && !route.domain {
            inner.cookies.on_content_host(&base, route.space_id)
        } else {
            inner.cookies.under(&base)
        };
        let at = route.place();

        // 4. The reserved path is the Hub's and is never forwarded. A
        // variant's output is under it, and is served after the origin
        // and access checks, like the space's own output (C17).
        let variant = content_session::variant_path(&path);
        if variant.is_none() && content_session::is_reserved(&path) {
            return self
                .reserved(&request, rq, &route, &path, cookies, https)
                .await
                .into();
        }

        // 5. The origin rule.
        let websocket = upgrade::is_websocket(request.method(), request.headers());
        if origin::is_checked(request.method(), websocket) {
            let own = origin::own(https, &forwarded.host);
            // The space's own origins are those of its addresses that can
            // be served, beside the one the request came to. In `host` mode
            // a space with a domain is not served on the content host, so
            // the origin every space there shares is never its own.
            let shared = inner
                .config
                .content_host
                .as_deref()
                .filter(|_| route.has_domain);
            let accepted: Vec<String> = route
                .own_origins
                .iter()
                .filter(|origin| shared.is_none_or(|host| !origin_is_of(origin, host)))
                .chain(&route.allowed_origins)
                .cloned()
                .collect();
            if !origin::is_allowed(request.headers(), own.as_deref(), &accepted) {
                return self
                    .fail_code(
                        rq,
                        Page::Denied,
                        ErrorCode::AuthOriginRefused,
                        "The request comes from a page of another site, and this space does not accept requests from it.",
                    )
                    .into();
            }
        }

        // 6. Who is asking. A token in `X-OpenSeat-Auth` comes before a
        // Hub token in `Authorization` and before the session cookie; one
        // that is not good is refused, never taken for no credential.
        let alt = rewrite::alt_auth(request.headers());
        let alt_present = alt != rewrite::AltAuth::Absent;
        let viewer = match alt {
            rewrite::AltAuth::Absent => self.viewer(&request, cookies, https, &route).await,
            rewrite::AltAuth::Malformed => return self.alt_refused(rq).into(),
            rewrite::AltAuth::Token(token) => {
                // Only a token of the Hub's form: a Connect key is not
                // looked up here, as in `Authorization`.
                let found = if is_connect_token_shape(token) {
                    None
                } else {
                    inner.access.token(&TokenValue::new(token)).await
                };
                match found {
                    Some(viewer) => Some(viewer),
                    None => return self.alt_refused(rq).into(),
                }
            }
        };

        // 7. Whether they may.
        let visitor = viewer.as_ref().map_or(Visitor::Anonymous, Visitor::Viewer);
        let page_request = request.method() == Method::GET && rq.html && !websocket;
        match inner.access.may_open(visitor, at).await {
            AccessDecision::Allow => {}
            AccessDecision::Unavailable => {
                return self
                    .fail_code(
                        rq,
                        Page::Error,
                        ErrorCode::StorageDatabaseUnavailable,
                        "The Hub cannot check access at the moment, because its database has been unreachable for too long. Try again shortly.",
                    )
                    .into();
            }
            AccessDecision::Deny if viewer.is_some() => {
                return self
                    .fail_code(
                        rq,
                        Page::Denied,
                        ErrorCode::AuthForbidden,
                        "You are signed in, but you do not have access to this space. Ask its owner to grant it.",
                    )
                    .into();
            }
            AccessDecision::Deny if page_request => {
                let target = request
                    .uri()
                    .path_and_query()
                    .map_or("/", |target| target.as_str());
                let begun =
                    content_session::begin(inner.access.as_ref(), cookies, at, target, https).await;
                return match begun {
                    Ok(response) => response,
                    Err(error) => self.fail_code(rq, Page::Error, error.code, &error.message),
                }
                .into();
            }
            AccessDecision::Deny => {
                let mut response = self.fail_code(
                    rq,
                    Page::Denied,
                    ErrorCode::AuthInvalidCredentials,
                    "This space needs sign-in. Send a Hub token in the Authorization header, or open the space in a browser.",
                );
                response
                    .headers_mut()
                    .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                return response.into();
            }
        }

        // A space that no account owns is served by a node of a newer
        // release (galaxies, DL-4): its files and its instances. No node
        // is known to send the browser to.
        if route.elsewhere {
            return self
                .fail_code(
                    rq,
                    Page::Error,
                    ErrorCode::NodeSpaceElsewhere,
                    NO_ACCOUNT_OWNS_IT,
                )
                .into();
        }

        // 8. A script or a document has no instance: its published
        // output is served as files. Access was checked just above, also
        // for a request that is answered with `304`. A variant's path is
        // answered here whatever the space is: it never reaches an
        // instance (C29).
        if let Some(variant) = variant {
            return self
                .variant_output(&request, rq, &route, &base, variant, viewer.is_none())
                .await
                .into();
        }
        if let Some(outputs) = inner.outputs.get() {
            let content = outputs.current(route.space_id, "");
            if content != StaticContent::NotAJob {
                // Open to everyone: a shared cache may keep the answer.
                let public = viewer.is_none()
                    || inner.access.may_open(Visitor::Anonymous, at).await == AccessDecision::Allow;
                return self
                    .static_output(&request, rq, &content, &base, &path, public)
                    .await
                    .into();
            }
        }

        // Which `Authorization` the application gets: its own when the
        // caller sent the Hub token apart, or when the space passes it. A
        // key the Hub knows is removed in both cases.
        let authorization = if alt_present || route.pass_authorization {
            self.passed_authorization(request.headers()).await
        } else {
            rewrite::AuthorizationRule::Hub
        };

        // 9. A node that drains behind a balancer that knows only up and
        // down keeps the browsers that carry its own cookie and sends a
        // new one, by its page request, to an active node (C80 mapped
        // onto Traefik, piece 6.3-C). Only where the space has a host of
        // its own, never for a space kept on one node (the route says),
        // and once: the loop cookie stops a second move.
        if page_request
            && shared_host.is_none()
            && let (Some(balancer), Some(name)) =
                (inner.route.get(), inner.config.balancer_cookie.as_deref())
            && let Some(moving) = balancer.moving_new(route.space_id).await
            && elsewhere::cookie_value(request.headers(), name).as_deref()
                != Some(moving.own.as_str())
        {
            let host = self.space_host(&label, at_domain, &host_of_request);
            let target = request
                .uri()
                .path_and_query()
                .map_or("/", |target| target.as_str())
                .to_owned();
            let answered = elsewhere::answer(&elsewhere::Arrival {
                balancer_cookie: Some(name),
                own_host: true,
                page: true,
                host: &host,
                target: &target,
                holder: &moving.to,
                value: None,
                looped: elsewhere::is_looped(request.headers()),
                secure: !inner.config.allow_insecure_cookies,
            });
            if let elsewhere::Answer::Redirect { location, cookies } = answered {
                return self.redirect(&location, cookies).into();
            }
        }

        // 10. A slot on an instance.
        let mut wanted = openseat_dispatch::Request {
            routing: cookies.read(request.headers(), CookieKind::Route, https),
            page: page_request,
            websocket,
            client: Some(forwarded.client.to_string()),
            ..Default::default()
        };
        if let Some(viewer) = &viewer {
            wanted = wanted.viewer(viewer);
        }
        let asked = Instant::now();
        let grant = inner.slots.acquire(route.space_id, wanted).await;
        tracing::Span::current()
            .record("openseat.slot_wait_ms", asked.elapsed().as_millis() as u64);
        let slot = match grant {
            Grant::Granted(slot) => slot,
            Grant::Wait(wait) => {
                let error = Error::new(
                    ErrorCode::SpaceAtCapacity,
                    "The application is starting. This usually takes a few seconds.",
                );
                return self
                    .fail(
                        rq,
                        Page::Starting,
                        StatusCode::SERVICE_UNAVAILABLE,
                        error,
                        Some(wait.retry_after),
                    )
                    .into();
            }
            Grant::Refused(refusal) => {
                if refusal.code == ErrorCode::NodeSpaceElsewhere
                    && let Some(holder) = refusal.holder.clone()
                {
                    // Another node holds the space (C75, C98, C110). The
                    // address is the space's own host, never a header.
                    let host = self.space_host(&label, at_domain, &host_of_request);
                    // The cookie's value for the holder: its name, or what
                    // the route computes for it (C63). A value that is not
                    // known now refuses, as without a cookie.
                    let value = match inner.route.get() {
                        Some(route) => route.value_for(&holder).await,
                        None => None,
                    };
                    let target = request
                        .uri()
                        .path_and_query()
                        .map_or("/", |target| target.as_str())
                        .to_owned();
                    let answered = elsewhere::answer(&elsewhere::Arrival {
                        balancer_cookie: inner.config.balancer_cookie.as_deref(),
                        own_host: shared_host.is_none(),
                        page: page_request,
                        host: &host,
                        target: &target,
                        holder: &holder,
                        value: value.as_deref(),
                        looped: elsewhere::is_looped(request.headers()),
                        secure: !inner.config.allow_insecure_cookies,
                    });
                    let answered = match answered {
                        elsewhere::Answer::Redirect { .. }
                            if inner.route.get().is_some() && value.is_none() =>
                        {
                            elsewhere::Answer::Refuse
                        }
                        answered => answered,
                    };
                    return self.held_elsewhere(rq, refusal, &holder, answered).into();
                }
                let page = match refusal.code {
                    ErrorCode::SpaceAtCapacity | ErrorCode::NodeAtCapacity => Page::Capacity,
                    _ => Page::Error,
                };
                let status = refusal
                    .code
                    .http_status()
                    .and_then(|s| StatusCode::from_u16(s).ok())
                    .unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
                let retry =
                    (status == StatusCode::SERVICE_UNAVAILABLE).then_some(refusal.retry_after);
                let error = Error::new(refusal.code, refusal.message);
                return self.fail(rq, page, status, error, retry).into();
            }
        };
        tracing::Span::current().record("openseat.instance", slot.instance_id().as_str());

        // 11. Rewrite and forward.
        let client_upgrade = websocket.then(|| hyper::upgrade::on(&mut request));
        let (mut parts, body) = request.into_parts();
        rewrite::request_headers(
            &mut parts.headers,
            &rewrite::Outgoing {
                viewer: viewer.as_ref(),
                identity_headers: route.identity == Identity::Header,
                // The signed identity token of the request's viewer, with
                // either `identity`: an instance started for one user
                // presents it on its Hub socket like any other (stage 2b
                // §5). Its user and groups stay in its environment only.
                identity_token: matches!(route.identity, Identity::Header | Identity::Start),
                space_id: route.space_id,
                signer: inner.signer.as_ref(),
                forwarded: &forwarded,
                prefix: &base,
                request_id: &rq.id,
                websocket,
                now_s: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
                authorization,
                connect_identity: route.connect_identity,
            },
        );
        if let Ok(value) = HeaderValue::from_str(&forwarded.host) {
            parts.headers.insert(HOST, value);
        }
        if let Some(name) = &route.base_path_header {
            crate::base_path::set(&mut parts.headers, name, &base);
        }
        // The instance is asked for the path inside the space: a prefix
        // is removed, unless the type's plan says it wants the path as the
        // browser wrote it, and is stated in `X-Forwarded-Prefix`.
        let stripped = !base.is_empty() && route.strip_prefix;
        let path = if stripped || base.is_empty() {
            path
        } else {
            format!("{base}{path}")
        };
        let target = match parts.uri.query() {
            Some(query) => format!("{path}?{query}"),
            None => path,
        };
        let mut upstream = Request::new(body.map_err(Into::into).boxed_unsync());
        *upstream.method_mut() = parts.method;
        *upstream.version_mut() = Version::HTTP_11;
        *upstream.headers_mut() = parts.headers;
        *upstream.uri_mut() = match target.parse() {
            Ok(uri) => uri,
            Err(_) => {
                return self
                    .fail_code(
                        rq,
                        Page::Error,
                        ErrorCode::RequestInvalid,
                        "The request's path is not valid.",
                    )
                    .into();
            }
        };

        let deadline = Instant::now() + route.request_timeout;
        let (response, connection) = match forward::send(slot.as_ref(), upstream, deadline).await {
            Ok(sent) => sent,
            Err(error) => return self.gateway(rq, &route, slot.as_ref(), &error).into(),
        };

        // 12. The answer.
        let mut set_cookies = Vec::new();
        if let Some(cookie) = slot
            .routing_value()
            .and_then(|value| cookies.set(CookieKind::Route, value, https))
        {
            set_cookies.push(cookie);
        }
        let status = response.status();
        let switching = status == StatusCode::SWITCHING_PROTOCOLS;
        let Some(client_upgrade) = client_upgrade.filter(|_| switching) else {
            if switching {
                // The request did not ask for another protocol.
                let error = forward::ForwardError::Failed("unexpected 101".to_owned());
                return self.gateway(rq, &route, slot.as_ref(), &error).into();
            }
            let (mut parts, body) = response.into_parts();
            if !base.is_empty() {
                self.confine(&mut parts.headers, &base, &route);
                let own = format!(
                    "{}/{}",
                    openseat_types::api::meta::SAME_ORIGIN_PREFIX,
                    route.name
                );
                rewrite::prefix_targets(
                    &mut parts.headers,
                    rewrite::Prefixes {
                        used: &base,
                        own: &own,
                        stripped,
                    },
                );
            }
            rewrite::response_headers(
                &mut parts.headers,
                &rq.id,
                &set_cookies,
                false,
                inner.config.balancer_cookie.as_deref(),
            );
            let finish = Finish {
                slot: Some(slot),
                connection: Some(connection),
                done: self.count_later(rq, status),
            };
            let body = Tracked::new(body, deadline, finish).boxed_unsync();
            return Answer {
                response: Response::from_parts(parts, body),
                counted_later: true,
            };
        };

        // A WebSocket. The instance has agreed; once the client has its
        // `101`, the two connections are joined until one of them closes.
        let mut response = response;
        let upstream_upgrade = hyper::upgrade::on(&mut response);
        if let Some(watch) = &conn.framing {
            watch.set_opaque();
        }
        let options = inner.config.websocket;
        // A WebSocket ends when the address it came in through stops
        // serving the space: an alias or a domain that is removed, or, in
        // `host` mode, an address on the content host once the space has a
        // custom domain.
        let watched = inner
            .open
            .get()
            .map(|open| (Arc::clone(open), open.watch(route.address_id)));
        let address_id = route.address_id;
        // A WebSocket also ends when the credential it was opened with
        // does: the content session (whose end is no later than its
        // sign-in session's, which a SAML provider may set) or the token.
        // The end is the one known at the upgrade; using the space does not
        // move it, so a browser that keeps the space open opens a new
        // WebSocket after it.
        let ends = viewer
            .as_ref()
            .and_then(|viewer| viewer.ends_at)
            .map(time_until);
        tokio::spawn(
            async move {
                let joined = tokio::try_join!(client_upgrade, upstream_upgrade);
                drop(connection);
                match joined {
                    Ok((client, upstream)) => {
                        let pump = upgrade::pump(
                            TokioIo::new(client),
                            TokioIo::new(upstream),
                            slot.as_ref(),
                            options,
                        );
                        let ended = async {
                            match ends {
                                Some(left) => tokio::time::sleep(left).await,
                                None => std::future::pending().await,
                            }
                        };
                        match &watched {
                            Some((_, closer)) => tokio::select! {
                                () = pump => {}
                                () = closer.closed() => {}
                                () = ended => {}
                            },
                            None => tokio::select! {
                                () = pump => {}
                                () = ended => {}
                            },
                        }
                    }
                    Err(error) => tracing::debug!(%error, "a WebSocket upgrade did not complete"),
                }
                if let Some((open, closer)) = watched {
                    open.done(address_id, closer);
                }
                // The slot is given back only now.
                drop(slot);
            }
            .in_current_span(),
        );
        let (mut parts, _) = response.into_parts();
        if !base.is_empty() {
            self.confine(&mut parts.headers, &base, &route);
        }
        rewrite::response_headers(
            &mut parts.headers,
            &rq.id,
            &set_cookies,
            true,
            self.inner.config.balancer_cookie.as_deref(),
        );
        Response::from_parts(parts, pages::empty_body()).into()
    }

    /// Keeps an application's answer inside its path prefix, and says
    /// once for each space that a `__Host-` cookie of its application was
    /// left out: such a cookie cannot be limited to a path.
    fn confine(&self, headers: &mut http::HeaderMap, base: &str, route: &SpaceRoute) {
        if !rewrite::confine_to_prefix(headers, base) {
            return;
        }
        let first = self
            .inner
            .host_cookies
            .lock()
            .is_ok_and(|mut seen| seen.insert(route.space_id));
        if first {
            tracing::warn!(
                space = route.name.as_str(),
                "The application set a cookie with the `__Host-` prefix. Under a path prefix it \
                 cannot be kept, since such a cookie is for the whole host, so it was left out. \
                 The application has to name its cookie differently, for example with \
                 `__Secure-`. This is said once for each space."
            );
        }
    }

    /// A request for a job-kind space: a file of its output, or why not.
    async fn static_output<B>(
        &self,
        request: &Request<B>,
        rq: &Rq,
        content: &StaticContent,
        base: &str,
        path: &str,
        public: bool,
    ) -> Response<ProxyBody> {
        let output = match content {
            StaticContent::Output(output) => output,
            StaticContent::NotAJob | StaticContent::NoOutput | StaticContent::NoSuchVariant => {
                return self.fail_code(
                    rq,
                    Page::Error,
                    ErrorCode::RequestNotFound,
                    "This space has no output yet. It shows a page once a run of it has succeeded.",
                );
            }
        };
        let asked = static_output::StaticRequest {
            method: request.method(),
            headers: request.headers(),
            path,
            query: request.uri().query(),
            base,
            public,
        };
        // The Hub's own pages are never kept by a cache.
        match static_output::serve(output, asked).await {
            Ok(response) => response,
            Err(static_output::Refusal::Malformed) => self.fail_code(
                rq,
                Page::Error,
                ErrorCode::RequestInvalid,
                "The request's path is not valid.",
            ),
            Err(static_output::Refusal::NotFound) => self.fail_code(
                rq,
                Page::Error,
                ErrorCode::RequestNotFound,
                "There is no such page in this space. Check the address.",
            ),
            Err(static_output::Refusal::MethodNotAllowed) => {
                let error = Error::new(
                    ErrorCode::RequestInvalid,
                    "This space serves files: only GET and HEAD are answered.",
                );
                let mut response =
                    self.fail(rq, Page::Error, StatusCode::METHOD_NOT_ALLOWED, error, None);
                static_output::allow(response.headers_mut());
                response
            }
            Err(static_output::Refusal::Stuck) => {
                // The data directory does not answer (stage 5, C74).
                // Nothing waits there: the client is told to come back.
                tracing::warn!(
                    space = rq.space.as_deref().unwrap_or(""),
                    "a file of a space's output was not served: the data directory does not \
                     answer",
                );
                let error = Error::new(
                    ErrorCode::NodeFilesystem,
                    "The Hub cannot read this space's output at the moment: its storage does \
                     not answer. Try again shortly.",
                );
                self.fail(
                    rq,
                    Page::Error,
                    StatusCode::SERVICE_UNAVAILABLE,
                    error,
                    Some(self.inner.config.retry_after),
                )
            }
            Err(static_output::Refusal::Failed(why)) => {
                // The Hub's fault. The client is told no more than that
                // the page is not there; the log says why.
                tracing::error!(
                    space = rq.space.as_deref().unwrap_or(""),
                    cause = %why,
                    "a file of a space's output could not be served",
                );
                self.fail_code(
                    rq,
                    Page::Error,
                    ErrorCode::RequestNotFound,
                    "The Hub could not read this page of the space's output. Its owner can run the space again; the Hub's log says more.",
                )
            }
        }
    }

    /// A request under `/.openseat/variants/` of a space the caller may
    /// open: a file of the variant's output, or why not. A name that is
    /// not a variant's, a variant the space does not have, and every
    /// variant of a service, are `404`; nothing is asked of the file system
    /// for a name that is not a valid variant name.
    async fn variant_output<B>(
        &self,
        request: &Request<B>,
        rq: &Rq,
        route: &SpaceRoute,
        base: &str,
        variant: content_session::VariantPath<'_>,
        anonymous: bool,
    ) -> Response<ProxyBody> {
        let inner = &*self.inner;
        let Ok(name) = VariantName::parse(variant.name) else {
            return self.nothing_here(rq);
        };
        let content = match inner.outputs.get() {
            Some(outputs) => outputs.current(route.space_id, name.as_str()),
            None => StaticContent::NotAJob,
        };
        // A service, a variant the space does not have, and anything else
        // that is not the variant's own content: nothing is here.
        if !matches!(content, StaticContent::Output(_) | StaticContent::NoOutput) {
            return self.nothing_here(rq);
        }
        // Open to everyone: a shared cache may keep the answer.
        let public = anonymous
            || inner
                .access
                .may_open(Visitor::Anonymous, route.place())
                .await
                == AccessDecision::Allow;
        let own_base = format!("{base}{}/{name}", content_session::VARIANTS_PREFIX);
        if variant.rest.is_empty() {
            // The variant's page resolves its relative links against
            // `<name>/`, not against the directory of all variants.
            let mut target = format!("{own_base}/");
            if let Some(query) = request.uri().query() {
                target.push('?');
                target.push_str(query);
            }
            let Ok(location) = HeaderValue::from_str(&target) else {
                return self.nothing_here(rq);
            };
            let mut response = Response::new(pages::empty_body());
            *response.status_mut() = StatusCode::TEMPORARY_REDIRECT;
            response.headers_mut().insert(LOCATION, location);
            static_output::cache_headers(response.headers_mut(), public);
            return response;
        }
        if content == StaticContent::NoOutput {
            return self.fail_code(
                rq,
                Page::Error,
                ErrorCode::RequestNotFound,
                &format!(
                    "The variant `{name}` of this space has no output yet. It shows a page once \
                     a run of it with its present values has succeeded."
                ),
            );
        }
        self.static_output(request, rq, &content, &own_base, variant.rest, public)
            .await
    }

    fn no_space(&self, rq: &Rq) -> Response<ProxyBody> {
        self.fail_code(
            rq,
            Page::Error,
            ErrorCode::RequestNotFound,
            "No space is served at this address. Check the address.",
        )
    }

    /// The answer when the instance did not: the error page, or JSON.
    fn gateway(
        &self,
        rq: &Rq,
        route: &SpaceRoute,
        slot: &dyn Slot,
        error: &forward::ForwardError,
    ) -> Response<ProxyBody> {
        tracing::warn!(
            space = %route.name,
            instance = %slot.instance_id(),
            cause = error.cause(),
            status = error.status().as_u16(),
            "a proxied request got no answer from its instance",
        );
        self.fail(
            rq,
            Page::Error,
            error.status(),
            Error::new(error.code(), error.message()),
            None,
        )
    }

    /// What counts the request when its body has ended.
    fn count_later(&self, rq: &Rq, status: StatusCode) -> Option<Box<dyn FnOnce() + Send>> {
        let metrics = self.inner.metrics.clone()?;
        let (method, space, started) = (rq.method.clone(), rq.space.clone(), rq.started);
        Some(Box::new(move || {
            metrics.request(
                started.elapsed(),
                method.as_str(),
                status.as_u16(),
                space.as_deref(),
            );
        }))
    }

    /// The viewer the request's credentials name: the content-session
    /// cookie first, then a Hub token.
    async fn viewer<B>(
        &self,
        request: &Request<B>,
        cookies: Cookies<'_>,
        https: bool,
        route: &SpaceRoute,
    ) -> Option<Viewer> {
        let inner = &*self.inner;
        if let Some(value) = cookies.read(request.headers(), CookieKind::Content, https) {
            let value = ContentSessionValue::new(value);
            if let Some(viewer) = inner.access.session(&value).await {
                // A content session counts only where it was issued: at
                // its one address, or, for the session of the content
                // host, on that host, which a custom domain is not.
                // Anywhere else it is no session, and a browser goes
                // through the content-session flow for this address.
                let good_here = match viewer.credential {
                    Credential::ContentSession {
                        scope: SessionScope::Address(issued_for),
                        ..
                    } => issued_for == route.place(),
                    Credential::ContentSession {
                        scope: SessionScope::Host,
                        ..
                    } => inner.config.content_host.is_some() && !route.domain,
                    Credential::Token { .. } => true,
                };
                if good_here {
                    return Some(viewer);
                }
            }
        }
        let mut tokens = request.headers().get_all(AUTHORIZATION).iter();
        let token = rewrite::bearer(tokens.next()?.as_bytes())?;
        if tokens.next().is_some() {
            return None;
        }
        inner.access.token(&TokenValue::new(token)).await
    }

    /// The answer to a request whose `X-OpenSeat-Auth` is not a good Hub
    /// token: sent twice, malformed, unknown, expired or of Connect's form.
    fn alt_refused(&self, rq: &Rq) -> Response<ProxyBody> {
        let mut response = self.fail_code(
            rq,
            Page::Denied,
            ErrorCode::AuthInvalidCredentials,
            "The token in the X-OpenSeat-Auth header is not valid. Send one Hub token there, as `Bearer <token>` or alone.",
        );
        response
            .headers_mut()
            .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        response
    }

    /// The rule for `Authorization` on a space with `pass_authorization`:
    /// the application's, unless a piece of shape of a Connect key is one
    /// the Hub knows, in any state, or cannot be checked. Only such pieces
    /// are looked up. A Hub credential is removed by the rule itself.
    ///
    /// At most [`MAX_CHECKED_KEYS`] different pieces are looked up, so that
    /// one request cannot cost many reads; a header with more is removed.
    async fn passed_authorization(&self, headers: &http::HeaderMap) -> rewrite::AuthorizationRule {
        let mut shaped: Vec<&str> = Vec::new();
        for value in headers.get_all(AUTHORIZATION) {
            if rewrite::has_hub_credential(value.as_bytes()) {
                return rewrite::AuthorizationRule::Application;
            }
            for piece in rewrite::connect_shaped(value.as_bytes()) {
                if !shaped.contains(&piece) {
                    if shaped.len() == MAX_CHECKED_KEYS {
                        return rewrite::AuthorizationRule::Remove;
                    }
                    shaped.push(piece);
                }
            }
        }
        for piece in shaped {
            if self.inner.access.connect_key_known(piece).await != Some(false) {
                return rewrite::AuthorizationRule::Remove;
            }
        }
        rewrite::AuthorizationRule::Application
    }

    /// The page a failed content-session flow ends at.
    fn flow_refused(&self, rq: &Rq) -> Response<ProxyBody> {
        self.fail_code(
            rq,
            Page::Denied,
            ErrorCode::AuthForbidden,
            content_session::REFUSED_MESSAGE,
        )
    }

    fn nothing_here(&self, rq: &Rq) -> Response<ProxyBody> {
        self.fail_code(
            rq,
            Page::Error,
            ErrorCode::RequestNotFound,
            "There is nothing at this address.",
        )
    }

    /// A request under `/.openseat/` of an address. `path` is the path
    /// inside the space.
    async fn reserved<B>(
        &self,
        request: &Request<B>,
        rq: &Rq,
        route: &SpaceRoute,
        path: &str,
        cookies: Cookies<'_>,
        https: bool,
    ) -> Response<ProxyBody> {
        let inner = &*self.inner;
        // On the content host the flow ends at the root, not here: an
        // address's own path is within reach of its space's pages. A
        // custom domain is a host of its own and ends it here.
        let on_content_host = inner.config.content_host.is_some() && !route.domain;
        if on_content_host || request.method() != Method::GET {
            return self.nothing_here(rq);
        }
        match path {
            CALLBACK_PATH => {
                content_session::finish(
                    inner.access.as_ref(),
                    cookies,
                    route.place(),
                    request.headers(),
                    request.uri().query().unwrap_or(""),
                    https,
                )
                .await
            }
            content_session::REFUSED_PATH => self.flow_refused(rq),
            _ => self.nothing_here(rq),
        }
    }

    /// `host` mode: a request under `/.openseat/` at the root of the
    /// content host.
    async fn host_reserved<B>(
        &self,
        request: Request<B>,
        rq: &Rq,
        https: bool,
    ) -> Response<ProxyBody>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        let inner = &*self.inner;
        let path = request.uri().path().to_owned();
        if path == content_session::REFUSED_PATH && request.method() == Method::GET {
            return self.flow_refused(rq);
        }
        if path != CALLBACK_PATH || request.method() != Method::POST {
            return self.nothing_here(rq);
        }
        // Only the Hub's own page may post the form. A browser states the
        // origin of the page with every form posted across origins.
        let origin_is_hub = {
            let mut origins = request.headers().get_all(ORIGIN).iter();
            let first = origins.next().and_then(|value| value.to_str().ok());
            match (first, origins.next(), &inner.config.hub_origin) {
                (Some(origin), None, Some(hub)) => origin.eq_ignore_ascii_case(hub),
                _ => false,
            }
        };
        let limited = Limited::new(request.into_body(), content_session::POSTED_LIMIT);
        let body = match limited.collect().await {
            Ok(body) => body.to_bytes(),
            Err(_) => return content_session::refused("", StatusCode::SEE_OTHER),
        };
        content_session::finish_posted(
            inner.access.as_ref(),
            inner.cookies,
            origin_is_hub,
            &body,
            https,
        )
        .await
    }
}

/// A `308` to another path of this host. The method is kept, so a `POST`
/// is not turned into a `GET`.
fn redirect_permanently(target: &str) -> Option<Response<ProxyBody>> {
    let mut response = Response::new(pages::empty_body());
    *response.status_mut() = StatusCode::PERMANENT_REDIRECT;
    response
        .headers_mut()
        .insert(LOCATION, HeaderValue::from_str(target).ok()?);
    Some(response)
}

/// Whether an origin is one of `host`, whatever its scheme and port.
fn origin_is_of(origin: &str, host: &str) -> bool {
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    resolve::normalize_host(authority)
        .is_some_and(|name| Some(name) == resolve::normalize_host(host))
}

/// The host a request names: the authority of an absolute request target,
/// else the one `Host` header.
fn request_host<B>(request: &Request<B>) -> Option<String> {
    let mut hosts = request.headers().get_all(HOST).iter();
    let header = hosts.next();
    if hosts.next().is_some() {
        return None;
    }
    if let Some(authority) = request.uri().authority() {
        return Some(authority.as_str().to_owned());
    }
    let host = header?.to_str().ok()?.trim();
    (!host.is_empty()).then(|| host.to_owned())
}

/// How long until `at`, in milliseconds since the Unix epoch: nothing if
/// it has passed.
fn time_until(at: i64) -> Duration {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    Duration::from_millis(u64::try_from(at.saturating_sub(now)).unwrap_or(0))
}
